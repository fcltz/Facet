use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use facet_core::archive::apply_pending_restore;
use facet_core::container::{platform_name, ContainerOptions, FacetContainer, HeadlessDialogProvider};
use facet_core::logger::{LogLevel, Logger, LoggerOptions};
use facet_core::paths::AppPaths;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};
use tower_http::services::ServeDir;

const INVOKE_CHANNELS_JS: &str = r#"[
  "app.getInfo",
  "fingerprint.generate",
  "fingerprint.session",
  "browser.getInfo",
  "browser.detect",
  "browser.validate",
  "browser.selectExecutable",
  "browser.openProfileFolder",
  "browser.updateStatus",
  "browser.checkUpdate",
  "browser.installUpdate",
  "settings.get",
  "settings.update",
  "settings.getGeoIpToken",
  "settings.setGeoIpToken",
  "profiles.list",
  "profiles.get",
  "profiles.create",
  "profiles.bulkCreate",
  "profiles.update",
  "profiles.clone",
  "profiles.moveToGroup",
  "profiles.assignProxy",
  "profiles.trash",
  "profiles.restore",
  "profiles.deletePermanently",
  "profiles.emptyTrash",
  "groups.list",
  "groups.create",
  "groups.update",
  "groups.delete",
  "tags.list",
  "tags.create",
  "tags.update",
  "tags.delete",
  "proxies.list",
  "proxies.get",
  "proxies.getPassword",
  "proxies.create",
  "proxies.update",
  "proxies.delete",
  "proxies.parseImport",
  "proxies.import",
  "proxies.check",
  "proxies.cancelCheck",
  "proxies.testDraft",
  "proxies.rotate",
  "extensions.list",
  "extensions.importFile",
  "extensions.importWebStore",
  "extensions.refresh",
  "extensions.replace",
  "extensions.setDefault",
  "extensions.setPreferences",
  "extensions.assign",
  "extensions.delete",
  "extensions.getConfig",
  "extensions.setConfig",
  "extensions.captureConfig",
  "extensions.profileState",
  "extensions.reapplyConfig",
  "runtime.statuses",
  "runtime.start",
  "runtime.stop",
  "runtime.restart",
  "cookies.status",
  "cookies.pickFile",
  "cookies.import",
  "cookies.export",
  "cookies.clearPending",
  "transfer.export",
  "transfer.pickImport",
  "transfer.unlock",
  "transfer.import",
  "transfer.discard",
  "jobs.cancel",
  "profilesRoot.pick",
  "profilesRoot.move",
  "backup.run",
  "backup.pickFolder",
  "backup.openFolder",
  "backup.pickRestore",
  "backup.restore",
  "cloud.getStatus",
  "cloud.configure",
  "cloud.test",
  "cloud.listRemote",
  "cloud.push",
  "cloud.pull",
  "cloud.deleteRemote"
]"#;

const EVENT_CHANNELS_JS: &str = r#"[
  "runtime.statusChanged",
  "fingerprint.changed",
  "runtime.proxyHealth",
  "runtime.traffic",
  "profiles.changed",
  "proxies.changed",
  "proxies.checkProgress",
  "extensions.changed",
  "extensions.configResult",
  "catalog.changed",
  "settings.changed",
  "jobs.progress",
  "cookies.applied",
  "browsers.changed",
  "browser.updateProgress",
  "cloud.changed"
]"#;

struct ServerState {
    container: Arc<FacetContainer>,
    dist_dir: PathBuf,
    event_tx: broadcast::Sender<String>,
}

struct CliArgs {
    port: u16,
    dist_dir: PathBuf,
    user_data_dir: Option<PathBuf>,
}

fn parse_args() -> CliArgs {
    let mut port: u16 = 0;
    let mut dist_dir = PathBuf::from("out/renderer");
    let mut user_data_dir: Option<PathBuf> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => {
                if let Some(v) = args.next() {
                    port = v.parse().expect("--port deve ser um inteiro u16 válido");
                }
            }
            "--dist" => {
                if let Some(v) = args.next() {
                    dist_dir = PathBuf::from(v);
                }
            }
            "--user-data" => {
                if let Some(v) = args.next() {
                    user_data_dir = Some(PathBuf::from(v));
                }
            }
            other => {
                if let Some(v) = other.strip_prefix("--port=") {
                    port = v.parse().expect("--port deve ser um inteiro u16 válido");
                } else if let Some(v) = other.strip_prefix("--dist=") {
                    dist_dir = PathBuf::from(v);
                } else if let Some(v) = other.strip_prefix("--user-data=") {
                    user_data_dir = Some(PathBuf::from(v));
                }
            }
        }
    }

    CliArgs {
        port,
        dist_dir,
        user_data_dir,
    }
}

fn inject_bridge_and_csp(html: &str) -> String {
    let updated_csp = html.replacen(
        "connect-src 'self'",
        "connect-src 'self' ws://127.0.0.1:* http://127.0.0.1:*",
        1,
    );
    let bridge_tag = "<script src=\"/__facet_bridge.js\"></script>";
    if let Some(pos) = updated_csp.find("</head>") {
        let mut out = String::with_capacity(updated_csp.len() + bridge_tag.len() + 1);
        out.push_str(&updated_csp[..pos]);
        out.push_str(bridge_tag);
        out.push_str(&updated_csp[pos..]);
        out
    } else {
        format!("{bridge_tag}\n{updated_csp}")
    }
}

async fn serve_index(State(state): State<Arc<ServerState>>) -> Response {
    let index_path = state.dist_dir.join("index.html");
    match tokio::fs::read_to_string(&index_path).await {
        Ok(html) => {
            let body = inject_bridge_and_csp(&html);
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                body,
            )
                .into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Falha ao ler {}: {err}", index_path.display()),
        )
            .into_response(),
    }
}

async fn serve_bridge(State(state): State<Arc<ServerState>>) -> Response {
    let settings = state.container.repos.settings.load().unwrap_or_default();
    let lang_json = serde_json::to_string(&settings.language).unwrap_or_else(|_| "\"pt-BR\"".to_string());
    let theme_json = serde_json::to_string(&settings.theme).unwrap_or_else(|_| "\"system\"".to_string());
    let welcome_js = if settings.onboarding_completed { "false" } else { "true" };
    let platform_json = serde_json::to_string(platform_name()).unwrap_or_else(|_| "\"linux\"".to_string());

    let script = format!(
        r#"(() => {{
  const INVOKE_CHANNELS = new Set({INVOKE_CHANNELS_JS});
  const EVENT_CHANNELS = new Set({EVENT_CHANNELS_JS});
  const listeners = new Map();
  const pending = new Map();
  const queue = [];
  let nextId = 1;
  let ws = null;
  let closing = false;

  let currentTheme = {theme_json};
  const DARK_QUERY = "(prefers-color-scheme: dark)";
  const realMatchMedia = window.matchMedia.bind(window);
  const realDarkMql = realMatchMedia(DARK_QUERY);
  const darkMediaListeners = new Set();

  function isDarkNow() {{
    if (currentTheme === "dark") return true;
    if (currentTheme === "light") return false;
    return realDarkMql.matches;
  }}

  function notifyThemeListeners() {{
    const matches = isDarkNow();
    const ev = {{ matches, media: DARK_QUERY }};
    for (const fn of [...darkMediaListeners]) {{
      try {{ fn(ev); }} catch {{}}
    }}
  }}

  function setBridgeTheme(nextTheme) {{
    if (nextTheme === "light" || nextTheme === "dark" || nextTheme === "system") {{
      if (currentTheme !== nextTheme) {{
        currentTheme = nextTheme;
        notifyThemeListeners();
      }}
    }}
  }}

  realDarkMql.addEventListener("change", () => {{
    if (currentTheme === "system") notifyThemeListeners();
  }});

  window.matchMedia = function(query) {{
    if (query === DARK_QUERY) {{
      return {{
        media: DARK_QUERY,
        get matches() {{ return isDarkNow(); }},
        onchange: null,
        addEventListener(type, fn) {{
          if (type === "change" && typeof fn === "function") darkMediaListeners.add(fn);
        }},
        removeEventListener(type, fn) {{
          if (type === "change") darkMediaListeners.delete(fn);
        }},
        addListener(fn) {{
          if (typeof fn === "function") darkMediaListeners.add(fn);
        }},
        removeListener(fn) {{
          darkMediaListeners.delete(fn);
        }},
        dispatchEvent() {{ return true; }},
      }};
    }}
    return realMatchMedia(query);
  }};

  function wsUrl() {{
    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    return proto + "//" + window.location.host + "/__facet_ws";
  }}

  function flushQueue() {{
    if (!ws || ws.readyState !== WebSocket.OPEN) return;
    while (queue.length > 0) {{
      ws.send(queue.shift());
    }}
  }}

  function failAllPending(message) {{
    for (const [id, entry] of pending.entries()) {{
      pending.delete(id);
      entry.resolve({{ ok: false, error: {{ code: "INTERNAL_ERROR", message }} }});
    }}
  }}

  function ensureSocket() {{
    if (closing) return;
    if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) {{
      return;
    }}
    ws = new WebSocket(wsUrl());
    ws.addEventListener("open", () => {{
      flushQueue();
    }});
    ws.addEventListener("message", (event) => {{
      let msg;
      try {{
        msg = JSON.parse(event.data);
      }} catch {{
        return;
      }}
      if (msg && msg.type === "response" && Object.prototype.hasOwnProperty.call(msg, "id")) {{
        const entry = pending.get(msg.id);
        if (entry) {{
          pending.delete(msg.id);
          if (
            (entry.channel === "settings.get" || entry.channel === "settings.update") &&
            msg.result &&
            msg.result.ok &&
            msg.result.data
          ) {{
            setBridgeTheme(msg.result.data.theme);
          }}
          entry.resolve(msg.result);
        }}
      }} else if (msg && msg.type === "event" && typeof msg.channel === "string") {{
        if (msg.channel === "settings.changed" && msg.payload) {{
          setBridgeTheme(msg.payload.theme);
        }}
        const set = listeners.get(msg.channel);
        if (set) {{
          for (const fn of [...set]) {{
            try {{
              fn(msg.payload);
            }} catch {{}}
          }}
        }}
      }}
    }});
    ws.addEventListener("close", () => {{
      failAllPending("Conexão WebSocket com facet-test-server encerrada");
    }});
    ws.addEventListener("error", () => {{
      failAllPending("Erro na conexão WebSocket com facet-test-server");
    }});
  }}

  window.addEventListener("beforeunload", () => {{
    closing = true;
    if (ws) {{
      try {{ ws.close(); }} catch {{}}
    }}
  }});

  ensureSocket();

  const bridge = Object.freeze({{
    invoke(channel, input) {{
      if (!INVOKE_CHANNELS.has(channel)) {{
        return Promise.resolve({{
          ok: false,
          error: {{ code: "UNKNOWN_CHANNEL", message: "Canal não permitido: " + channel }},
        }});
      }}
      return new Promise((resolve) => {{
        const id = nextId++;
        pending.set(id, {{ resolve, channel }});
        const frame = JSON.stringify({{
          id,
          channel,
          input: input === undefined ? null : input,
        }});
        ensureSocket();
        if (ws && ws.readyState === WebSocket.OPEN) {{
          ws.send(frame);
        }} else {{
          queue.push(frame);
        }}
      }});
    }},
    on(event, listener) {{
      if (!EVENT_CHANNELS.has(event)) {{
        throw new Error("Evento não permitido: " + event);
      }}
      ensureSocket();
      let set = listeners.get(event);
      if (!set) {{
        set = new Set();
        listeners.set(event, set);
      }}
      set.add(listener);
      return () => {{
        const cur = listeners.get(event);
        if (cur) cur.delete(listener);
      }};
    }},
    platform: {platform_json},
    initialLanguage: {lang_json},
    initialWelcome: {welcome_js},
  }});

  Object.defineProperty(window, "api", {{
    value: bridge,
    writable: false,
    configurable: false,
    enumerable: true,
  }});
}})();
"#
    );

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        script,
    )
        .into_response()
}

#[derive(Deserialize)]
struct WsInvokeRequest {
    id: Value,
    channel: String,
    #[serde(default)]
    input: Value,
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<Arc<ServerState>>) -> Response {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(socket: WebSocket, state: Arc<ServerState>) {
    let mut event_rx = state.event_tx.subscribe();
    let (mut ws_sender, mut ws_receiver) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(256);

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if ws_sender.send(msg).await.is_err() {
                break;
            }
        }
    });

    let out_tx_events = out_tx.clone();
    let event_task = tokio::spawn(async move {
        loop {
            match event_rx.recv().await {
                Ok(text) => {
                    if out_tx_events.send(Message::Text(text)).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    while let Some(Ok(msg)) = ws_receiver.next().await {
        match msg {
            Message::Text(text) => {
                let parsed: Result<WsInvokeRequest, _> = serde_json::from_str(&text);
                let Ok(req) = parsed else {
                    continue;
                };
                let container = state.container.clone();
                let out_tx_resp = out_tx.clone();
                tokio::spawn(async move {
                    let result = container.dispatch_invoke(&req.channel, req.input).await;
                    let envelope = json!({
                        "type": "response",
                        "id": req.id,
                        "result": result,
                    });
                    if let Ok(payload) = serde_json::to_string(&envelope) {
                        let _ = out_tx_resp.send(Message::Text(payload)).await;
                    }
                });
            }
            Message::Close(_) => break,
            Message::Ping(data) => {
                let _ = out_tx.send(Message::Pong(data)).await;
            }
            _ => {}
        }
    }

    event_task.abort();
    drop(out_tx);
    let _ = writer_task.await;
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

fn find_workspace_resource_dirs(dist_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd.join("resources"));
        dirs.push(cwd);
    }
    if let Some(parent) = dist_dir.parent().and_then(|p| p.parent()) {
        dirs.push(parent.join("resources"));
    }
    dirs
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args();
    let paths = match &args.user_data_dir {
        Some(dir) => AppPaths::from_user_data(dir),
        None => AppPaths::resolve_default()?,
    };
    paths.ensure_base_dirs()?;

    let logger = Logger::new(LoggerOptions {
        min_level: LogLevel::Info,
        mirror_to_console: false,
        ..LoggerOptions::new(&paths.logs_dir)
    })?;

    if let Err(err) = apply_pending_restore(&paths, &logger) {
        logger.error(format!("Falha ao aplicar restore pendente: {}", err.message));
    }

    let (event_tx, _) = broadcast::channel::<String>(512);
    let event_tx_emit = event_tx.clone();
    let emit = Arc::new(move |channel: &str, payload: Value| {
        if let Ok(msg) = serde_json::to_string(&json!({
            "type": "event",
            "channel": channel,
            "payload": payload,
        })) {
            let _ = event_tx_emit.send(msg);
        }
    });

    let mut opts = ContainerOptions::headless(paths, emit);
    opts.logger = Some(logger);
    opts.dialogs = Arc::new(HeadlessDialogProvider::new());
    opts.resource_dirs = find_workspace_resource_dirs(&args.dist_dir);

    let container = FacetContainer::build(opts)?;
    container.initialize().await?;

    let state = Arc::new(ServerState {
        container: container.clone(),
        dist_dir: args.dist_dir.clone(),
        event_tx,
    });

    let static_service = ServeDir::new(&args.dist_dir).append_index_html_on_directories(false);

    let app = Router::new()
        .route("/", get(serve_index))
        .route("/index.html", get(serve_index))
        .route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }))
        .route("/__facet_bridge.js", get(serve_bridge))
        .route("/__facet_ws", get(ws_handler))
        .fallback_service(static_service)
        .with_state(state);

    let bind_addr = SocketAddr::from(([127, 0, 0, 1], args.port));
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;

    println!("FACET_TEST_SERVER_READY=http://{local_addr}");
    let _ = std::io::stdout().flush();

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    container.shutdown().await;
    Ok(())
}
