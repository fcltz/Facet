#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use facet_core::archive::apply_pending_restore;
use facet_core::container::{
    platform_name, ContainerOptions, DialogProvider, FacetContainer,
};
use facet_core::error::{AppError, AppResult};
use facet_core::logger::{LogLevel, Logger, LoggerOptions};
use facet_core::models::common::Theme as FacetTheme;
use facet_core::models::profile::WindowSize;
use facet_core::paths::AppPaths;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State, Theme, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};

const BRIDGE_TEMPLATE: &str = include_str!("bridge.js");

struct TauriDialogProvider {
    app_handle: AppHandle,
}

impl TauriDialogProvider {
    fn filter_name(extensions: &[&str]) -> String {
        if extensions.is_empty() {
            "Arquivos".to_string()
        } else {
            extensions
                .iter()
                .map(|ext| format!("*.{}", ext.trim_start_matches('.')))
                .collect::<Vec<_>>()
                .join(", ")
        }
    }
}

impl DialogProvider for TauriDialogProvider {
    fn pick_open_file(&self, title: &str, extensions: &[&str]) -> Option<PathBuf> {
        let mut dialog = rfd::FileDialog::new().set_title(title);
        if !extensions.is_empty() {
            dialog = dialog.add_filter(Self::filter_name(extensions), extensions);
        }
        dialog.pick_file()
    }

    fn pick_save_file(
        &self,
        title: &str,
        default_name: &str,
        extensions: &[&str],
    ) -> Option<PathBuf> {
        let mut dialog = rfd::FileDialog::new()
            .set_title(title)
            .set_file_name(default_name);
        if !extensions.is_empty() {
            dialog = dialog.add_filter(Self::filter_name(extensions), extensions);
        }
        dialog.save_file()
    }

    fn pick_folder(&self, title: &str) -> Option<PathBuf> {
        rfd::FileDialog::new().set_title(title).pick_folder()
    }

    fn open_in_file_manager(&self, path: &Path) -> AppResult<()> {
        if !path.exists() {
            return Err(AppError::not_found("Pasta não encontrada"));
        }

        #[cfg(target_os = "windows")]
        let res = {
            if path.is_file() {
                Command::new("explorer")
                    .arg(format!("/select,{}", path.display()))
                    .spawn()
            } else {
                Command::new("explorer").arg(path).spawn()
            }
        };

        #[cfg(target_os = "macos")]
        let res = Command::new("open").arg(path).spawn();

        #[cfg(target_os = "linux")]
        let res = {
            let target = if path.is_file() {
                path.parent().unwrap_or(path)
            } else {
                path
            };
            Command::new("xdg-open").arg(target).spawn()
        };

        res.map(|_| ()).map_err(|e| {
            AppError::io(format!("Não foi possível abrir no gerenciador de arquivos: {e}"))
        })
    }

    fn request_restart_for_restore(&self) {
        self.app_handle.restart();
    }
}

fn to_tauri_theme(mode: FacetTheme) -> Option<Theme> {
    match mode {
        FacetTheme::Light => Some(Theme::Light),
        FacetTheme::Dark => Some(Theme::Dark),
        FacetTheme::System => None,
    }
}

fn parse_theme_from_settings(payload: &Value) -> Option<Option<Theme>> {
    let raw = payload.get("theme")?.as_str()?;
    let mode = match raw {
        "light" => FacetTheme::Light,
        "dark" => FacetTheme::Dark,
        "system" => FacetTheme::System,
        _ => return None,
    };
    Some(to_tauri_theme(mode))
}

fn render_bridge_script(language_json: &str, welcome: bool, platform_json: &str) -> String {
    BRIDGE_TEMPLATE
        .replace("__FACET_PLATFORM__", platform_json)
        .replace("__FACET_INITIAL_LANGUAGE__", language_json)
        .replace(
            "__FACET_INITIAL_WELCOME__",
            if welcome { "true" } else { "false" },
        )
}

#[tauri::command]
async fn facet_invoke(
    state: State<'_, Arc<FacetContainer>>,
    window: WebviewWindow,
    channel: String,
    input: Option<Value>,
) -> Result<Value, String> {
    if window.label() != "main" {
        return Err("Janela não autorizada para RPC".to_string());
    }
    let result = state
        .dispatch_invoke(&channel, input.unwrap_or(Value::Null))
        .await;
    serde_json::to_value(result).map_err(|err| err.to_string())
}

#[cfg(target_os = "linux")]
fn terminate_webkit_children() {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    let my_pid = std::process::id().to_string();

    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(pid_str) = file_name.to_str() else {
            continue;
        };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = pid_str.parse::<libc::pid_t>() else {
            continue;
        };
        if pid <= 0 {
            continue;
        }

        let Ok(status_text) = std::fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let mut name = None;
        let mut ppid = None;
        for line in status_text.lines() {
            if let Some(rest) = line.strip_prefix("Name:") {
                name = Some(rest.trim());
            } else if let Some(rest) = line.strip_prefix("PPid:") {
                ppid = Some(rest.trim());
            }
            if name.is_some() && ppid.is_some() {
                break;
            }
        }

        if ppid == Some(my_pid.as_str()) && name.is_some_and(|n| n.starts_with("WebKit")) {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                let mut status: libc::c_int = 0;
                while libc::waitpid(pid, &mut status, 0) == -1 {
                    if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                        break;
                    }
                }
            }
        }
    }
}

async fn shutdown_and_exit(
    shutting_down: Arc<AtomicBool>,
    container: Arc<FacetContainer>,
    app_handle: AppHandle,
) {
    if shutting_down.swap(true, Ordering::SeqCst) {
        return;
    }

    if let Some(win) = app_handle.get_webview_window("main") {
        let _ = win.hide();
    }

    container.shutdown().await;

    #[cfg(target_os = "linux")]
    {
        terminate_webkit_children();
        unsafe {
            libc::_exit(0);
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        app_handle.exit(0);
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    {
        let is_appimage = std::env::var_os("APPIMAGE").is_some();
        if is_appimage {
            if std::env::var_os("__EGL_VENDOR_LIBRARY_FILENAMES").is_none()
                && Path::new("/usr/share/glvnd/egl_vendor.d/50_mesa.json").exists()
            {
                unsafe {
                    std::env::set_var(
                        "__EGL_VENDOR_LIBRARY_FILENAMES",
                        "/usr/share/glvnd/egl_vendor.d/50_mesa.json",
                    );
                }
            }
            if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none()
                && Path::new("/proc/driver/nvidia").exists()
            {
                unsafe {
                    std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
                }
            }
        } else if Path::new("/proc/driver/nvidia").exists()
            && std::env::var_os("WEBKIT_DMABUF_RENDERER_DISABLE_GBM").is_none()
        {
            unsafe {
                std::env::set_var("WEBKIT_DMABUF_RENDERER_DISABLE_GBM", "1");
            }
        }
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.unminimize();
                let _ = win.show();
                let _ = win.set_focus();
            }
        }))
        .invoke_handler(tauri::generate_handler![facet_invoke])
        .setup(|app| {
            let paths = AppPaths::resolve_default()
                .map_err(|e| -> Box<dyn std::error::Error> { e.message.into() })?;
            paths
                .ensure_base_dirs()
                .map_err(|e| -> Box<dyn std::error::Error> { e.message.into() })?;

            let is_packaged = !cfg!(debug_assertions);
            let logger = Logger::new(LoggerOptions {
                min_level: LogLevel::Info,
                mirror_to_console: !is_packaged,
                ..LoggerOptions::new(&paths.logs_dir)
            })?;

            if let Err(err) = apply_pending_restore(&paths, &logger) {
                logger.error(format!(
                    "Falha ao aplicar restore pendente na inicialização: {}",
                    err.message
                ));
            }

            let app_handle = app.handle().clone();
            let dialogs = Arc::new(TauriDialogProvider {
                app_handle: app_handle.clone(),
            });

            let emit_handle = app_handle.clone();
            let emit = Arc::new(move |channel: &str, payload: Value| {
                if channel == "settings.changed" {
                    if let Some(next_theme) = parse_theme_from_settings(&payload) {
                        if let Some(win) = emit_handle.get_webview_window("main") {
                            let _ = win.set_theme(next_theme);
                        }
                    }
                }
                let _ = emit_handle.emit_to(
                    "main",
                    "facet://event",
                    json!({
                        "channel": channel,
                        "payload": payload,
                    }),
                );
            });

            let mut resource_dirs = Vec::new();
            if let Ok(res_dir) = app.path().resource_dir() {
                resource_dirs.push(res_dir);
            }
            #[cfg(target_os = "linux")]
            for fallback_dir in [
                Path::new("/usr/lib/Facet Browsers Antidetect"),
                Path::new("/usr/lib/facet-browsers-antidetect"),
            ] {
                if fallback_dir.is_dir() && !resource_dirs.iter().any(|p| p == fallback_dir) {
                    resource_dirs.push(fallback_dir.to_path_buf());
                }
            }

            let work_area_handle = app_handle.clone();
            let work_area = Arc::new(move || {
                work_area_handle
                    .primary_monitor()
                    .ok()
                    .flatten()
                    .map(|m| {
                        let scale = m.scale_factor();
                        let size = m.size().to_logical::<u32>(scale);
                        WindowSize {
                            width: size.width,
                            height: size.height,
                        }
                    })
            });

            let mut opts = ContainerOptions::headless(paths, emit);
            opts.dialogs = dialogs;
            opts.logger = Some(logger);
            opts.is_packaged = is_packaged;
            opts.resource_dirs = resource_dirs;
            opts.work_area = Some(work_area);

            let container = FacetContainer::build(opts)
                .map_err(|e| -> Box<dyn std::error::Error> { e.message.into() })?;
            app.manage(container.clone());

            let settings = container.repos.settings.load().unwrap_or_default();
            let lang_json = serde_json::to_string(&settings.language)
                .unwrap_or_else(|_| "\"pt-BR\"".to_string());
            let platform_json = serde_json::to_string(platform_name())
                .unwrap_or_else(|_| "\"linux\"".to_string());
            let init_script =
                render_bridge_script(&lang_json, !settings.onboarding_completed, &platform_json);

            let start_hidden = std::env::args().any(|arg| arg == "--background");
            let main_window =
                WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                    .title("Facet Browsers Antidetect")
                    .inner_size(1280.0, 820.0)
                    .min_inner_size(960.0, 640.0)
                    .theme(to_tauri_theme(settings.theme))
                    .visible(!start_hidden)
                    .initialization_script(&init_script)
                    .build()?;

            let shutting_down = Arc::new(AtomicBool::new(false));
            let close_shutting = Arc::clone(&shutting_down);
            let close_container = Arc::clone(&container);
            let close_handle = app_handle.clone();
            main_window.on_window_event(move |event| {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    tauri::async_runtime::spawn(shutdown_and_exit(
                        Arc::clone(&close_shutting),
                        Arc::clone(&close_container),
                        close_handle.clone(),
                    ));
                }
            });

            #[cfg(target_os = "linux")]
            {
                let sig_shutting = Arc::clone(&shutting_down);
                let sig_container = Arc::clone(&container);
                let sig_handle = app_handle.clone();
                tauri::async_runtime::spawn(async move {
                    use tokio::signal::unix::{signal, SignalKind};
                    let mut sigterm = match signal(SignalKind::terminate()) {
                        Ok(s) => s,
                        Err(_) => return,
                    };
                    let mut sigint = match signal(SignalKind::interrupt()) {
                        Ok(s) => s,
                        Err(_) => return,
                    };
                    tokio::select! {
                        _ = sigterm.recv() => {},
                        _ = sigint.recv() => {},
                    }
                    shutdown_and_exit(sig_shutting, sig_container, sig_handle).await;
                });
            }

            let init_container = container.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(err) = init_container.initialize().await {
                    init_container.logger.error(format!(
                        "Falha ao inicializar container: {}",
                        err.message
                    ));
                }
            });

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("erro ao executar Facet");
}
