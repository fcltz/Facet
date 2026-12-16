use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::constants::{FACET_EXTENSION_ID, FACET_USAGE_HEADER, FACET_USAGE_URL, LIMITS};
use crate::db::proxies::ProxyEndpoint;
use crate::error::ErrorCode;
use crate::logger::Logger;
use crate::models::common::GeoIpProvider;
use crate::models::events::RuntimeTrafficEvent;
use crate::models::proxy::{
    ProxyCheckStatus, ProxyGeo, ProxyImportLineStatus, ProxyLineError, ProxyType,
};

use super::*;

async fn find_double_crlf(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).into_owned();
            let leftover = buf[pos + 4..].to_vec();
            return Some((head, leftover));
        }
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

/// Spawns a simple local HTTP target server returning `(status, content_type, body)` per request.
async fn spawn_http_target<F>(handler: F) -> (u16, tokio::task::JoinHandle<()>)
where
    F: Fn(&str, &str) -> (u16, &'static str, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let Some((head, _)) = find_double_crlf(&mut sock).await else {
                    return;
                };
                let first = head.lines().next().unwrap_or("");
                let path = first.split_whitespace().nth(1).unwrap_or("/");
                let (status, ct, body) = handler(path, &head);
                let reason = match status {
                    200 => "OK",
                    404 => "Not Found",
                    500 => "Internal Server Error",
                    _ => "OK",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (port, task)
}

/// Spawns a local HTTP proxy upstream enforcing Basic auth (when `expected_auth` is `Some`).
async fn spawn_http_upstream_proxy(
    expected_auth: Option<(&'static str, &'static str)>,
    hits: Arc<AtomicUsize>,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let expected_header = expected_auth.map(|(u, p)| {
        let enc = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
        format!("Basic {enc}")
    });
    let task = tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let expected_header = expected_header.clone();
            let hits = Arc::clone(&hits);
            tokio::spawn(async move {
                hits.fetch_add(1, Ordering::Relaxed);
                let Some((head, leftover)) = find_double_crlf(&mut client).await else {
                    return;
                };
                if let Some(expected) = expected_header {
                    let provided = head.lines().skip(1).find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.trim().eq_ignore_ascii_case("proxy-authorization") {
                            Some(v.trim().to_string())
                        } else {
                            None
                        }
                    });
                    if provided.as_deref() != Some(expected.as_str()) {
                        let _ = client
                            .write_all(
                                b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"test\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                }
                let first = head.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("");
                if method.eq_ignore_ascii_case("CONNECT") {
                    if let Ok(mut target_sock) = TcpStream::connect(target).await {
                        let _ = client
                            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                            .await;
                        if !leftover.is_empty() {
                            let _ = target_sock.write_all(&leftover).await;
                        }
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut target_sock).await;
                    } else {
                        let _ = client
                            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                            .await;
                    }
                } else if let Ok(url) = url::Url::parse(target) {
                    let host = url.host_str().unwrap_or("127.0.0.1");
                    let tport = url.port().unwrap_or(80);
                    let mut path = url.path().to_string();
                    if let Some(q) = url.query() {
                        path.push('?');
                        path.push_str(q);
                    }
                    if let Ok(mut target_sock) = TcpStream::connect((host, tport)).await {
                        let mut out = format!("{method} {path} HTTP/1.1\r\nHost: {host}:{tport}\r\nConnection: close\r\n");
                        for line in head.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':') {
                                if !k.trim().eq_ignore_ascii_case("proxy-authorization")
                                    && !k.trim().eq_ignore_ascii_case("host")
                                    && !k.trim().eq_ignore_ascii_case("connection")
                                {
                                    out.push_str(&format!("{k}: {v}\r\n"));
                                }
                            }
                        }
                        out.push_str("\r\n");
                        let _ = target_sock.write_all(out.as_bytes()).await;
                        if !leftover.is_empty() {
                            let _ = target_sock.write_all(&leftover).await;
                        }
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut target_sock).await;
                    } else {
                        let _ = client
                            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                            .await;
                    }
                }
            });
        }
    });
    (port, task)
}

/// Spawns a local RFC 1928 / RFC 1929 SOCKS5 server.
async fn spawn_socks5_server(
    expected_auth: Option<(&'static str, &'static str)>,
    forced_reply: Option<u8>,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut hdr = [0u8; 2];
                if sock.read_exact(&mut hdr).await.is_err() || hdr[0] != 0x05 {
                    return;
                }
                let mut methods = vec![0u8; hdr[1] as usize];
                if sock.read_exact(&mut methods).await.is_err() {
                    return;
                }
                if let Some((exp_u, exp_p)) = expected_auth {
                    if !methods.contains(&0x02) {
                        let _ = sock.write_all(&[0x05, 0xFF]).await;
                        return;
                    }
                    let _ = sock.write_all(&[0x05, 0x02]).await;
                    let mut auth_hdr = [0u8; 2];
                    if sock.read_exact(&mut auth_hdr).await.is_err() {
                        return;
                    }
                    let mut ubuf = vec![0u8; auth_hdr[1] as usize];
                    if sock.read_exact(&mut ubuf).await.is_err() {
                        return;
                    }
                    let mut plen = [0u8; 1];
                    if sock.read_exact(&mut plen).await.is_err() {
                        return;
                    }
                    let mut pbuf = vec![0u8; plen[0] as usize];
                    if sock.read_exact(&mut pbuf).await.is_err() {
                        return;
                    }
                    let u_ok = std::str::from_utf8(&ubuf).ok() == Some(exp_u);
                    let p_ok = std::str::from_utf8(&pbuf).ok() == Some(exp_p);
                    if !u_ok || !p_ok {
                        let _ = sock.write_all(&[0x01, 0x01]).await;
                        return;
                    }
                    let _ = sock.write_all(&[0x01, 0x00]).await;
                } else {
                    let _ = sock.write_all(&[0x05, 0x00]).await;
                }

                let mut req = [0u8; 4];
                if sock.read_exact(&mut req).await.is_err() {
                    return;
                }
                let host = match req[3] {
                    0x01 => {
                        let mut b = [0u8; 4];
                        if sock.read_exact(&mut b).await.is_err() {
                            return;
                        }
                        std::net::Ipv4Addr::from(b).to_string()
                    }
                    0x03 => {
                        let mut l = [0u8; 1];
                        if sock.read_exact(&mut l).await.is_err() {
                            return;
                        }
                        let mut d = vec![0u8; l[0] as usize];
                        if sock.read_exact(&mut d).await.is_err() {
                            return;
                        }
                        String::from_utf8_lossy(&d).into_owned()
                    }
                    0x04 => {
                        let mut b = [0u8; 16];
                        if sock.read_exact(&mut b).await.is_err() {
                            return;
                        }
                        std::net::Ipv6Addr::from(b).to_string()
                    }
                    _ => return,
                };
                let mut port_bytes = [0u8; 2];
                if sock.read_exact(&mut port_bytes).await.is_err() {
                    return;
                }
                let target_port = u16::from_be_bytes(port_bytes);

                if let Some(code) = forced_reply {
                    let _ = sock
                        .write_all(&[0x05, code, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return;
                }

                match TcpStream::connect((host.as_str(), target_port)).await {
                    Ok(mut target) => {
                        let _ = sock
                            .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                            .await;
                        let _ = tokio::io::copy_bidirectional(&mut sock, &mut target).await;
                    }
                    Err(_) => {
                        let _ = sock
                            .write_all(&[0x05, 0x04, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                            .await;
                    }
                }
            });
        }
    });
    (port, task)
}

#[test]
fn parser_handles_valid_invalid_duplicates_ambiguous_ipv6_and_masking() {
    assert!(is_ipv4("1.2.3.4"));
    assert!(!is_ipv4("999.1.1.1"));
    assert!(is_ipv6("2001:db8::1"));
    assert!(!is_ipv6("[2001:db8::1]"));
    assert!(is_valid_proxy_host("proxy.example.com"));
    assert!(!is_valid_proxy_host("999.1.1.1"));
    assert_eq!(format_host("2001:db8::1"), "[2001:db8::1]");
    assert_eq!(format_host("1.2.3.4"), "1.2.3.4");
    assert!(is_http_url("https://example.com/rotate"));
    assert!(!is_http_url("ftp://example.com"));

    // Upstream URL uses socks5h and encodes credentials
    let upstream = UpstreamProxy::new(
        "p1",
        ProxyType::Socks5,
        "2001:db8::1",
        1080,
        "us@r",
        Some("p:ss/w".to_string()),
        None,
    );
    assert_eq!(
        upstream_url(&upstream),
        "socks5h://us%40r:p%3Ass%2Fw@[2001:db8::1]:1080"
    );

    let redacted = redact_secrets(
        "falhou http://user:segredo@1.2.3.4:80 com segredo e p%40ss",
        &["segredo", "p@ss"],
    );
    assert!(!redacted.contains("segredo"));
    assert!(!redacted.contains("p%40ss"));
    assert!(redacted.contains("http://***@1.2.3.4:80"));

    let existing = vec![ProxyEndpoint {
        proxy_type: ProxyType::Http,
        host: "9.9.9.9".to_string(),
        port: 8080,
        username: "exist".to_string(),
    }];

    let long_user = "u".repeat(LIMITS.proxy_credential_max + 10);
    let input = [
        "# comment line",
        "",
        "1.2.3.4:8080",
        "1.2.3.4:8080:user:segredo",
        "alice:p@ss@proxy.example.com:3128",
        "socks5://us%40er:p%3Ass%2Fw@[2001:db8::1]:1080",
        "[2001:db8::1]:8080:u2:p2",
        "1.2.3.4:8080:admin:1234",     // strong host resolves ambiguity
        "alpha:8080:beta:9090",        // ambiguous
        "HTTP://1.2.3.4:8080",         // duplicateInList
        "9.9.9.9:8080:exist:secret99", // alreadyExists
        "socks4://1.2.3.4:1080",       // unsupportedType
        "999.1.1.1:80",                // invalidHost
        "1.2.3.4:99999:u:segredo",     // invalidPort (masked!)
        ":senha@1.2.3.4:80",           // passwordWithoutUser
        &format!("{long_user}:p@1.2.3.4:80"), // credentialTooLong
    ]
    .join("\n");

    let parsed = parse_proxy_import(&input, ProxyType::Http, &existing);
    assert_eq!(parsed.valid, 6);
    assert_eq!(parsed.duplicates, 2);
    assert_eq!(parsed.invalid, 6);
    assert!(!parsed.truncated);

    // Ensure passwords never appear in display strings
    for line in &parsed.lines {
        assert!(!line.display.contains("segredo"), "leaked password in {}", line.display);
        assert!(!line.display.contains("secret99"), "leaked password in {}", line.display);
    }

    let errors: Vec<_> = parsed
        .lines
        .iter()
        .map(|l| (l.status, l.error))
        .collect();
    assert_eq!(
        errors,
        vec![
            (ProxyImportLineStatus::Ok, None),
            (ProxyImportLineStatus::Ok, None),
            (ProxyImportLineStatus::Ok, None),
            (ProxyImportLineStatus::Ok, None),
            (ProxyImportLineStatus::Ok, None),
            (ProxyImportLineStatus::Ok, None),
            (ProxyImportLineStatus::Invalid, Some(ProxyLineError::Ambiguous)),
            (
                ProxyImportLineStatus::Duplicate,
                Some(ProxyLineError::DuplicateInList)
            ),
            (
                ProxyImportLineStatus::Duplicate,
                Some(ProxyLineError::AlreadyExists)
            ),
            (
                ProxyImportLineStatus::Invalid,
                Some(ProxyLineError::UnsupportedType)
            ),
            (
                ProxyImportLineStatus::Invalid,
                Some(ProxyLineError::InvalidHost)
            ),
            (
                ProxyImportLineStatus::Invalid,
                Some(ProxyLineError::InvalidPort)
            ),
            (
                ProxyImportLineStatus::Invalid,
                Some(ProxyLineError::PasswordWithoutUser)
            ),
            (
                ProxyImportLineStatus::Invalid,
                Some(ProxyLineError::CredentialTooLong)
            ),
        ]
    );

    let ipv6_entry = parsed.entries[3].as_ref().unwrap();
    assert_eq!(ipv6_entry.proxy_type, ProxyType::Socks5);
    assert_eq!(ipv6_entry.host, "2001:db8::1");
    assert_eq!(ipv6_entry.username, "us@er");
    assert_eq!(ipv6_entry.password, "p:ss/w");
}

#[tokio::test]
async fn forwarder_supports_http_connect_plain_http_socks5_and_byte_accounting() {
    let (target_port, target_task) = spawn_http_target(|path, _| {
        (200, "text/plain", format!("hello-from-target:{path}"))
    })
    .await;

    let http_hits = Arc::new(AtomicUsize::new(0));
    let (http_proxy_port, http_proxy_task) =
        spawn_http_upstream_proxy(Some(("user1", "pass1")), Arc::clone(&http_hits)).await;

    // 1. Plain HTTP + CONNECT via authenticated HTTP upstream
    let http_upstream = UpstreamProxy::new(
        "p-http",
        ProxyType::Http,
        "127.0.0.1",
        http_proxy_port,
        "user1",
        Some("pass1".to_string()),
        None,
    );
    let fwd = ProxyForwarder::open(ForwarderOptions::new(http_upstream, Logger::silent()))
        .await
        .unwrap();

    // Plain HTTP via reqwest
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", fwd.port())).unwrap())
        .build()
        .unwrap();
    let resp = client
        .get(format!("http://127.0.0.1:{target_port}/plain"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.text().await.unwrap(), "hello-from-target:/plain");

    // Raw CONNECT tunnel through forwarder -> HTTP upstream -> target
    let mut raw = TcpStream::connect(("127.0.0.1", fwd.port())).await.unwrap();
    let connect_req = format!("CONNECT 127.0.0.1:{target_port} HTTP/1.1\r\nHost: 127.0.0.1:{target_port}\r\n\r\n");
    raw.write_all(connect_req.as_bytes()).await.unwrap();
    let (head, _) = find_double_crlf(&mut raw).await.unwrap();
    assert!(head.contains("200 Connection Established"), "got {head}");
    raw.write_all(b"GET /tunnel HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut tunnel_body = String::new();
    raw.read_to_string(&mut tunnel_body).await.unwrap();
    assert!(tunnel_body.contains("hello-from-target:/tunnel"));

    let (up, down) = fwd.traffic();
    assert!(up > 0 && down > 0, "expected non-zero traffic: up={up}, down={down}");
    let sample = fwd.sample();
    assert_eq!(sample.total, up + down);
    fwd.close().await;

    // 2. Authenticated SOCKS5 upstream (plain HTTP + CONNECT)
    let (socks_port, socks_task) = spawn_socks5_server(Some(("suser", "spass")), None).await;
    let socks_upstream = UpstreamProxy::new(
        "p-socks",
        ProxyType::Socks5,
        "127.0.0.1",
        socks_port,
        "suser",
        Some("spass".to_string()),
        None,
    );
    let sfwd = ProxyForwarder::open(ForwarderOptions::new(socks_upstream, Logger::silent()))
        .await
        .unwrap();

    let sclient = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", sfwd.port())).unwrap())
        .build()
        .unwrap();
    let sresp = sclient
        .get(format!("http://127.0.0.1:{target_port}/via-socks"))
        .send()
        .await
        .unwrap();
    assert_eq!(sresp.status().as_u16(), 200);
    assert_eq!(sresp.text().await.unwrap(), "hello-from-target:/via-socks");

    let mut sraw = TcpStream::connect(("127.0.0.1", sfwd.port())).await.unwrap();
    let sconn = format!("CONNECT 127.0.0.1:{target_port} HTTP/1.1\r\nHost: 127.0.0.1:{target_port}\r\n\r\n");
    sraw.write_all(sconn.as_bytes()).await.unwrap();
    let (shead, _) = find_double_crlf(&mut sraw).await.unwrap();
    assert!(shead.contains("200 Connection Established"));
    sraw.write_all(b"GET /socks-tunnel HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut sbody = String::new();
    sraw.read_to_string(&mut sbody).await.unwrap();
    assert!(sbody.contains("hello-from-target:/socks-tunnel"));

    let (sup, sdown) = sfwd.traffic();
    assert!(sup > 0 && sdown > 0);
    sfwd.close().await;

    target_task.abort();
    http_proxy_task.abort();
    socks_task.abort();
}

#[tokio::test]
async fn forwarder_stealth_usage_endpoint_only_responds_with_extension_header() {
    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let (upstream_port, upstream_task) =
        spawn_http_upstream_proxy(None, Arc::clone(&upstream_hits)).await;

    let upstream = UpstreamProxy::new(
        "p-stealth",
        ProxyType::Http,
        "127.0.0.1",
        upstream_port,
        "",
        None,
        None,
    );
    let fwd = ProxyForwarder::open(ForwarderOptions::new(upstream, Logger::silent()))
        .await
        .unwrap();

    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", fwd.port())).unwrap())
        .build()
        .unwrap();

    // 1. With exact x-facet-usage header: answered locally, upstream never contacted
    let resp = client
        .get(FACET_USAGE_URL)
        .header(FACET_USAGE_HEADER, FACET_EXTENSION_ID)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let json: serde_json::Value = resp.json().await.unwrap();
    assert!(json.get("upload").is_some());
    assert!(json.get("download").is_some());
    assert!(json.get("total").is_some());
    assert!(json.get("bytesPerSecond").is_some());
    assert!(json.get("since").is_some());
    assert_eq!(upstream_hits.load(Ordering::Relaxed), 0);
    assert_eq!(fwd.traffic(), (0, 0));

    // 2. Without the header: forwarded to upstream normally (which fails DNS for .test -> 502)
    let resp_no_hdr = client.get(FACET_USAGE_URL).send().await.unwrap();
    assert_eq!(resp_no_hdr.status().as_u16(), 502);
    assert_eq!(upstream_hits.load(Ordering::Relaxed), 1);

    // 3. With wrong header value: also forwarded to upstream
    let resp_wrong_hdr = client
        .get(FACET_USAGE_URL)
        .header(FACET_USAGE_HEADER, "wrong-extension-id")
        .send()
        .await
        .unwrap();
    assert_eq!(resp_wrong_hdr.status().as_u16(), 502);
    assert_eq!(upstream_hits.load(Ordering::Relaxed), 2);

    fwd.close().await;
    upstream_task.abort();
}

#[tokio::test]
async fn socks5_client_classifies_auth_and_target_replies() {
    let (auth_port, auth_task) = spawn_socks5_server(Some(("good", "secret")), None).await;
    let err = connect_socks5(
        "127.0.0.1",
        auth_port,
        "127.0.0.1",
        80,
        "good",
        Some("wrong"),
    )
    .await
    .unwrap_err();
    assert!(err.is_auth_failed());
    assert!(!err.is_target_error());
    assert_eq!(err.to_string(), "Socks5 Authentication failed");
    assert_eq!(err.to_app_error().code, ErrorCode::ProxyAuthFailed);

    for (code, expected_label) in [
        (0x03, "NetworkUnreachable"),
        (0x04, "HostUnreachable"),
        (0x05, "ConnectionRefused"),
        (0x06, "TTLExpired"),
    ] {
        let (rep_port, rep_task) = spawn_socks5_server(None, Some(code)).await;
        let rep_err = connect_socks5("127.0.0.1", rep_port, "example.com", 443, "", None)
            .await
            .unwrap_err();
        assert!(!rep_err.is_auth_failed());
        assert!(rep_err.is_target_error());
        assert!(rep_err.to_string().contains(expected_label));
        rep_task.abort();
    }
    auth_task.abort();
}

#[tokio::test]
async fn checker_detects_real_ip_leak_and_auth_failure_and_success() {
    // Local trace + GeoIP mock HTTP targets
    let (trace_port, trace_task) = spawn_http_target(|_, _| {
        (
            200,
            "text/plain",
            "fl=1\nip=203.0.113.55\nloc=BR\n".to_string(),
        )
    })
    .await;

    let (geo_port, geo_task) = spawn_http_target(|path, _| {
        if path.starts_with("/fail") {
            (500, "text/plain", "boom".to_string())
        } else {
            (
                200,
                "application/json",
                serde_json::json!({
                    "ip": "203.0.113.55",
                    "country_code": "BR",
                    "country": "Brazil",
                    "region": "São Paulo",
                    "city": "São Paulo",
                    "timezone": "America/Sao_Paulo",
                    "latitude": "-23.55",
                    "longitude": "-46.63"
                })
                .to_string(),
            )
        }
    })
    .await;

    let (proxy_port, proxy_task) =
        spawn_http_upstream_proxy(Some(("u", "p")), Arc::new(AtomicUsize::new(0))).await;

    let mut overrides = HashMap::new();
    overrides.insert(
        GeoProviderId::Ipwhois,
        format!("http://127.0.0.1:{geo_port}/fail"),
    );
    overrides.insert(
        GeoProviderId::Geojs,
        format!("http://127.0.0.1:{geo_port}/geojs"),
    );
    let geo_client = Arc::new(GeoIpClient::new(GeoIpOptions {
        url_overrides: overrides,
        ..GeoIpOptions::with_static(GeoIpProvider::Auto, None)
    }));

    // 1. Real IP leak detection -> ProxyRealIp + launch_blocker blocks
    let real_ip_val = Arc::new(Mutex::new("203.0.113.55".to_string()));
    let real_ip_ref = Arc::clone(&real_ip_val);
    let probe = RealIpProbe::new(RealIpOptions {
        urls: vec!["http://local-real-ip.test/trace".to_string()],
        ttl: Duration::ZERO,
        fetcher: Some(Arc::new(move |_, _| {
            let ip = real_ip_ref.lock().unwrap().clone();
            Box::pin(async move { Ok(format!("ip={ip}\nloc=BR\n")) })
        })),
        ..RealIpOptions::default()
    });

    let checker = ProxyChecker::new(
        CheckerOptions::new(Arc::clone(&geo_client), Logger::silent())
            .with_trace_url(format!("http://127.0.0.1:{trace_port}/cdn-cgi/trace"))
            .with_real_ip(probe),
    );

    let good_upstream = UpstreamProxy::new(
        "p1",
        ProxyType::Http,
        "127.0.0.1",
        proxy_port,
        "u",
        Some("p".to_string()),
        None,
    );
    let leak_outcome = checker.check(&good_upstream, None).await;
    assert_eq!(leak_outcome.status, ProxyCheckStatus::Offline);
    assert_eq!(leak_outcome.exit_ip.as_deref(), Some("203.0.113.55"));
    assert_eq!(
        leak_outcome.error.as_ref().map(|e| e.code),
        Some(ErrorCode::ProxyRealIp)
    );
    assert!(launch_blocker(&leak_outcome).is_some());

    // 2. When real IP is different, proxy check succeeds & GeoIP falls back from ipwhois to geojs
    *real_ip_val.lock().unwrap() = "198.51.100.1".to_string();
    let ok_outcome = checker.check(&good_upstream, None).await;
    assert_eq!(ok_outcome.status, ProxyCheckStatus::Online);
    assert_eq!(ok_outcome.exit_ip.as_deref(), Some("203.0.113.55"));
    assert_eq!(ok_outcome.country_code.as_deref(), Some("BR"));
    assert_eq!(ok_outcome.timezone.as_deref(), Some("America/Sao_Paulo"));
    assert!(ok_outcome.error.is_none());
    assert!(launch_blocker(&ok_outcome).is_none());

    // 3. Wrong credentials -> ProxyAuthFailed + launch_blocker blocks
    let bad_http = UpstreamProxy::new(
        "p2",
        ProxyType::Http,
        "127.0.0.1",
        proxy_port,
        "u",
        Some("wrong-pass".to_string()),
        None,
    );
    let auth_fail = checker.check(&bad_http, None).await;
    assert_eq!(auth_fail.status, ProxyCheckStatus::Offline);
    assert_eq!(
        auth_fail.error.as_ref().map(|e| e.code),
        Some(ErrorCode::ProxyAuthFailed)
    );
    assert!(!auth_fail
        .error
        .as_ref()
        .unwrap()
        .message
        .contains("wrong-pass"));
    assert!(launch_blocker(&auth_fail).is_some());

    // 4. SOCKS5 wrong credentials -> ProxyAuthFailed
    let (socks_port, socks_task) = spawn_socks5_server(Some(("su", "sp")), None).await;
    let bad_socks = UpstreamProxy::new(
        "p3",
        ProxyType::Socks5,
        "127.0.0.1",
        socks_port,
        "su",
        Some("bad-socks-pass".to_string()),
        None,
    );
    let socks_auth_fail = checker.check(&bad_socks, None).await;
    assert_eq!(socks_auth_fail.status, ProxyCheckStatus::Offline);
    assert_eq!(
        socks_auth_fail.error.as_ref().map(|e| e.code),
        Some(ErrorCode::ProxyAuthFailed)
    );

    trace_task.abort();
    geo_task.abort();
    proxy_task.abort();
    socks_task.abort();
}

#[tokio::test]
async fn pool_samples_traffic_and_rotate_ip_closes_connections() {
    let (target_port, target_task) =
        spawn_http_target(|_, _| (200, "text/plain", "ok".to_string())).await;
    let (proxy_port, proxy_task) =
        spawn_http_upstream_proxy(None, Arc::new(AtomicUsize::new(0))).await;

    let current_exit_ip = Arc::new(Mutex::new("198.51.100.10".to_string()));
    let exit_ip_for_trace = Arc::clone(&current_exit_ip);
    let (trace_port, trace_task) = spawn_http_target(move |_, _| {
        let ip = exit_ip_for_trace.lock().unwrap().clone();
        (200, "text/plain", format!("ip={ip}\nloc=US\n"))
    })
    .await;

    let exit_ip_for_rotate = Arc::clone(&current_exit_ip);
    let (rotate_port, rotate_task) = spawn_http_target(move |_, _| {
        *exit_ip_for_rotate.lock().unwrap() = "198.51.100.99".to_string();
        (200, "text/plain", "rotated".to_string())
    })
    .await;

    let traffic_events: Arc<Mutex<Vec<RuntimeTrafficEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events_ref = Arc::clone(&traffic_events);
    let pool = ForwarderPool::new(
        ForwarderPoolOptions::new(Logger::silent())
            .with_traffic_interval(Duration::from_millis(50))
            .with_on_traffic(Arc::new(move |ev| {
                events_ref.lock().unwrap().push(ev);
            })),
    );

    let upstream = UpstreamProxy::new(
        "proxy-rot",
        ProxyType::Http,
        "127.0.0.1",
        proxy_port,
        "",
        None,
        Some(format!("http://127.0.0.1:{rotate_port}/rotate")),
    );
    let local_port = pool
        .open("prof-1", "proxy-rot", upstream.clone(), None)
        .await
        .unwrap();

    // Make a request so traffic > 0 and wait for sampler tick
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{local_port}")).unwrap())
        .build()
        .unwrap();
    let _ = client
        .get(format!("http://127.0.0.1:{target_port}/ping"))
        .send()
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        traffic_events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.profile_id == "prof-1" && e.total > 0),
        "expected traffic sample for prof-1"
    );

    // Seed GeoIP cache for the new IP so checker succeeds immediately after rotation
    let geo = Arc::new(GeoIpClient::new(GeoIpOptions::with_static(
        GeoIpProvider::Auto,
        None,
    )));
    geo.remember(
        "198.51.100.99",
        &ProxyGeo {
            country_code: Some("US".to_string()),
            country_name: Some("United States".to_string()),
            ..ProxyGeo::default()
        },
        chrono::Utc::now().timestamp_millis(),
    );
    let checker = ProxyChecker::new(
        CheckerOptions::new(geo, Logger::silent())
            .with_trace_url(format!("http://127.0.0.1:{trace_port}/cdn-cgi/trace")),
    );

    let rotated = rotate_ip(
        &checker,
        Some(&pool),
        RotateOptions {
            proxy_id: "proxy-rot".to_string(),
            change_ip_url: format!("http://127.0.0.1:{rotate_port}/rotate"),
            previous_ip: Some("198.51.100.10".to_string()),
            upstream,
            attempts: 2,
            delay: Duration::from_millis(10),
            timeout: Duration::from_secs(2),
        },
        None,
    )
    .await
    .unwrap();

    assert!(rotated.changed);
    assert_eq!(rotated.current_ip.as_deref(), Some("198.51.100.99"));
    assert_eq!(rotated.running_profile_ids, vec!["prof-1".to_string()]);

    pool.close_all().await;
    target_task.abort();
    proxy_task.abort();
    trace_task.abort();
    rotate_task.abort();
}

#[tokio::test]
async fn check_limiter_enforces_limit_and_cancellation() {
    let limiter = Arc::new(CheckLimiter::new(2));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..6 {
        let lim = Arc::clone(&limiter);
        let act = Arc::clone(&active);
        let pk = Arc::clone(&peak);
        handles.push(tokio::spawn(async move {
            lim.run(None, || async {
                let cur = act.fetch_add(1, Ordering::SeqCst) + 1;
                pk.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                act.fetch_sub(1, Ordering::SeqCst);
            })
            .await
        }));
    }
    for h in handles {
        h.await.unwrap().unwrap();
    }
    assert!(peak.load(Ordering::SeqCst) <= 2);

    let cancel = CancelToken::new();
    cancel.cancel();
    let res = limiter.run(Some(&cancel), || async { 42 }).await;
    assert_eq!(res.unwrap_err().code, ErrorCode::Cancelled);
}
