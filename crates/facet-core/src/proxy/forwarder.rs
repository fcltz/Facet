use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};

use base64::Engine;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use url::Url;

use crate::constants::{FACET_EXTENSION_ID, FACET_USAGE_HEADER, FACET_USAGE_URL};
use crate::error::{AppError, AppResult, ErrorCode};
use crate::logger::Logger;
use crate::models::proxy::ProxyType;

use super::parser::{redact_secrets, upstream_url};
use super::socks5::handshake_socks5;

const MAX_HTTP_HEAD_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamProxy {
    pub id: String,
    pub proxy_type: ProxyType,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Option<String>,
    pub change_ip_url: Option<String>,
}

impl UpstreamProxy {
    pub fn new(
        id: impl Into<String>,
        proxy_type: ProxyType,
        host: impl Into<String>,
        port: u16,
        username: impl Into<String>,
        password: Option<String>,
        change_ip_url: Option<String>,
    ) -> Self {
        Self {
            id: id.into(),
            proxy_type,
            host: host.into(),
            port,
            username: username.into(),
            password,
            change_ip_url,
        }
    }

    pub fn redacted_secrets(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(4);
        out.push(upstream_url(self));
        if !self.username.is_empty() {
            out.push(self.username.clone());
        }
        if let Some(pass) = &self.password {
            if !pass.is_empty() {
                out.push(pass.clone());
            }
        }
        if let Some(url) = &self.change_ip_url {
            if !url.is_empty() {
                out.push(url.clone());
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ForwarderHealth {
    pub failures: usize,
    pub last_error: Option<String>,
    pub last_error_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficSample {
    pub upload: u64,
    pub download: u64,
    pub total: u64,
    pub bytes_per_second: u64,
    pub since: i64,
    pub at: i64,
}

pub type FailureCallback = Arc<dyn Fn(ForwarderHealth) + Send + Sync>;

pub struct ForwarderOptions {
    pub upstream: UpstreamProxy,
    pub port: Option<u16>,
    pub logger: Logger,
    pub on_failure: Option<FailureCallback>,
}

impl ForwarderOptions {
    pub fn new(upstream: UpstreamProxy, logger: Logger) -> Self {
        Self {
            upstream,
            port: None,
            logger,
            on_failure: None,
        }
    }

    pub fn with_port(mut self, port: Option<u16>) -> Self {
        self.port = port;
        self
    }

    pub fn with_on_failure(mut self, callback: FailureCallback) -> Self {
        self.on_failure = Some(callback);
        self
    }
}

struct ForwarderState {
    upstream: UpstreamProxy,
    secrets: Vec<String>,
    upload: AtomicU64,
    download: AtomicU64,
    last_sample: Mutex<TrafficSample>,
    health: Mutex<ForwarderHealth>,
    on_failure: Option<FailureCallback>,
    logger: Logger,
}

impl ForwarderState {
    fn record_failure(&self, raw_description: &str) {
        let secret_refs: Vec<&str> = self.secrets.iter().map(|s| s.as_str()).collect();
        let clean = redact_secrets(raw_description, &secret_refs);
        let now = Utc::now().timestamp_millis();
        let snapshot = {
            let mut guard = self.health.lock().expect("health lock poisoned");
            guard.failures += 1;
            guard.last_error = Some(clean);
            guard.last_error_at = Some(now);
            guard.clone()
        };
        if let Some(cb) = &self.on_failure {
            cb(snapshot);
        }
    }

    fn traffic_counts(&self) -> (u64, u64) {
        (
            self.upload.load(Ordering::Relaxed),
            self.download.load(Ordering::Relaxed),
        )
    }

    fn sample(&self) -> TrafficSample {
        let at = Utc::now().timestamp_millis();
        let (upload, download) = self.traffic_counts();
        let total = upload.saturating_add(download);
        let mut guard = self.last_sample.lock().expect("sample lock poisoned");
        let elapsed_ms = (at - guard.at).max(0) as u64;
        let delta = total.saturating_sub(guard.total);
        let bytes_per_second = if elapsed_ms > 0 {
            delta.saturating_mul(1000) / elapsed_ms
        } else {
            0
        };
        let next = TrafficSample {
            upload,
            download,
            total,
            bytes_per_second,
            since: guard.since,
            at,
        };
        *guard = next;
        next
    }

    fn current_usage_json(&self) -> String {
        let (upload, download) = self.traffic_counts();
        let total = upload.saturating_add(download);
        let guard = self.last_sample.lock().expect("sample lock poisoned");
        serde_json::json!({
            "upload": upload,
            "download": download,
            "total": total,
            "bytesPerSecond": guard.bytes_per_second,
            "since": guard.since,
        })
        .to_string()
    }
}

pub struct ProxyForwarder {
    port: u16,
    state: Arc<ForwarderState>,
    shutdown_tx: watch::Sender<bool>,
    tunnel_gen_tx: watch::Sender<u64>,
    closed: AtomicBool,
    accept_task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl ProxyForwarder {
    pub async fn open(options: ForwarderOptions) -> AppResult<Self> {
        let requested_port = options.port.unwrap_or(0);
        let addr: SocketAddr = ([127, 0, 0, 1], requested_port).into();
        let listener = TcpListener::bind(addr).await.map_err(|err| {
            let port_in_use = err.kind() == std::io::ErrorKind::AddrInUse;
            let message = if port_in_use {
                format!(
                    "A porta {requested_port} do proxy local está em uso; abra o perfil novamente"
                )
            } else {
                format!("Não foi possível iniciar o proxy local: {err}")
            };
            let reason = if port_in_use {
                "localProxyPort"
            } else {
                "localProxy"
            };
            AppError::with_details(
                ErrorCode::ProxyUnreachable,
                message,
                serde_json::json!({ "reason": reason }),
            )
        })?;

        let bound_port = listener.local_addr()?.port();
        let now = Utc::now().timestamp_millis();
        let secrets = options.upstream.redacted_secrets();
        let state = Arc::new(ForwarderState {
            upstream: options.upstream,
            secrets,
            upload: AtomicU64::new(0),
            download: AtomicU64::new(0),
            last_sample: Mutex::new(TrafficSample {
                upload: 0,
                download: 0,
                total: 0,
                bytes_per_second: 0,
                since: now,
                at: now,
            }),
            health: Mutex::new(ForwarderHealth::default()),
            on_failure: options.on_failure,
            logger: options.logger.clone(),
        });

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let (tunnel_gen_tx, tunnel_gen_rx) = watch::channel(0u64);

        let loop_state = Arc::clone(&state);
        let loop_gen_rx = tunnel_gen_rx;
        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((stream, _peer)) => {
                                let conn_state = Arc::clone(&loop_state);
                                let mut conn_shutdown = shutdown_rx.clone();
                                let mut conn_gen = loop_gen_rx.clone();
                                let start_gen = *conn_gen.borrow_and_update();
                                tokio::spawn(async move {
                                    tokio::select! {
                                        _ = handle_client_connection(stream, conn_state) => {}
                                        _ = wait_shutdown(&mut conn_shutdown) => {}
                                        _ = wait_gen_change(&mut conn_gen, start_gen) => {}
                                    }
                                });
                            }
                            Err(err) => {
                                loop_state.logger.warn(format!("Erro ao aceitar conexão no proxy local: {err}"));
                                break;
                            }
                        }
                    }
                }
            }
        });

        options
            .logger
            .debug(format!("Proxy local aberto em 127.0.0.1:{bound_port}"));

        Ok(Self {
            port: bound_port,
            state,
            shutdown_tx,
            tunnel_gen_tx,
            closed: AtomicBool::new(false),
            accept_task: tokio::sync::Mutex::new(Some(accept_task)),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn traffic(&self) -> (u64, u64) {
        self.state.traffic_counts()
    }

    pub fn sample(&self) -> TrafficSample {
        self.state.sample()
    }

    pub fn health(&self) -> ForwarderHealth {
        self.state.health.lock().expect("health lock poisoned").clone()
    }

    /// Cancels all active tunnels immediately so subsequent requests open new connections (IP rotation).
    pub fn close_connections(&self) {
        if !self.closed.load(Ordering::Acquire) {
            self.tunnel_gen_tx.send_modify(|g| *g = g.wrapping_add(1));
        }
    }

    /// Stops the local listener and tears down all active tunnels.
    pub async fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.accept_task.lock().await.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for ProxyForwarder {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

async fn wait_gen_change(rx: &mut watch::Receiver<u64>, start_gen: u64) {
    loop {
        if *rx.borrow() != start_gen {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Lock-free wrapper counting bytes sent to (`upload`) and received from (`download`) upstream.
struct CountingStream<S> {
    inner: S,
    upload: Arc<ForwarderState>,
}

impl<S> CountingStream<S> {
    fn new(inner: S, state: Arc<ForwarderState>) -> Self {
        Self {
            inner,
            upload: state,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for CountingStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            let added = buf.filled().len().saturating_sub(before);
            if added > 0 {
                self.upload
                    .download
                    .fetch_add(added as u64, Ordering::Relaxed);
            }
        }
        poll
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for CountingStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &poll {
            if *n > 0 {
                self.upload.upload.fetch_add(*n as u64, Ordering::Relaxed);
            }
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

trait AsyncStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> AsyncStream for T {}
type BoxedStream = Box<dyn AsyncStream>;

fn tls_connector() -> &'static TlsConnector {
    static CONNECTOR: OnceLock<TlsConnector> = OnceLock::new();
    CONNECTOR.get_or_init(|| {
        let mut root_store = rustls::RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("safe TLS versions")
        .with_root_certificates(root_store)
        .with_no_client_auth();
        TlsConnector::from(Arc::new(config))
    })
}

async fn connect_upstream_tcp(state: &Arc<ForwarderState>) -> Result<CountingStream<TcpStream>, String> {
    let tcp = TcpStream::connect((state.upstream.host.as_str(), state.upstream.port))
        .await
        .map_err(|err| format!("Falha ao conectar ao proxy: {err}"))?;
    Ok(CountingStream::new(tcp, Arc::clone(state)))
}

async fn connect_upstream_http_or_https(
    state: &Arc<ForwarderState>,
) -> Result<BoxedStream, String> {
    let counted = connect_upstream_tcp(state).await?;
    if state.upstream.proxy_type == ProxyType::Https {
        let clean_host = state
            .upstream
            .host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&state.upstream.host);
        let server_name = rustls::pki_types::ServerName::try_from(clean_host.to_string())
            .map_err(|_| format!("Nome TLS inválido para o proxy: {clean_host}"))?;
        let tls = tls_connector()
            .connect(server_name, counted)
            .await
            .map_err(|err| format!("Falha TLS ao conectar ao proxy: {err}"))?;
        Ok(Box::new(tls))
    } else {
        Ok(Box::new(counted))
    }
}

struct ParsedHttpHead {
    first_line: String,
    headers: Vec<(String, String)>,
    leftover: Vec<u8>,
}

async fn read_http_head<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> std::io::Result<Option<ParsedHttpHead>> {
    let mut buf = Vec::with_capacity(1024);
    let mut temp = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = find_double_crlf(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HTTP_HEAD_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "HTTP header exceeds limit",
            ));
        }
        let n = stream.read(&mut temp).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "incomplete HTTP head",
            ));
        }
        buf.extend_from_slice(&temp[..n]);
    };

    let head_bytes = &buf[..header_end];
    let leftover = buf[header_end + 4..].to_vec();
    let head_str = String::from_utf8_lossy(head_bytes);
    let mut lines = head_str.split("\r\n");
    let first_line = lines.next().unwrap_or("").trim().to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    Ok(Some(ParsedHttpHead {
        first_line,
        headers,
        leftover,
    }))
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn basic_proxy_auth_header(upstream: &UpstreamProxy) -> Option<String> {
    if upstream.username.is_empty() {
        return None;
    }
    let raw = format!(
        "{}:{}",
        upstream.username,
        upstream.password.as_deref().unwrap_or("")
    );
    let encoded = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
    Some(format!("Basic {encoded}"))
}

fn parse_authority(authority: &str, default_port: u16) -> Option<(String, u16)> {
    let trimmed = authority.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = if after.is_empty() {
            default_port
        } else {
            after.strip_prefix(':')?.parse::<u16>().ok()?
        };
        return Some((host.to_string(), port));
    }
    if let Some((host, port_str)) = trimmed.rsplit_once(':') {
        if !host.contains(':') {
            let port = port_str.parse::<u16>().ok()?;
            return Some((host.to_string(), port));
        }
    }
    Some((trimmed.to_string(), default_port))
}

fn usage_host() -> &'static str {
    static HOST: OnceLock<String> = OnceLock::new();
    HOST.get_or_init(|| {
        Url::parse(FACET_USAGE_URL)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
            .unwrap_or_else(|| "usage.facet.test".to_string())
    })
}

fn is_stealth_usage_request(target: &str, headers: &[(String, String)]) -> bool {
    let target_is_usage = if let Ok(url) = Url::parse(target) {
        url.scheme().eq_ignore_ascii_case("http")
            && url
                .host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case(usage_host()))
    } else {
        header_value(headers, "host")
            .and_then(|h| parse_authority(h, 80))
            .is_some_and(|(h, _)| h.eq_ignore_ascii_case(usage_host()))
    };
    if !target_is_usage {
        return false;
    }
    header_value(headers, FACET_USAGE_HEADER) == Some(FACET_EXTENSION_ID)
}

async fn send_http_error(stream: &mut TcpStream, status: u16, reason: &str, body: &str) {
    let msg = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(msg.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn handle_client_connection(mut client: TcpStream, state: Arc<ForwarderState>) {
    let head = match read_http_head(&mut client).await {
        Ok(Some(h)) => h,
        _ => return,
    };

    let mut parts = head.first_line.split_whitespace();
    let Some(method) = parts.next() else {
        send_http_error(&mut client, 400, "Bad Request", "Malformed request").await;
        return;
    };
    let Some(target) = parts.next() else {
        send_http_error(&mut client, 400, "Bad Request", "Missing target").await;
        return;
    };
    let version = parts.next().unwrap_or("HTTP/1.1");

    if method.eq_ignore_ascii_case("CONNECT") {
        handle_connect(&mut client, target, &head.leftover, &state).await;
    } else {
        handle_plain_http(
            &mut client,
            method,
            target,
            version,
            &head.headers,
            &head.leftover,
            &state,
        )
        .await;
    }
}

fn parse_status_code(status_line: &str) -> Option<u16> {
    let mut parts = status_line.split_whitespace();
    let _version = parts.next()?;
    parts.next()?.parse::<u16>().ok()
}

fn classify_http_refusal(status: u16) -> Option<String> {
    match status {
        401 | 407 => Some(format!(
            "O proxy recusou o usuário ou a senha (HTTP {status})"
        )),
        402 | 403 => Some(format!("O proxy recusou o túnel (HTTP {status})")),
        _ => None,
    }
}

fn format_authority_for_connect(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

async fn handle_connect(
    client: &mut TcpStream,
    target: &str,
    client_leftover: &[u8],
    state: &Arc<ForwarderState>,
) {
    let Some((target_host, target_port)) = parse_authority(target, 443) else {
        send_http_error(client, 400, "Bad Request", "Invalid CONNECT authority").await;
        return;
    };

    match state.upstream.proxy_type {
        ProxyType::Socks5 => {
            let mut upstream = match connect_upstream_tcp(state).await {
                Ok(s) => s,
                Err(msg) => {
                    state.record_failure(&msg);
                    send_http_error(client, 502, "Bad Gateway", "Upstream SOCKS5 unreachable").await;
                    return;
                }
            };
            if let Err(err) = handshake_socks5(
                &mut upstream,
                &target_host,
                target_port,
                &state.upstream.username,
                state.upstream.password.as_deref(),
            )
            .await
            {
                if !err.is_target_error() {
                    let msg = if err.is_auth_failed() {
                        "O proxy SOCKS5 recusou o usuário ou a senha".to_string()
                    } else {
                        format!("Falha no proxy SOCKS5: {err}")
                    };
                    state.record_failure(&msg);
                }
                if err.is_auth_failed() {
                    send_http_error(
                        client,
                        407,
                        "Proxy Authentication Required",
                        "Proxy authentication failed",
                    )
                    .await;
                } else {
                    send_http_error(client, 502, "Bad Gateway", &err.to_string()).await;
                }
                return;
            }
            if client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .is_err()
            {
                return;
            }
            if !client_leftover.is_empty() && upstream.write_all(client_leftover).await.is_err() {
                return;
            }
            let _ = tokio::io::copy_bidirectional(client, &mut upstream).await;
        }
        ProxyType::Http | ProxyType::Https => {
            let mut upstream = match connect_upstream_http_or_https(state).await {
                Ok(s) => s,
                Err(msg) => {
                    state.record_failure(&msg);
                    send_http_error(client, 502, "Bad Gateway", "Upstream proxy unreachable").await;
                    return;
                }
            };
            let authority = format_authority_for_connect(&target_host, target_port);
            let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
            if let Some(auth) = basic_proxy_auth_header(&state.upstream) {
                req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
            }
            req.push_str("\r\n");
            if upstream.write_all(req.as_bytes()).await.is_err() {
                state.record_failure("Falha ao enviar CONNECT para o proxy");
                send_http_error(client, 502, "Bad Gateway", "Upstream write failed").await;
                return;
            }
            let resp_head = match read_http_head(&mut upstream).await {
                Ok(Some(h)) => h,
                _ => {
                    state.record_failure("Proxy remoto encerrou a conexão durante o CONNECT");
                    send_http_error(client, 502, "Bad Gateway", "Upstream closed connection").await;
                    return;
                }
            };
            let status = parse_status_code(&resp_head.first_line).unwrap_or(502);
            if !(200..300).contains(&status) {
                if let Some(reason) = classify_http_refusal(status) {
                    state.record_failure(&reason);
                }
                let reason_text = match status {
                    407 => "Proxy Authentication Required",
                    403 => "Forbidden",
                    _ => "Bad Gateway",
                };
                send_http_error(client, status, reason_text, &resp_head.first_line).await;
                return;
            }
            if client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .is_err()
            {
                return;
            }
            if !resp_head.leftover.is_empty() && client.write_all(&resp_head.leftover).await.is_err()
            {
                return;
            }
            if !client_leftover.is_empty() && upstream.write_all(client_leftover).await.is_err() {
                return;
            }
            let _ = tokio::io::copy_bidirectional(client, &mut upstream).await;
        }
    }
}

async fn handle_plain_http(
    client: &mut TcpStream,
    method: &str,
    target: &str,
    version: &str,
    headers: &[(String, String)],
    client_leftover: &[u8],
    state: &Arc<ForwarderState>,
) {
    if is_stealth_usage_request(target, headers) {
        let body = state.current_usage_json();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = client.write_all(resp.as_bytes()).await;
        let _ = client.flush().await;
        return;
    }

    let (target_host, target_port, origin_path, absolute_uri) =
        if let Ok(url) = Url::parse(target) {
            if !url.scheme().eq_ignore_ascii_case("http") {
                send_http_error(client, 400, "Bad Request", "Unsupported URI scheme").await;
                return;
            }
            let host = match url.host_str() {
                Some(h) => h.trim_matches(|c| c == '[' || c == ']').to_string(),
                None => {
                    send_http_error(client, 400, "Bad Request", "Missing host").await;
                    return;
                }
            };
            let port = url.port().unwrap_or(80);
            let mut path = url.path().to_string();
            if path.is_empty() {
                path.push('/');
            }
            if let Some(q) = url.query() {
                path.push('?');
                path.push_str(q);
            }
            (host, port, path, target.to_string())
        } else {
            let Some(host_hdr) = header_value(headers, "host") else {
                send_http_error(client, 400, "Bad Request", "Missing Host header").await;
                return;
            };
            let Some((host, port)) = parse_authority(host_hdr, 80) else {
                send_http_error(client, 400, "Bad Request", "Invalid Host header").await;
                return;
            };
            let origin_path = if target.starts_with('/') {
                target.to_string()
            } else {
                format!("/{target}")
            };
            let host_formatted = if host.contains(':') {
                format!("[{host}]")
            } else {
                host.clone()
            };
            let abs = if port == 80 {
                format!("http://{host_formatted}{origin_path}")
            } else {
                format!("http://{host_formatted}:{port}{origin_path}")
            };
            (host, port, origin_path, abs)
        };

    match state.upstream.proxy_type {
        ProxyType::Socks5 => {
            let mut upstream = match connect_upstream_tcp(state).await {
                Ok(s) => s,
                Err(msg) => {
                    state.record_failure(&msg);
                    send_http_error(client, 502, "Bad Gateway", "Upstream SOCKS5 unreachable").await;
                    return;
                }
            };
            if let Err(err) = handshake_socks5(
                &mut upstream,
                &target_host,
                target_port,
                &state.upstream.username,
                state.upstream.password.as_deref(),
            )
            .await
            {
                if !err.is_target_error() {
                    let msg = if err.is_auth_failed() {
                        "O proxy SOCKS5 recusou o usuário ou a senha".to_string()
                    } else {
                        format!("Falha no proxy SOCKS5: {err}")
                    };
                    state.record_failure(&msg);
                }
                if err.is_auth_failed() {
                    send_http_error(
                        client,
                        407,
                        "Proxy Authentication Required",
                        "Proxy authentication failed",
                    )
                    .await;
                } else {
                    send_http_error(client, 502, "Bad Gateway", &err.to_string()).await;
                }
                return;
            }
            let req_bytes = build_http_request(
                method,
                &origin_path,
                version,
                headers,
                Some(&target_host),
                target_port,
                None,
            );
            if upstream.write_all(&req_bytes).await.is_err() {
                return;
            }
            if !client_leftover.is_empty() && upstream.write_all(client_leftover).await.is_err() {
                return;
            }
            let _ = tokio::io::copy_bidirectional(client, &mut upstream).await;
        }
        ProxyType::Http | ProxyType::Https => {
            let mut upstream = match connect_upstream_http_or_https(state).await {
                Ok(s) => s,
                Err(msg) => {
                    state.record_failure(&msg);
                    send_http_error(client, 502, "Bad Gateway", "Upstream proxy unreachable").await;
                    return;
                }
            };
            let auth = basic_proxy_auth_header(&state.upstream);
            let req_bytes = build_http_request(
                method,
                &absolute_uri,
                version,
                headers,
                None,
                target_port,
                auth.as_deref(),
            );
            if upstream.write_all(&req_bytes).await.is_err() {
                state.record_failure("Falha ao enviar requisição HTTP ao proxy");
                send_http_error(client, 502, "Bad Gateway", "Upstream write failed").await;
                return;
            }
            if !client_leftover.is_empty() && upstream.write_all(client_leftover).await.is_err() {
                return;
            }
            let resp_head = match read_http_head(&mut upstream).await {
                Ok(Some(h)) => h,
                _ => {
                    state.record_failure("Proxy remoto encerrou a conexão sem resposta");
                    send_http_error(client, 502, "Bad Gateway", "Upstream closed connection").await;
                    return;
                }
            };
            let status = parse_status_code(&resp_head.first_line).unwrap_or(502);
            if status == 407 || status == 401 {
                if let Some(reason) = classify_http_refusal(status) {
                    state.record_failure(&reason);
                }
            }
            let resp_bytes = rebuild_http_response(&resp_head.first_line, &resp_head.headers);
            if client.write_all(&resp_bytes).await.is_err() {
                return;
            }
            if !resp_head.leftover.is_empty() && client.write_all(&resp_head.leftover).await.is_err()
            {
                return;
            }
            let _ = tokio::io::copy_bidirectional(client, &mut upstream).await;
        }
    }
}

fn build_http_request(
    method: &str,
    request_target: &str,
    version: &str,
    headers: &[(String, String)],
    ensure_host: Option<&str>,
    port: u16,
    proxy_auth: Option<&str>,
) -> Vec<u8> {
    let mut out = format!("{method} {request_target} {version}\r\n");
    let mut has_host = false;
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("proxy-authorization")
            || name.eq_ignore_ascii_case("proxy-connection")
            || name.eq_ignore_ascii_case("connection")
        {
            continue;
        }
        if name.eq_ignore_ascii_case("host") {
            has_host = true;
        }
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    if !has_host {
        if let Some(host) = ensure_host {
            let formatted = format_authority_for_connect(host, port);
            if port == 80 {
                let h = if host.contains(':') && !host.starts_with('[') {
                    format!("[{host}]")
                } else {
                    host.to_string()
                };
                out.push_str(&format!("Host: {h}\r\n"));
            } else {
                out.push_str(&format!("Host: {formatted}\r\n"));
            }
        }
    }
    if let Some(auth) = proxy_auth {
        out.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    out.push_str("Connection: close\r\n\r\n");
    out.into_bytes()
}

fn rebuild_http_response(status_line: &str, headers: &[(String, String)]) -> Vec<u8> {
    let mut out = format!("{status_line}\r\n");
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("connection") || name.eq_ignore_ascii_case("proxy-connection") {
            continue;
        }
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("Connection: close\r\n\r\n");
    out.into_bytes()
}
