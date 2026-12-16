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

fn main() {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("APPIMAGE").is_some()
            && std::env::var_os("__EGL_VENDOR_LIBRARY_FILENAMES").is_none()
            && Path::new("/usr/share/glvnd/egl_vendor.d/50_mesa.json").exists()
        {
            unsafe {
                std::env::set_var(
                    "__EGL_VENDOR_LIBRARY_FILENAMES",
                    "/usr/share/glvnd/egl_vendor.d/50_mesa.json",
                );
            }
        }
        if Path::new("/proc/driver/nvidia").exists() {
            if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
                unsafe {
                    std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
                }
            }
            if std::env::var_os("WEBKIT_SKIA_GPU_PAINTING_THREADS").is_none() {
                unsafe {
                    std::env::set_var("WEBKIT_SKIA_GPU_PAINTING_THREADS", "0");
                }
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
            let close_container = container.clone();
            let close_handle = app_handle.clone();
            main_window.on_window_event(move |event| {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    if !shutting_down.swap(true, Ordering::SeqCst) {
                        api.prevent_close();
                        let c = close_container.clone();
                        let h = close_handle.clone();
                        tauri::async_runtime::spawn(async move {
                            c.shutdown().await;
                            if let Some(win) = h.get_webview_window("main") {
                                let _ = win.destroy();
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                            h.exit(0);
                        });
                    }
                }
            });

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
