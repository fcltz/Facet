use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use crate::error::{AppError, AppResult, ErrorCode};

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

type PendingMap = HashMap<u64, oneshot::Sender<AppResult<Value>>>;
type EventListenerMap = HashMap<String, Vec<mpsc::UnboundedSender<CdpEvent>>>;

pub struct CdpClient {
    sequence: AtomicU64,
    closed: AtomicBool,
    out_tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<PendingMap>>,
    listeners: Arc<Mutex<EventListenerMap>>,
    close_tx: watch::Sender<bool>,
    close_callbacks: Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>>,
}

impl std::fmt::Debug for CdpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdpClient")
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish()
    }
}

impl CdpClient {
    /// Connects to a local Chrome DevTools Protocol WebSocket endpoint (`ws://127.0.0.1:...`).
    pub async fn connect(endpoint: &str, timeout_ms: u64) -> AppResult<Arc<Self>> {
        let parsed = Url::parse(endpoint).map_err(|err| {
            AppError::new(
                ErrorCode::BrowserStartFailed,
                format!("Endpoint CDP inválido: {err}"),
            )
        })?;
        if parsed.scheme() != "ws" || parsed.host_str() != Some("127.0.0.1") {
            return Err(AppError::new(
                ErrorCode::BrowserStartFailed,
                "CDP deve ser local (ws://127.0.0.1:...)",
            ));
        }

        let connect_fut = tokio_tungstenite::connect_async(endpoint);
        let (ws_stream, _) = tokio::time::timeout(Duration::from_millis(timeout_ms), connect_fut)
            .await
            .map_err(|_| {
                AppError::new(
                    ErrorCode::BrowserStartFailed,
                    "Timeout ao conectar ao endpoint CDP local",
                )
            })?
            .map_err(|err| {
                AppError::new(
                    ErrorCode::BrowserStartFailed,
                    format!("Falha na conexão WebSocket CDP: {err}"),
                )
            })?;

        let (mut sink, mut stream) = ws_stream.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let (close_tx, _) = watch::channel(false);

        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let listeners: Arc<Mutex<EventListenerMap>> = Arc::new(Mutex::new(HashMap::new()));
        let close_callbacks: Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>> =
            Arc::new(Mutex::new(Vec::new()));

        let client = Arc::new(Self {
            sequence: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            out_tx,
            pending: pending.clone(),
            listeners: listeners.clone(),
            close_tx,
            close_callbacks: close_callbacks.clone(),
        });

        let write_client = Arc::downgrade(&client);
        tokio::spawn(async move {
            while let Some(text) = out_rx.recv().await {
                if sink.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
            if let Some(c) = write_client.upgrade() {
                c.did_close();
            }
        });

        let read_client = Arc::downgrade(&client);
        tokio::spawn(async move {
            while let Some(msg_res) = stream.next().await {
                let msg = match msg_res {
                    Ok(m) => m,
                    Err(_) => break,
                };
                let text = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Binary(b) => match String::from_utf8(b.to_vec()) {
                        Ok(s) => s,
                        Err(_) => continue,
                    },
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => continue,
                };

                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                if let Some(id) = value.get("id").and_then(|v| v.as_u64()) {
                    let tx = pending.lock().ok().and_then(|mut map| map.remove(&id));
                    if let Some(tx) = tx {
                        if let Some(err_obj) = value.get("error") {
                            let msg = err_obj
                                .get("message")
                                .and_then(|m| m.as_str())
                                .unwrap_or("Erro CDP desconhecido")
                                .to_string();
                            let _ = tx.send(Err(AppError::new(ErrorCode::BrowserStartFailed, msg)));
                        } else {
                            let result = value.get("result").cloned().unwrap_or(Value::Null);
                            let _ = tx.send(Ok(result));
                        }
                    }
                } else if let Some(method) = value.get("method").and_then(|m| m.as_str()) {
                    let event = CdpEvent {
                        method: method.to_string(),
                        params: value.get("params").cloned().unwrap_or(Value::Null),
                        session_id: value
                            .get("sessionId")
                            .and_then(|s| s.as_str())
                            .map(str::to_string),
                    };
                    if let Ok(mut map) = listeners.lock() {
                        if let Some(senders) = map.get_mut(method) {
                            senders.retain(|sender| sender.send(event.clone()).is_ok());
                        }
                    }
                }
            }
            if let Some(c) = read_client.upgrade() {
                c.did_close();
            }
        });

        Ok(client)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub async fn send(
        &self,
        method: &str,
        params: Option<Value>,
        session_id: Option<&str>,
        timeout_ms: u64,
    ) -> AppResult<Value> {
        if self.is_closed() {
            return Err(AppError::new(
                ErrorCode::BrowserDisconnected,
                "Conexão CDP encerrada",
            ));
        }
        let id = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let mut payload = json!({
            "id": id,
            "method": method,
        });
        if let Some(obj) = payload.as_object_mut() {
            if let Some(p) = params {
                obj.insert("params".to_string(), p);
            }
            if let Some(sid) = session_id {
                obj.insert("sessionId".to_string(), Value::String(sid.to_string()));
            }
        }
        let text = serde_json::to_string(&payload)?;
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self
                .pending
                .lock()
                .map_err(|_| AppError::internal("CDP pending mutex poisoned"))?;
            if self.is_closed() {
                return Err(AppError::new(
                    ErrorCode::BrowserDisconnected,
                    "Conexão CDP encerrada",
                ));
            }
            guard.insert(id, tx);
        }

        if self.out_tx.send(text).is_err() {
            if let Ok(mut guard) = self.pending.lock() {
                guard.remove(&id);
            }
            self.did_close();
            return Err(AppError::new(
                ErrorCode::BrowserDisconnected,
                "Conexão CDP encerrada ao enviar comando",
            ));
        }

        match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(AppError::new(
                ErrorCode::BrowserDisconnected,
                "Conexão CDP perdida",
            )),
            Err(_) => {
                if let Ok(mut guard) = self.pending.lock() {
                    guard.remove(&id);
                }
                Err(AppError::new(
                    ErrorCode::BrowserDisconnected,
                    format!("Timeout CDP: {method}"),
                ))
            }
        }
    }

    pub fn on(&self, method: &str) -> mpsc::UnboundedReceiver<CdpEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        if let Ok(mut map) = self.listeners.lock() {
            map.entry(method.to_string()).or_default().push(tx);
        }
        rx
    }

    pub fn on_close(&self) -> watch::Receiver<bool> {
        self.close_tx.subscribe()
    }

    pub fn on_close_callback(&self, cb: impl FnOnce() + Send + 'static) {
        if self.is_closed() {
            cb();
            return;
        }
        if let Ok(mut cbs) = self.close_callbacks.lock() {
            if self.is_closed() {
                drop(cbs);
                cb();
            } else {
                cbs.push(Box::new(cb));
            }
        }
    }

    pub fn close(&self) {
        self.did_close();
    }

    fn did_close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.close_tx.send(true);
        if let Ok(mut map) = self.pending.lock() {
            for (_, tx) in map.drain() {
                let _ = tx.send(Err(AppError::new(
                    ErrorCode::BrowserDisconnected,
                    "Conexão CDP perdida",
                )));
            }
        }
        if let Ok(mut map) = self.listeners.lock() {
            map.clear();
        }
        if let Ok(mut cbs) = self.close_callbacks.lock() {
            for cb in cbs.drain(..) {
                cb();
            }
        }
    }
}

pub fn parse_devtools_active_port(content: &str) -> Option<(u16, String)> {
    let mut lines = content.trim().lines();
    let port_str = lines.next()?.trim();
    let path_str = lines.next()?.trim();
    let port: u16 = port_str.parse().ok()?;
    if port == 0 {
        return None;
    }
    if !path_str.starts_with("/devtools/browser/") {
        return None;
    }
    let suffix = &path_str["/devtools/browser/".len()..];
    if suffix.is_empty()
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some((port, path_str.to_string()))
}

fn read_devtools_active_port(dir: &Path) -> Option<(u16, String)> {
    let content = std::fs::read_to_string(dir.join("DevToolsActivePort")).ok()?;
    parse_devtools_active_port(&content)
}

/// Watches `dir` with `notify` to detect `DevToolsActivePort` as soon as Chromium writes it,
/// avoiding fixed-interval polling.
pub async fn wait_for_devtools_port(dir: &Path, timeout: Duration) -> AppResult<(u16, String)> {
    std::fs::create_dir_all(dir)?;
    let notify_signal = Arc::new(Notify::new());
    let signal_clone = notify_signal.clone();

    let mut watcher: RecommendedWatcher =
        notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(ev) = res {
                let is_devtools = ev.paths.is_empty()
                    || ev.paths.iter().any(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .map(|n| n == "DevToolsActivePort")
                            .unwrap_or(true)
                    });
                if is_devtools {
                    signal_clone.notify_waiters();
                }
            }
        })
        .map_err(|err| {
            AppError::new(
                ErrorCode::BrowserStartFailed,
                format!("Não foi possível monitorar pasta do perfil: {err}"),
            )
        })?;

    watcher
        .watch(dir, RecursiveMode::NonRecursive)
        .map_err(|err| {
            AppError::new(
                ErrorCode::BrowserStartFailed,
                format!("Falha ao observar pasta do perfil para DevToolsActivePort: {err}"),
            )
        })?;

    let deadline = Instant::now() + timeout;
    loop {
        // Register notified future BEFORE reading the file to avoid missing a concurrent write.
        let notified = notify_signal.notified();
        if let Some(parsed) = read_devtools_active_port(dir) {
            return Ok(parsed);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(AppError::new(
                ErrorCode::BrowserStartFailed,
                "Ungoogled Chromium não respondeu ao CDP (DevToolsActivePort ausente ou inválido)",
            ));
        }
        let remaining = deadline.saturating_duration_since(now);
        // Wait for filesystem watcher notification (or timeout).
        let _ = tokio::time::timeout(remaining, notified).await;
    }
}
