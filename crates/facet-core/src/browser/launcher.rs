use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::json;
use tokio::sync::{watch, Mutex as AsyncMutex, Semaphore};
use url::Url;

use crate::constants::{
    BROWSER_NAME_UNGOOGLED, FACET_EXTENSION_ID, RESERVED_ARG_PREFIXES,
};
use crate::db::{BrowserCacheRepository, ProfileDbPatch, ProfileRepository, SessionRepository};
use crate::error::{AppError, AppErrorPayload, AppResult, ErrorCode};
use crate::logger::Logger;
use crate::models::browser::BrowserInfo;
use crate::models::common::BrowserKind;
use crate::models::events::RuntimeStatusEvent;
use crate::models::fingerprint::{FingerprintConfig, FingerprintSessionState};
use crate::models::profile::{
    Profile, ProfileListItem, ProfileSession, RuntimeStatus, SessionPhase, WindowSize,
};
use crate::models::proxy::ProxyGeo;
use crate::models::settings::AppSettings;
use crate::paths::AppPaths;

use super::cdp::{wait_for_devtools_port, CdpClient};
use super::cookies::PendingCookieApplier;
use super::data::fingerprint_device;
use super::extensions::{ExtensionRuntime, StartupTabGuard};
use super::fingerprint::{
    capabilities_for, geo_permission, probe_browser_info, resolve_fingerprint, same_fingerprint,
    FingerprintController, HostLocale,
};
use super::identity::{
    identity_label, rename_identity, ungroup_identity_tabs, ProfileIdentityStore,
    IDENTITY_EXTENSION_ID,
};
use super::preferences::{
    clear_native_session, prepare_preferences, PreferenceOptions, WebrtcPolicy,
};
use super::process::{
    assert_directory_idle, find_processes, identity_still_matches, inspect_process,
    process_uses_directory, same_path, terminate_owned_process, wait_for_exit, ProcessIdentity,
};
use super::taskbar::{WindowIdentity, WindowIdentityTarget};
use super::updater::BrowserUpdater;

pub const MAX_CONCURRENT_LAUNCHES: usize = 16;

pub const DEFAULT_WINDOW: WindowSize = WindowSize {
    width: 1280,
    height: 800,
};
pub const WINDOW_FRAME: WindowSize = WindowSize {
    width: 16,
    height: 89,
};
pub const MIN_WINDOW_WIDTH: u32 = 516;

pub const RESTORE_SESSION_FLAG: &str = "--restore-last-session";
pub const UNGOOGLED_NOISE_FLAGS: &[&str] = &[
    "--fingerprinting-canvas-image-data-noise",
    "--fingerprinting-canvas-measuretext-noise",
    "--fingerprinting-client-rects-noise",
];

#[derive(Debug, Clone)]
pub struct ProfileWindow {
    pub window: WindowSize,
    pub scale: f64,
}

pub fn profile_window(
    config: &FingerprintConfig,
    requested: Option<&WindowSize>,
    work_area: Option<&WindowSize>,
) -> ProfileWindow {
    let device = if config.mode == crate::models::fingerprint::FingerprintMode::Emulated {
        fingerprint_device(config.os, config.device.as_deref())
    } else {
        None
    };
    let Some(dev) = device else {
        return ProfileWindow {
            window: requested.cloned().unwrap_or_else(|| DEFAULT_WINDOW.clone()),
            scale: 1.0,
        };
    };
    let vw = dev.screen.width as f64;
    let vh = dev.viewport_height as f64;
    let mut win = requested.cloned().unwrap_or(WindowSize {
        width: (dev.screen.width + WINDOW_FRAME.width).max(MIN_WINDOW_WIDTH),
        height: dev.viewport_height + WINDOW_FRAME.height,
    });
    if let Some(area) = work_area {
        win.width = win.width.min(area.width);
        win.height = win.height.min(area.height);
    }
    let fit = 1.0f64
        .min(((win.height.saturating_sub(WINDOW_FRAME.height)) as f64) / vh)
        .min(((win.width.saturating_sub(WINDOW_FRAME.width)) as f64) / vw);
    let scale = ((fit * 100.0).floor() / 100.0).max(0.25);
    ProfileWindow { window: win, scale }
}

pub fn is_reserved_arg(arg: &str) -> bool {
    let lower = arg.trim().to_ascii_lowercase();
    RESERVED_ARG_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

pub fn filter_extra_args(extra_args: &[String]) -> Vec<String> {
    extra_args
        .iter()
        .filter(|a| !a.trim().is_empty() && !is_reserved_arg(a))
        .cloned()
        .collect()
}

pub fn is_web_url(value: &str) -> bool {
    Url::parse(value)
        .map(|u| matches!(u.scheme(), "http" | "https"))
        .unwrap_or(false)
}

pub fn build_ungoogled_launch_args(
    directory: &Path,
    profile_serial: i64,
    fingerprint: &FingerprintConfig,
    window: &WindowSize,
    proxy_port: Option<u16>,
    extension_dirs: &[String],
    extra_args: &[String],
) -> Vec<String> {
    let mut args = vec![
        format!("--user-data-dir={}", directory.display()),
        "--remote-debugging-address=127.0.0.1".to_string(),
        "--remote-debugging-port=0".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-background-mode".to_string(),
        "--hide-crash-restore-bubble".to_string(),
        "--disable-blink-features=AutomationControlled".to_string(),
        "--test-type".to_string(),
        format!(
            "--lang={}",
            fingerprint
                .languages
                .list
                .first()
                .map(String::as_str)
                .unwrap_or("en-US")
        ),
        format!("--window-size={},{}", window.width, window.height),
        RESTORE_SESSION_FLAG.to_string(),
    ];

    #[cfg(target_os = "linux")]
    {
        args.push(format!("--class=facet-profile-{profile_serial}"));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = profile_serial;

    if let Some(port) = proxy_port {
        args.push(format!("--proxy-server=http://127.0.0.1:{port}"));
        args.push("--proxy-bypass-list=<-loopback>".to_string());
    }

    if !extension_dirs.is_empty() {
        args.push(format!("--load-extension={}", extension_dirs.join(",")));
    }

    if fingerprint.noise.canvas.is_enabled() {
        for flag in UNGOOGLED_NOISE_FLAGS {
            args.push((*flag).to_string());
        }
    }

    args.extend(filter_extra_args(extra_args));
    args.push("about:blank".to_string());
    args
}

// ============================================================================
// ProfileFiles
// ============================================================================

pub struct ProfileFiles {
    root: PathBuf,
    pending: PathBuf,
}

impl ProfileFiles {
    pub fn new(root: impl AsRef<Path>) -> AppResult<Self> {
        let mut instance = Self {
            root: PathBuf::new(),
            pending: PathBuf::new(),
        };
        instance.set_root(root)?;
        Ok(instance)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn set_root(&mut self, root: impl AsRef<Path>) -> AppResult<()> {
        let resolved = fs::canonicalize(root.as_ref()).unwrap_or_else(|_| root.as_ref().to_path_buf());
        fs::create_dir_all(&resolved)?;
        Self::assert_directory(&resolved)?;
        let pending = resolved.join(".pending-delete");
        fs::create_dir_all(&pending)?;
        Self::assert_directory(&pending)?;
        self.root = resolved;
        self.pending = pending;
        Ok(())
    }

    fn assert_directory(dir: &Path) -> AppResult<()> {
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(AppError::io(format!(
                "Pasta inválida ou link: {}",
                dir.display()
            )));
        }
        Ok(())
    }

    pub fn directory(&self, id: &str) -> AppResult<PathBuf> {
        if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
            return Err(AppError::io(format!("ID de perfil inválido: {id}")));
        }
        Self::assert_directory(&self.root)?;
        let dir = self.root.join(id);
        if dir.exists() {
            Self::assert_directory(&dir)?;
        }
        Ok(dir)
    }

    pub fn prepare(&self, id: &str) -> AppResult<PathBuf> {
        let dir = self.directory(id)?;
        fs::create_dir_all(&dir)?;
        Self::assert_directory(&dir)?;
        Ok(dir)
    }
}

// ============================================================================
// UngoogledEngine
// ============================================================================

pub struct LaunchEnvironment {
    pub proxy_port: Option<u16>,
    pub extension_dirs: Vec<String>,
    pub fingerprint: FingerprintConfig,
    pub identity_extension_id: Option<String>,
    pub facet_extension: bool,
    pub window: WindowSize,
}

pub struct LaunchedBrowser {
    pub child: tokio::process::Child,
    pub client: Arc<CdpClient>,
    pub port: u16,
    pub endpoint: String,
    pub product: String,
    pub user_agent: String,
    pub executable_path: PathBuf,
}

pub struct OfflineBrowser {
    child: Mutex<Option<tokio::process::Child>>,
    pub client: Arc<CdpClient>,
    directory: PathBuf,
    pid: Option<u32>,
}

impl OfflineBrowser {
    pub async fn close(&self) -> AppResult<()> {
        let _ = self
            .client
            .send("Browser.close", None, None, 2000)
            .await;
        self.client.close();
        if let Some(pid) = self.pid {
            if let Ok(Some(identity)) = inspect_process(pid).await {
                if !wait_for_exit(&identity, &self.directory, 5000)
                    .await
                    .unwrap_or(false)
                {
                    let _ = terminate_owned_process(&identity, &self.directory).await;
                    if !wait_for_exit(&identity, &self.directory, 5000)
                        .await
                        .unwrap_or(false)
                    {
                        return Err(AppError::new(
                            ErrorCode::BrowserStopFailed,
                            "O navegador temporário não encerrou",
                        ));
                    }
                }
            }
        }
        let child_opt = self.child.lock().ok().and_then(|mut guard| guard.take());
        if let Some(mut child) = child_opt {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        assert_directory_idle(&self.directory).await
    }
}

pub struct UngoogledEngine {
    paths: AppPaths,
    updater: Arc<BrowserUpdater>,
    cache: Arc<BrowserCacheRepository>,
    probe_dir: PathBuf,
    logger: Logger,
    probe_lock: AsyncMutex<()>,
}

impl UngoogledEngine {
    pub fn new(
        paths: AppPaths,
        updater: Arc<BrowserUpdater>,
        cache: Arc<BrowserCacheRepository>,
        logger: Logger,
    ) -> Self {
        let probe_dir = paths.temp_dir.join("probe-ungoogled");
        Self {
            paths,
            updater,
            cache,
            probe_dir,
            logger,
            probe_lock: AsyncMutex::new(()),
        }
    }

    pub async fn detect(&self, settings: &AppSettings) -> BrowserInfo {
        let resolved = match self.updater.resolve(settings) {
            Some(r) => r,
            None => match self.updater.ensure_installed(settings).await {
                Ok(r) => r,
                Err(err) => {
                    return BrowserInfo {
                        kind: BrowserKind::Ungoogled,
                        name: BROWSER_NAME_UNGOOGLED.to_string(),
                        available: false,
                        executable_path: None,
                        source: None,
                        product: None,
                        user_agent: None,
                        profiles_dir: self.paths.profiles_dir.to_string_lossy().into_owned(),
                        error: Some(err.message),
                        checking: false,
                        fingerprint_capabilities: None,
                    };
                }
            },
        };

        let _guard = self.probe_lock.lock().await;
        match probe_browser_info(
            &resolved.executable_path,
            resolved.source,
            &self.paths.profiles_dir,
            &self.probe_dir,
            Some(&self.cache),
            &self.logger,
        )
        .await
        {
            Ok(info) => info,
            Err(err) => BrowserInfo {
                kind: BrowserKind::Ungoogled,
                name: BROWSER_NAME_UNGOOGLED.to_string(),
                available: false,
                executable_path: Some(resolved.executable_path.to_string_lossy().into_owned()),
                source: Some(resolved.source),
                product: None,
                user_agent: None,
                profiles_dir: self.paths.profiles_dir.to_string_lossy().into_owned(),
                error: Some(err.message),
                checking: false,
                fingerprint_capabilities: None,
            },
        }
    }

    pub async fn connect_cdp(&self, directory: &Path, timeout_ms: u64) -> AppResult<(Arc<CdpClient>, u16, String, String, String)> {
        let (port, browser_path) =
            wait_for_devtools_port(directory, Duration::from_millis(timeout_ms)).await?;
        let endpoint = format!("ws://127.0.0.1:{port}{browser_path}");
        let client = CdpClient::connect(&endpoint, 3000).await?;
        let version = match client.send("Browser.getVersion", None, None, 5000).await {
            Ok(v) => v,
            Err(err) => {
                client.close();
                return Err(err);
            }
        };
        let product = version
            .get("product")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let user_agent = version
            .get("userAgent")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        Ok((client, port, endpoint, product, user_agent))
    }

    pub async fn launch(
        &self,
        profile: &Profile,
        directory: &Path,
        settings: &AppSettings,
        env: &LaunchEnvironment,
    ) -> AppResult<LaunchedBrowser> {
        let info = self.detect(settings).await;
        let exe_path = info
            .executable_path
            .as_ref()
            .filter(|_| info.available)
            .map(PathBuf::from)
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::BrowserNotFound,
                    info.error
                        .unwrap_or_else(|| "Ungoogled Chromium não encontrado".to_string()),
                )
            })?;

        assert_directory_idle(directory).await?;

        let restrict_udp = env.fingerprint.webrtc.mode
            == crate::models::fingerprint::WebrtcMode::Disabled
            || (env.fingerprint.webrtc.mode == crate::models::fingerprint::WebrtcMode::ProxyOnly
                && env.proxy_port.is_some());

        let pdf_viewer = env.fingerprint.mode != crate::models::fingerprint::FingerprintMode::Emulated
            || env.fingerprint.os != crate::models::common::OsName::Android;

        prepare_preferences(
            directory,
            &env.fingerprint.languages.list,
            &self.logger,
            &PreferenceOptions {
                webrtc_policy: Some(if restrict_udp {
                    WebrtcPolicy::DisableNonProxiedUdp
                } else {
                    WebrtcPolicy::Default
                }),
                block_geolocation: Some(geo_permission(&env.fingerprint) == "denied"),
                identity_extension_id: env.identity_extension_id.clone(),
                facet_extension: env.facet_extension,
                pdf_viewer: Some(pdf_viewer),
            },
        )?;

        clear_native_session(directory)?;
        let _ = fs::remove_file(directory.join("DevToolsActivePort"));

        let args = build_ungoogled_launch_args(
            directory,
            profile.serial,
            &env.fingerprint,
            &env.window,
            env.proxy_port,
            &env.extension_dirs,
            &profile.launch_options.extra_args,
        );

        let mut cmd = tokio::process::Command::new(&exe_path);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(windows)]
        {
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }

        let child = cmd.spawn().map_err(|e| {
            AppError::new(
                ErrorCode::BrowserStartFailed,
                format!("Falha ao iniciar Ungoogled Chromium: {e}"),
            )
        })?;

        let (client, port, endpoint, product, user_agent) =
            self.connect_cdp(directory, 20_000).await?;

        Ok(LaunchedBrowser {
            child,
            client,
            port,
            endpoint,
            product,
            user_agent,
            executable_path: exe_path,
        })
    }

    /// Launches a temporary headless Ungoogled Chromium with `--proxy-server=http://127.0.0.1:9`
    /// so cookies can be inspected offline without leaking network traffic.
    pub async fn open_offline(
        &self,
        directory: &Path,
        settings: &AppSettings,
    ) -> AppResult<OfflineBrowser> {
        let info = self.detect(settings).await;
        let exe_path = info
            .executable_path
            .as_ref()
            .filter(|_| info.available)
            .map(PathBuf::from)
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::BrowserNotFound,
                    info.error
                        .unwrap_or_else(|| "Ungoogled Chromium não encontrado".to_string()),
                )
            })?;

        assert_directory_idle(directory).await?;
        clear_native_session(directory)?;
        let _ = fs::remove_file(directory.join("DevToolsActivePort"));

        let mut cmd = tokio::process::Command::new(&exe_path);
        cmd.args([
            format!("--user-data-dir={}", directory.display()),
            "--remote-debugging-address=127.0.0.1".to_string(),
            "--remote-debugging-port=0".to_string(),
            "--no-first-run".to_string(),
            "--no-default-browser-check".to_string(),
            "--disable-background-mode".to_string(),
            "--hide-crash-restore-bubble".to_string(),
            "--headless=new".to_string(),
            "--proxy-server=http://127.0.0.1:9".to_string(),
            "--proxy-bypass-list=<-loopback>".to_string(),
            RESTORE_SESSION_FLAG.to_string(),
            "about:blank".to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().map_err(|e| {
            AppError::new(
                ErrorCode::BrowserStartFailed,
                format!("Falha ao iniciar Ungoogled Chromium offline: {e}"),
            )
        })?;
        let pid = child.id();

        match self.connect_cdp(directory, 20_000).await {
            Ok((client, _, _, _, _)) => Ok(OfflineBrowser {
                child: Mutex::new(Some(child)),
                client,
                directory: directory.to_path_buf(),
                pid,
            }),
            Err(err) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                Err(err)
            }
        }
    }
}

// ============================================================================
// Page URL tracking via CDP Target.setDiscoverTargets
// ============================================================================

pub struct PageTracker {
    stopped: Arc<AtomicBool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl PageTracker {
    pub async fn start(
        client: Arc<CdpClient>,
        sessions_repo: Arc<SessionRepository>,
        profile_id: String,
        logger: Logger,
    ) -> AppResult<Self> {
        let mut created_rx = client.on("Target.targetCreated");
        let mut changed_rx = client.on("Target.targetInfoChanged");
        let mut destroyed_rx = client.on("Target.targetDestroyed");

        client
            .send(
                "Target.setDiscoverTargets",
                Some(json!({ "discover": true })),
                None,
                5000,
            )
            .await?;

        let mut initial_targets = HashMap::new();
        if let Ok(val) = client
            .send("Target.getTargets", Some(json!({})), None, 5000)
            .await
        {
            if let Some(arr) = val.get("targetInfos").and_then(|v| v.as_array()) {
                for info in arr {
                    if info.get("type").and_then(|v| v.as_str()) == Some("page") {
                        if let (Some(tid), Some(url)) = (
                            info.get("targetId").and_then(|v| v.as_str()),
                            info.get("url").and_then(|v| v.as_str()),
                        ) {
                            initial_targets.insert(tid.to_string(), url.to_string());
                        }
                    }
                }
            }
        }

        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_t = stopped.clone();
        let mut close_rx = client.on_close();

        let handle = tokio::spawn(async move {
            let mut targets = initial_targets;
            let save_now = |targets: &HashMap<String, String>| {
                let urls: Vec<String> = targets
                    .values()
                    .filter(|u| is_web_url(u))
                    .take(100)
                    .cloned()
                    .collect();
                if !urls.is_empty() {
                    if let Err(err) = sessions_repo.save_urls(&profile_id, &urls) {
                        logger.error(format!(
                            "Não foi possível salvar as URLs da sessão {profile_id}: {}",
                            err.message
                        ));
                    }
                }
            };
            save_now(&targets);

            let mut dirty = false;
            loop {
                if stopped_t.load(Ordering::Acquire) {
                    save_now(&targets);
                    break;
                }
                let debounce = tokio::time::sleep(Duration::from_millis(400));
                tokio::pin!(debounce);
                tokio::select! {
                    Some(ev) = created_rx.recv() => {
                        if let Some(info) = ev.params.get("targetInfo") {
                            if info.get("type").and_then(|v| v.as_str()) == Some("page") {
                                if let (Some(tid), Some(url)) = (
                                    info.get("targetId").and_then(|v| v.as_str()),
                                    info.get("url").and_then(|v| v.as_str()),
                                ) {
                                    targets.insert(tid.to_string(), url.to_string());
                                    dirty = true;
                                }
                            }
                        }
                    }
                    Some(ev) = changed_rx.recv() => {
                        if let Some(info) = ev.params.get("targetInfo") {
                            if info.get("type").and_then(|v| v.as_str()) == Some("page") {
                                if let (Some(tid), Some(url)) = (
                                    info.get("targetId").and_then(|v| v.as_str()),
                                    info.get("url").and_then(|v| v.as_str()),
                                ) {
                                    targets.insert(tid.to_string(), url.to_string());
                                    dirty = true;
                                }
                            }
                        }
                    }
                    Some(ev) = destroyed_rx.recv() => {
                        if let Some(tid) = ev.params.get("targetId").and_then(|v| v.as_str()) {
                            if targets.remove(tid).is_some() {
                                dirty = true;
                            }
                        }
                    }
                    _ = close_rx.changed() => {
                        if *close_rx.borrow() {
                            break;
                        }
                    }
                    _ = &mut debounce, if dirty => {
                        dirty = false;
                        save_now(&targets);
                    }
                }
            }
        });

        Ok(Self {
            stopped,
            task: Mutex::new(Some(handle)),
        })
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Ok(mut guard) = self.task.lock() {
            if let Some(h) = guard.take() {
                h.abort();
            }
        }
    }
}

// ============================================================================
// Network proxy hook trait (decoupled from Wave 2A proxy module)
// ============================================================================

pub trait RuntimeNetwork: Send + Sync {
    fn open_proxy(
        &self,
        profile_id: &str,
        proxy_id: &str,
        fixed_port: Option<u16>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<(u16, ProxyGeo)>> + Send + '_>>;

    fn close_proxy(
        &self,
        profile_id: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
}

pub struct NoopNetwork;

impl RuntimeNetwork for NoopNetwork {
    fn open_proxy(
        &self,
        _profile_id: &str,
        _proxy_id: &str,
        _fixed_port: Option<u16>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<(u16, ProxyGeo)>> + Send + '_>> {
        Box::pin(async {
            Err(AppError::new(
                ErrorCode::ProxyUnavailable,
                "Gerenciador de proxy não configurado",
            ))
        })
    }

    fn close_proxy(
        &self,
        _profile_id: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
}

// ============================================================================
// BrowserRuntime (concurrent queue up to 16 launches, recovery, stop_all)
// ============================================================================

struct SessionBadge {
    label: String,
    in_browser: bool,
    taskbar: Option<(String, String)>, // (app_id, icon_path)
}

struct RuntimeEntry {
    session: ProfileSession,
    identity: Option<ProcessIdentity>,
    client: Option<Arc<CdpClient>>,
    fingerprint: Option<Arc<FingerprintController>>,
    page_tracker: Option<PageTracker>,
    startup_guard: Option<Arc<StartupTabGuard>>,
    ext_abort_tx: watch::Sender<bool>,
    badge: Option<SessionBadge>,
    view_scale: Option<f64>,
    closing: bool,
}

pub struct BrowserRuntimeDeps {
    pub engine: Arc<UngoogledEngine>,
    pub profiles: Arc<ProfileRepository>,
    pub sessions: Arc<SessionRepository>,
    pub extensions: Arc<ExtensionRuntime>,
    pub cookies: Arc<PendingCookieApplier>,
    pub identity_store: Arc<ProfileIdentityStore>,
    pub windows: Arc<WindowIdentity>,
    pub network: Arc<dyn RuntimeNetwork>,
    pub files: Arc<Mutex<ProfileFiles>>,
    pub logger: Logger,
    pub settings_provider: Arc<dyn Fn() -> AppSettings + Send + Sync>,
    pub host_locale_provider: Arc<dyn Fn() -> HostLocale + Send + Sync>,
    pub work_area_provider: Arc<dyn Fn() -> Option<WindowSize> + Send + Sync>,
    pub relaunch_command: String,
    pub on_status: Arc<dyn Fn(RuntimeStatusEvent) + Send + Sync>,
    pub on_profile_updated: Arc<dyn Fn(ProfileListItem) + Send + Sync>,
    pub on_fingerprint_changed: Arc<dyn Fn(String) + Send + Sync>,
}

pub struct BrowserRuntime {
    deps: BrowserRuntimeDeps,
    entries: Arc<AsyncMutex<HashMap<String, RuntimeEntry>>>,
    statuses: Arc<Mutex<HashMap<String, RuntimeStatusEvent>>>,
    launch_semaphore: Arc<Semaphore>,
    shutting_down: AtomicBool,
    blocked_reason: Mutex<Option<String>>,
}

impl BrowserRuntime {
    pub fn new(deps: BrowserRuntimeDeps) -> Self {
        Self {
            deps,
            entries: Arc::new(AsyncMutex::new(HashMap::new())),
            statuses: Arc::new(Mutex::new(HashMap::new())),
            launch_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_LAUNCHES)),
            shutting_down: AtomicBool::new(false),
            blocked_reason: Mutex::new(None),
        }
    }

    pub fn status(&self, id: &str) -> RuntimeStatus {
        self.statuses
            .lock()
            .ok()
            .and_then(|m| m.get(id).map(|e| e.status))
            .unwrap_or(RuntimeStatus::Stopped)
    }

    pub fn snapshot(&self) -> Vec<RuntimeStatusEvent> {
        self.statuses
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn has_active(&self) -> bool {
        self.statuses
            .lock()
            .map(|m| m.values().any(|s| s.status.is_active()))
            .unwrap_or(false)
    }

    fn set_status(
        &self,
        id: &str,
        status: RuntimeStatus,
        error: Option<AppErrorPayload>,
        recovered: Option<bool>,
    ) {
        let ev = RuntimeStatusEvent {
            profile_id: id.to_string(),
            status,
            error,
            at: Utc::now().timestamp_millis(),
            recovered,
        };
        if let Ok(mut map) = self.statuses.lock() {
            if status == RuntimeStatus::Stopped {
                map.remove(id);
            } else {
                map.insert(id.to_string(), ev.clone());
            }
        }
        (self.deps.on_status)(ev);
    }

    pub async fn client(&self, id: &str) -> Option<Arc<CdpClient>> {
        if self.status(id) != RuntimeStatus::Running {
            return None;
        }
        let guard = self.entries.lock().await;
        guard.get(id).and_then(|e| e.client.clone())
    }

    pub async fn fingerprint_state(&self, id: &str) -> AppResult<FingerprintSessionState> {
        let profile = self
            .deps
            .profiles
            .get(id)?
            .ok_or_else(|| AppError::not_found("Perfil não encontrado"))?;
        let (active, snapshot, fp_ctrl) = {
            let guard = self.entries.lock().await;
            let entry = guard.get(id);
            (
                entry.is_some(),
                entry.and_then(|e| e.session.fingerprint_snapshot.clone()),
                entry.and_then(|e| e.fingerprint.clone()),
            )
        };
        let pending_restart = active
            && snapshot
                .as_ref()
                .map(|s| !same_fingerprint(&s.configured, &profile.fingerprint))
                .unwrap_or(true);
        let observations = if let Some(ctrl) = &fp_ctrl {
            ctrl.observe().await
        } else {
            Vec::new()
        };
        let warnings = fp_ctrl
            .map(|c| c.warnings())
            .unwrap_or_else(|| if active { vec!["legacySession".to_string()] } else { Vec::new() });

        Ok(FingerprintSessionState {
            snapshot,
            active,
            pending_restart,
            observations,
            warnings,
        })
    }

    pub fn block_starts(&self, reason: &str) -> AppResult<()> {
        if self.has_active() {
            return Err(AppError::new(
                ErrorCode::ProfileRunning,
                "Feche todos os perfis antes de continuar",
            ));
        }
        let mut guard = self
            .blocked_reason
            .lock()
            .map_err(|_| AppError::internal("blocked_reason mutex poisoned"))?;
        if let Some(existing) = guard.as_ref() {
            return Err(AppError::new(ErrorCode::JobBusy, existing.clone()));
        }
        *guard = Some(reason.to_string());
        Ok(())
    }

    pub fn unblock_starts(&self) {
        if let Ok(mut guard) = self.blocked_reason.lock() {
            *guard = None;
        }
    }

    pub async fn start(self: &Arc<Self>, id: &str) -> AppResult<()> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(AppError::new(
                ErrorCode::Cancelled,
                "O aplicativo está encerrando",
            ));
        }
        if let Ok(guard) = self.blocked_reason.lock() {
            if let Some(ref reason) = *guard {
                return Err(AppError::new(ErrorCode::JobBusy, reason.clone()));
            }
        }
        {
            let guard = self.entries.lock().await;
            if guard.contains_key(id) {
                if self.status(id) == RuntimeStatus::Running {
                    return Ok(());
                }
                return Err(AppError::new(
                    ErrorCode::ProfileInUse,
                    "O processo ainda está ativo; pare o perfil antes de abrir novamente",
                ));
            }
        }

        self.set_status(id, RuntimeStatus::Starting, None, None);
        let _permit = self.launch_semaphore.acquire().await.map_err(|_| {
            AppError::new(ErrorCode::Cancelled, "Fila de abertura encerrada")
        })?;

        if let Err(err) = self.launch_inner(id).await {
            let has_entry = { self.entries.lock().await.contains_key(id) };
            if !has_entry {
                self.set_status(id, RuntimeStatus::Error, Some(err.to_payload()), None);
            }
            return Err(err);
        }
        Ok(())
    }

    async fn launch_inner(self: &Arc<Self>, id: &str) -> AppResult<()> {
        let mut profile = self
            .deps
            .profiles
            .get(id)?
            .filter(|p| p.deleted_at.is_none())
            .ok_or_else(|| AppError::not_found("Perfil inexistente ou na lixeira"))?;

        let settings = (self.deps.settings_provider)();
        if settings.profile_identity.taskbar {
            self.deps.windows.warm();
        }

        let info = self.deps.engine.detect(&settings).await;
        let exe_path = info
            .executable_path
            .as_ref()
            .filter(|_| info.available)
            .cloned()
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::BrowserNotFound,
                    info.error
                        .clone()
                        .unwrap_or_else(|| "Ungoogled Chromium não encontrado".to_string()),
                )
            })?;

        let ext_launch = self.deps.extensions.prepare(&profile)?;
        let caps = match info.fingerprint_capabilities.clone() {
            Some(c) => c,
            None => capabilities_for(
                info.product.as_deref().unwrap_or(""),
                info.user_agent.as_deref().unwrap_or(""),
            )?,
        };

        let mut proxy_port: Option<u16> = None;
        let mut proxy_geo: Option<ProxyGeo> = None;
        if let Some(ref proxy_id) = profile.proxy_id {
            match self.deps.network.open_proxy(id, proxy_id, None).await {
                Ok((port, geo)) => {
                    proxy_port = Some(port);
                    proxy_geo = Some(geo);
                }
                Err(err) => {
                    self.deps.extensions.released(id);
                    return Err(err);
                }
            }
        }

        let host_locale = (self.deps.host_locale_provider)();
        let now = Utc::now().timestamp_millis();
        let snapshot = match resolve_fingerprint(
            &profile.fingerprint,
            &caps,
            proxy_geo.as_ref(),
            &host_locale,
            now,
        ) {
            Ok(mut s) => {
                s.configured = s.effective.clone();
                s
            }
            Err(err) => {
                self.deps.network.close_proxy(id).await;
                self.deps.extensions.released(id);
                return Err(err);
            }
        };

        let fp = snapshot.configured.clone();
        if !same_fingerprint(&profile.fingerprint, &fp)
            || profile.os != fp.os
            || profile.user_agent != fp.user_agent
        {
            let patch = ProfileDbPatch {
                os: Some(fp.os),
                user_agent: Some(fp.user_agent.clone()),
                fingerprint: Some(fp.clone()),
                updated_at: Some(now),
                ..Default::default()
            };
            if let Ok(saved) = self.deps.profiles.update(id, &patch) {
                (self.deps.on_profile_updated)(saved.to_list_item());
                profile = saved;
            }
        }

        let directory = {
            let files = self
                .deps
                .files
                .lock()
                .map_err(|_| AppError::internal("ProfileFiles mutex poisoned"))?;
            files.prepare(id)?
        };
        if let Err(err) = assert_directory_idle(&directory).await {
            self.deps.network.close_proxy(id).await;
            self.deps.extensions.released(id);
            return Err(err);
        }

        let (badge, identity_dir) = self.prepare_badge(&profile, &settings);
        let view = profile_window(
            &snapshot.effective,
            profile.launch_options.window.as_ref(),
            (self.deps.work_area_provider)().as_ref(),
        );

        let session = ProfileSession {
            profile_id: id.to_string(),
            phase: SessionPhase::Starting,
            pid: None,
            process_started_at: None,
            executable_path: exe_path,
            user_data_dir: directory.to_string_lossy().into_owned(),
            cdp_port: None,
            ws_endpoint: None,
            engine_version: None,
            proxy_id: profile.proxy_id.clone(),
            local_proxy_port: proxy_port.map(i64::from),
            extension_dirs: Some(ext_launch.dir_keys.clone()),
            fingerprint_snapshot: Some(snapshot.clone()),
            started_at: now,
        };
        self.deps.sessions.save(&session)?;

        let (ext_abort_tx, ext_abort_rx) = watch::channel(false);
        {
            let mut entries = self.entries.lock().await;
            entries.insert(
                id.to_string(),
                RuntimeEntry {
                    session: session.clone(),
                    identity: None,
                    client: None,
                    fingerprint: None,
                    page_tracker: None,
                    startup_guard: None,
                    ext_abort_tx,
                    badge,
                    view_scale: Some(view.scale),
                    closing: false,
                },
            );
        }

        let mut all_ext_dirs = ext_launch.directories.clone();
        if let Some(ref id_dir) = identity_dir {
            all_ext_dirs.push(id_dir.to_string_lossy().into_owned());
        }

        let env = LaunchEnvironment {
            proxy_port,
            extension_dirs: all_ext_dirs,
            fingerprint: snapshot.effective.clone(),
            identity_extension_id: identity_dir.map(|_| IDENTITY_EXTENSION_ID.to_string()),
            facet_extension: ext_launch
                .items
                .iter()
                .any(|i| i.id == FACET_EXTENSION_ID),
            window: view.window,
        };

        let launched = match self.deps.engine.launch(&profile, &directory, &settings, &env).await {
            Ok(l) => l,
            Err(err) => {
                let _ = self.stop_entry(id).await;
                return Err(err);
            }
        };

        let pid = launched.child.id();
        let mut proc_identity = None;
        if let Some(p) = pid {
            for _ in 0..5 {
                if let Ok(Some(ident)) = inspect_process(p).await {
                    proc_identity = Some(ident);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }

        {
            let mut entries = self.entries.lock().await;
            if let Some(entry) = entries.get_mut(id) {
                entry.session.pid = pid.map(i64::from);
                entry.session.process_started_at =
                    proc_identity.as_ref().map(|i| i.started_at.clone());
                entry.session.phase = SessionPhase::Running;
                entry.session.cdp_port = Some(i64::from(launched.port));
                entry.session.ws_endpoint = Some(launched.endpoint.clone());
                entry.session.engine_version = Some(launched.product.clone());
                entry.identity = proc_identity;
                entry.client = Some(launched.client.clone());
                self.track_windows_for_entry(entry);
                let _ = self.deps.sessions.save(&entry.session);
            }
        }

        if let Err(err) = self.attach_session(id, &launched.client).await {
            let _ = self.stop_entry(id).await;
            return Err(err);
        }

        let startup_guard = match self
            .deps
            .extensions
            .after_connect(&launched.client, &ext_launch, &settings)
            .await
        {
            Ok(g) => g,
            Err(err) => {
                let _ = self.stop_entry(id).await;
                return Err(err);
            }
        };

        self.deps
            .cookies
            .apply_pending(id, &launched.client, Utc::now().timestamp_millis())
            .await;

        let fp_ctrl = {
            let mut entries = self.entries.lock().await;
            let ctrl = entries.get(id).and_then(|e| e.fingerprint.clone());
            if let Some(entry) = entries.get_mut(id) {
                entry.startup_guard = startup_guard.clone();
            }
            ctrl
        };

        let blank_pages = self.initial_blank_pages(&launched.client).await;
        if let Some(ref ctrl) = fp_ctrl {
            for target_id in &blank_pages {
                if let Err(err) = ctrl.ready(target_id).await {
                    let _ = self.stop_entry(id).await;
                    return Err(err);
                }
            }
        }

        let restore_urls: Vec<String> = if profile.launch_options.restore_tabs {
            self.deps
                .sessions
                .get_urls(id)
                .unwrap_or_default()
                .into_iter()
                .filter(|u| is_web_url(u))
                .collect()
        } else {
            Vec::new()
        };

        let urls: Vec<String> = if !restore_urls.is_empty() {
            restore_urls
        } else if !profile.launch_options.startup_urls.is_empty() {
            profile.launch_options.startup_urls.clone()
        } else if is_web_url(&settings.start_page) {
            vec![settings.start_page.clone()]
        } else {
            Vec::new()
        };

        if let Some(ref guard) = startup_guard {
            for tid in &blank_pages {
                guard.keep(tid);
            }
        }

        if let Some(ref ctrl) = fp_ctrl {
            if !urls.is_empty() {
                let mut iter = urls.into_iter();
                if let Some(first_blank) = blank_pages.first() {
                    if let Some(first_url) = iter.next() {
                        let _ = ctrl.navigate(first_blank, &first_url).await;
                    }
                }
                for url in iter {
                    if let Ok(tid) = ctrl.create_page().await {
                        if let Some(ref guard) = startup_guard {
                            guard.keep(&tid);
                        }
                        let _ = ctrl.navigate(&tid, &url).await;
                    }
                }
                for extra_blank in blank_pages.iter().skip(1) {
                    let _ = launched
                        .client
                        .send(
                            "Target.closeTarget",
                            Some(json!({ "targetId": extra_blank })),
                            None,
                            3000,
                        )
                        .await;
                }
            } else if blank_pages.is_empty() {
                if let Ok(tid) = ctrl.create_page().await {
                    if let Some(ref guard) = startup_guard {
                        guard.keep(&tid);
                    }
                }
            }
        }

        self.set_status(id, RuntimeStatus::Running, None, None);
        self.deps
            .logger
            .info(format!("Perfil {} aberto com Ungoogled Chromium", profile.serial));
        (self.deps.on_fingerprint_changed)(id.to_string());

        if let Some(ref guard) = startup_guard {
            guard.arm();
        }
        self.deps
            .extensions
            .after_start(id, launched.client, &ext_launch, ext_abort_rx);

        Ok(())
    }

    async fn initial_blank_pages(&self, client: &CdpClient) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(val) = client
                .send("Target.getTargets", Some(json!({})), None, 3000)
                .await
            {
                let pages: Vec<&serde_json::Value> = val
                    .get("targetInfos")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
                            .collect()
                    })
                    .unwrap_or_default();
                if !pages.is_empty() || Instant::now() >= deadline {
                    return pages
                        .into_iter()
                        .filter(|t| t.get("url").and_then(|v| v.as_str()) == Some("about:blank"))
                        .filter_map(|t| {
                            t.get("targetId")
                                .and_then(|v| v.as_str())
                                .map(str::to_string)
                        })
                        .collect();
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn prepare_badge(
        &self,
        profile: &Profile,
        settings: &AppSettings,
    ) -> (Option<SessionBadge>, Option<PathBuf>) {
        let in_browser = settings.profile_identity.in_browser;
        let taskbar = settings.profile_identity.taskbar && self.deps.windows.enabled();
        if !in_browser && !taskbar {
            return (None, None);
        }
        match self.deps.identity_store.prepare(profile, in_browser) {
            Ok(files) => {
                let badge = SessionBadge {
                    label: files.label,
                    in_browser: files.extension_dir.is_some(),
                    taskbar: taskbar.then(|| {
                        (
                            files.app_id,
                            files.icon_path.to_string_lossy().into_owned(),
                        )
                    }),
                };
                (Some(badge), files.extension_dir)
            }
            Err(err) => {
                self.deps.logger.warn(format!(
                    "Não foi possível preparar a identificação do perfil: {}",
                    err.message
                ));
                (None, None)
            }
        }
    }

    fn track_windows_for_entry(&self, entry: &RuntimeEntry) {
        let Some(pid) = entry.session.pid.and_then(|p| u32::try_from(p).ok()) else {
            return;
        };
        let Some(ref badge) = entry.badge else {
            return;
        };
        let Some((ref app_id, ref icon)) = badge.taskbar else {
            return;
        };
        self.deps.windows.track(WindowIdentityTarget {
            pid,
            app_id: app_id.clone(),
            icon: icon.clone(),
            name: badge.label.clone(),
            command: self.deps.relaunch_command.clone(),
        });
    }

    async fn attach_session(self: &Arc<Self>, id: &str, client: &Arc<CdpClient>) -> AppResult<()> {
        let (fp_snap, view_scale) = {
            let mut entries = self.entries.lock().await;
            let Some(entry) = entries.get_mut(id) else {
                return Err(AppError::not_found("Sessão não encontrada"));
            };
            if let Some(ref tracker) = entry.page_tracker {
                tracker.stop();
            }
            if let Some(ref fp) = entry.fingerprint {
                fp.stop();
            }
            entry.client = Some(client.clone());
            (entry.session.fingerprint_snapshot.clone(), entry.view_scale)
        };

        if let Some(snap) = fp_snap {
            let ctrl = Arc::new(FingerprintController::new(
                client.clone(),
                snap.effective,
                self.deps.logger.clone(),
                view_scale,
            ));
            let runtime_weak = Arc::downgrade(self);
            let id_owned = id.to_string();
            ctrl.start(move |err| {
                if let Some(rt) = runtime_weak.upgrade() {
                    let id_err = id_owned.clone();
                    tokio::spawn(async move {
                        let _ = rt.stop(&id_err).await;
                        rt.set_status(&id_err, RuntimeStatus::Error, Some(err.to_payload()), None);
                    });
                }
            })
            .await?;

            let mut entries = self.entries.lock().await;
            if let Some(entry) = entries.get_mut(id) {
                entry.fingerprint = Some(ctrl);
            }
        }

        let tracker = PageTracker::start(
            client.clone(),
            self.deps.sessions.clone(),
            id.to_string(),
            self.deps.logger.clone(),
        )
        .await?;

        {
            let mut entries = self.entries.lock().await;
            if let Some(entry) = entries.get_mut(id) {
                entry.page_tracker = Some(tracker);
            }
        }

        let runtime_weak = Arc::downgrade(self);
        let id_close = id.to_string();
        client.on_close_callback(move || {
            if let Some(rt) = runtime_weak.upgrade() {
                tokio::spawn(async move {
                    rt.handle_disconnect(&id_close).await;
                });
            }
        });

        Ok(())
    }

    async fn handle_disconnect(self: &Arc<Self>, id: &str) {
        let should_reconnect = {
            let mut entries = self.entries.lock().await;
            let Some(entry) = entries.get_mut(id) else {
                return;
            };
            let _ = entry.ext_abort_tx.send(true);
            if let Some(ref g) = entry.startup_guard {
                g.stop();
            }
            if let Some(ref fp) = entry.fingerprint {
                fp.stop();
            }
            !entry.closing
        };
        if !should_reconnect {
            return;
        }
        self.set_status(
            id,
            RuntimeStatus::Disconnected,
            Some(AppErrorPayload {
                code: ErrorCode::BrowserDisconnected,
                message: "Verificando processo e tentando reconectar".to_string(),
                details: None,
            }),
            None,
        );
        self.schedule_reconnect(id);
    }

    fn schedule_reconnect(self: &Arc<Self>, id: &str) {
        let rt = self.clone();
        let pid_str = id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let _ = rt.reconnect_inner(&pid_str).await;
        });
    }

    fn reconnect_inner<'a>(
        self: &'a Arc<Self>,
        id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<()>> + Send + 'a>> {
        Box::pin(async move {
        let (closing, identity, user_data_dir) = {
            let entries = self.entries.lock().await;
            let Some(entry) = entries.get(id) else {
                return Ok(());
            };
            (
                entry.closing,
                entry.identity.clone(),
                PathBuf::from(&entry.session.user_data_dir),
            )
        };
        if closing {
            return Ok(());
        }
        let still_alive = match identity {
            Some(ref ident) => identity_still_matches(ident, &user_data_dir)
                .await
                .unwrap_or(false),
            None => false,
        };
        if !still_alive {
            self.forget(id).await;
            return Ok(());
        }

        match self.deps.engine.connect_cdp(&user_data_dir, 10_000).await {
            Ok((client, port, endpoint, product, _)) => {
                if self.attach_session(id, &client).await.is_ok() {
                    let mut entries = self.entries.lock().await;
                    if let Some(entry) = entries.get_mut(id) {
                        entry.session.phase = SessionPhase::Running;
                        entry.session.cdp_port = Some(i64::from(port));
                        entry.session.ws_endpoint = Some(endpoint);
                        entry.session.engine_version = Some(product);
                        let _ = self.deps.sessions.save(&entry.session);
                    }
                    drop(entries);
                    self.set_status(id, RuntimeStatus::Running, None, Some(true));
                    (self.deps.on_fingerprint_changed)(id.to_string());
                }
            }
            Err(err) => {
                let mut entries = self.entries.lock().await;
                if let Some(entry) = entries.get_mut(id) {
                    if !entry.closing {
                        entry.session.phase = SessionPhase::Disconnected;
                        let _ = self.deps.sessions.save(&entry.session);
                        drop(entries);
                        self.set_status(
                            id,
                            RuntimeStatus::Disconnected,
                            Some(err.to_payload()),
                            None,
                        );
                        self.schedule_reconnect(id);
                    }
                }
            }
        }
        Ok(())
        })
    }

    pub async fn stop(&self, id: &str) -> AppResult<()> {
        {
            let mut entries = self.entries.lock().await;
            if let Some(entry) = entries.get_mut(id) {
                entry.closing = true;
                let _ = entry.ext_abort_tx.send(true);
                if let Some(ref g) = entry.startup_guard {
                    g.stop();
                }
            }
        }
        self.stop_entry(id).await
    }

    async fn stop_entry(&self, id: &str) -> AppResult<()> {
        let (user_data_dir, mut identity, client, has_in_browser_badge) = {
            let mut entries = self.entries.lock().await;
            let Some(entry) = entries.get_mut(id) else {
                drop(entries);
                self.set_status(id, RuntimeStatus::Stopped, None, None);
                return Ok(());
            };
            entry.closing = true;
            let _ = entry.ext_abort_tx.send(true);
            if let Some(ref g) = entry.startup_guard {
                g.stop();
            }
            if let Some(ref t) = entry.page_tracker {
                t.stop();
            }
            (
                PathBuf::from(&entry.session.user_data_dir),
                entry.identity.clone(),
                entry.client.clone(),
                entry.badge.as_ref().map(|b| b.in_browser).unwrap_or(false),
            )
        };

        self.set_status(id, RuntimeStatus::Stopping, None, None);

        if identity.is_none() {
            if let Ok(Some(sess)) = self.deps.sessions.get(id) {
                identity = recover_identity(&sess).await.ok().flatten();
            }
        }

        if let Some(ref ident) = identity {
            if identity_still_matches(ident, &user_data_dir)
                .await
                .unwrap_or(false)
            {
                if has_in_browser_badge {
                    if let Some(ref c) = client {
                        let _ = tokio::time::timeout(Duration::from_secs(3), async {
                            if let Ok(ext_val) =
                                c.send("Extensions.getExtensions", None, None, 1500).await
                            {
                                let loaded = ext_val
                                    .get("extensions")
                                    .and_then(|v| v.as_array())
                                    .map(|arr| {
                                        arr.iter().any(|e| {
                                            e.get("id").and_then(|v| v.as_str())
                                                == Some(IDENTITY_EXTENSION_ID)
                                        })
                                    })
                                    .unwrap_or(false);
                                if loaded {
                                    let _ = ungroup_identity_tabs(c).await;
                                }
                            }
                        })
                        .await;
                    }
                }

                if let Some(ref c) = client {
                    let _ = c.send("Browser.close", None, None, 2000).await;
                }
                let grace_ms = if client.is_some() { 10_000 } else { 1500 };
                if !wait_for_exit(ident, &user_data_dir, grace_ms)
                    .await
                    .unwrap_or(false)
                {
                    let _ = terminate_owned_process(ident, &user_data_dir).await;
                    if !wait_for_exit(ident, &user_data_dir, 5000)
                        .await
                        .unwrap_or(false)
                    {
                        return Err(AppError::new(
                            ErrorCode::BrowserStopFailed,
                            "O processo não encerrou",
                        ));
                    }
                }
            }
        }

        assert_directory_idle(&user_data_dir).await?;
        self.forget(id).await;
        Ok(())
    }

    async fn forget(&self, id: &str) {
        let removed = {
            let mut entries = self.entries.lock().await;
            entries.remove(id)
        };
        if let Some(mut entry) = removed {
            entry.closing = true;
            let _ = entry.ext_abort_tx.send(true);
            if let Some(ref g) = entry.startup_guard {
                g.stop();
            }
            if let Some(ref t) = entry.page_tracker {
                t.stop();
            }
            if let Some(ref fp) = entry.fingerprint {
                fp.stop();
            }
            if let Some(ref c) = entry.client {
                c.close();
            }
            if let Some(pid) = entry.session.pid.and_then(|p| u32::try_from(p).ok()) {
                self.deps.windows.untrack(pid);
            }
        }
        let _ = self.deps.sessions.delete(id);
        self.deps.network.close_proxy(id).await;
        self.deps.extensions.released(id);
        self.set_status(id, RuntimeStatus::Stopped, None, None);
    }

    pub async fn refresh_identity(&self, id: &str) {
        let Ok(Some(profile)) = self.deps.profiles.get(id) else {
            return;
        };
        let label = identity_label(profile.serial, &profile.name);
        let (pid_opt, has_taskbar, client_opt, in_browser) = {
            let mut entries = self.entries.lock().await;
            let Some(entry) = entries.get_mut(id) else {
                return;
            };
            let Some(ref mut badge) = entry.badge else {
                return;
            };
            if badge.label == label {
                return;
            }
            badge.label = label.clone();
            (
                entry.session.pid.and_then(|p| u32::try_from(p).ok()),
                badge.taskbar.is_some(),
                entry.client.clone(),
                badge.in_browser,
            )
        };

        if has_taskbar {
            if let Some(pid) = pid_opt {
                self.deps.windows.rename(pid, label.clone());
            }
        }
        if in_browser {
            if let Some(client) = client_opt {
                if let Err(err) = rename_identity(&client, &label).await {
                    self.deps.logger.warn(format!(
                        "Não foi possível renomear o grupo de abas do perfil: {}",
                        err.message
                    ));
                }
            }
        }
    }

    pub async fn stop_all(&self) -> AppResult<()> {
        self.shutting_down.store(true, Ordering::Release);
        let ids: Vec<String> = {
            let entries = self.entries.lock().await;
            let mut set: HashSet<String> = entries.keys().cloned().collect();
            if let Ok(st) = self.statuses.lock() {
                set.extend(st.keys().cloned());
            }
            set.into_iter().collect()
        };
        let mut first_err: Option<AppError> = None;
        for id in ids {
            if let Err(err) = self.stop(&id).await {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        self.shutting_down.store(false, Ordering::Release);
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Recovers orphaned Ungoogled Chromium sessions surviving a previous Facet crash.
    pub async fn recover(self: &Arc<Self>) -> AppResult<()> {
        let sessions = self.deps.sessions.list()?;
        let settings = (self.deps.settings_provider)();
        for session in sessions {
            let expected_dir = {
                let files = self
                    .deps
                    .files
                    .lock()
                    .map_err(|_| AppError::internal("ProfileFiles mutex poisoned"))?;
                files.directory(&session.profile_id)?
            };
            if !same_path(&expected_dir, Path::new(&session.user_data_dir)) {
                return Err(AppError::io(
                    "Sessão aponta para uma pasta diferente do perfil",
                ));
            }

            let Some(identity) = recover_identity(&session).await? else {
                let _ = self.deps.sessions.delete(&session.profile_id);
                continue;
            };

            let recovered_profile = self.deps.profiles.get(&session.profile_id)?;
            let badge = recovered_profile
                .as_ref()
                .and_then(|p| self.prepare_badge(p, &settings).0);
            let view_scale = session.fingerprint_snapshot.as_ref().map(|snap| {
                profile_window(
                    &snap.effective,
                    recovered_profile
                        .as_ref()
                        .and_then(|p| p.launch_options.window.as_ref()),
                    (self.deps.work_area_provider)().as_ref(),
                )
                .scale
            });

            let (ext_abort_tx, _) = watch::channel(false);
            let mut updated_session = session.clone();
            updated_session.pid = Some(i64::from(identity.pid));
            updated_session.process_started_at = Some(identity.started_at.clone());

            let entry = RuntimeEntry {
                session: updated_session,
                identity: Some(identity),
                client: None,
                fingerprint: None,
                page_tracker: None,
                startup_guard: None,
                ext_abort_tx,
                badge,
                view_scale,
                closing: false,
            };

            {
                let mut entries = self.entries.lock().await;
                self.track_windows_for_entry(&entry);
                entries.insert(session.profile_id.clone(), entry);
            }
            self.set_status(
                &session.profile_id,
                RuntimeStatus::Disconnected,
                None,
                Some(true),
            );

            if let (Some(proxy_id), Some(local_port)) = (
                session.proxy_id.as_ref(),
                session
                    .local_proxy_port
                    .and_then(|p| u16::try_from(p).ok()),
            ) {
                if let Err(err) = self
                    .deps
                    .network
                    .open_proxy(&session.profile_id, proxy_id, Some(local_port))
                    .await
                {
                    self.deps.logger.error(format!(
                        "Não foi possível recriar o proxy local após queda; fechando perfil {}: {}",
                        session.profile_id, err.message
                    ));
                    let _ = self.reconnect_inner(&session.profile_id).await;
                    let _ = self.stop_entry(&session.profile_id).await;
                    self.set_status(
                        &session.profile_id,
                        RuntimeStatus::Error,
                        Some(err.to_payload()),
                        Some(true),
                    );
                    continue;
                }
            }

            let _ = self.reconnect_inner(&session.profile_id).await;
        }
        Ok(())
    }
}

pub async fn recover_identity(session: &ProfileSession) -> AppResult<Option<ProcessIdentity>> {
    let dir = Path::new(&session.user_data_dir);
    let owners = find_processes(dir).await?;
    let expected_exe = Path::new(&session.executable_path);
    Ok(owners.into_iter().find(|owner| {
        same_path(Path::new(&owner.executable_path), expected_exe)
            && process_uses_directory(owner, dir)
            && session
                .pid
                .map(|p| i64::from(owner.pid) == p)
                .unwrap_or(true)
            && session
                .process_started_at
                .as_deref()
                .map(|s| s == owner.started_at)
                .unwrap_or(true)
    }))
}
