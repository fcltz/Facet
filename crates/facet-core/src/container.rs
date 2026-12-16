use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use chrono::Utc;
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

use crate::archive::{
    resume_relocation, BackupDeps, BackupRuntimeHook, BackupScheduler, BackupService, JobRunner,
    ProfilesRootService, TransferDeps, TransferExtensionHook, TransferRuntimeHook,
    TransferService,
};
use crate::browser::cookies::read_cookies_cdp;
use crate::browser::extensions::{
    ensure_builtin_facet, prod_version_from, ExtensionInstaller, ExtensionRuntime, ExtensionStore,
    InstallRequest, WebStoreClient,
};
use crate::browser::fingerprint::{preview_capabilities, probe_browser_info, HostLocale};
use crate::browser::identity::ProfileIdentityStore;
use crate::browser::launcher::{
    BrowserRuntime, BrowserRuntimeDeps, ProfileFiles, RuntimeNetwork, UngoogledEngine,
};
use crate::browser::process::same_path;
use crate::browser::taskbar::WindowIdentity;
use crate::browser::updater::resolve_executable;
use crate::browser::updater::BrowserUpdater;
use crate::browser::PendingCookieApplier;
use crate::cloud::{CloudSyncDeps, CloudSyncService};
use crate::constants::{APP_VERSION, BROWSER_NAME_UNGOOGLED, PREVIEW_ENGINE_MAJOR};
use crate::db::{
    BrowserCacheRepository, Database, ExtensionRepository, PendingCookieRepository, ProfileDbPatch,
    ProfileRepository, Repositories, SecretSettingKey, SessionRepository,
};
use crate::error::{AppError, AppResult, ErrorCode};
use crate::logger::{Logger, LoggerOptions};
use crate::models::backup::{BackupRunInput, BackupState};
use crate::models::browser::{BrowserInfo, BrowserSource};
use crate::models::common::{BrowserKind, Language};
use crate::models::cookies::BrowserCookie;
use crate::models::events::{
    CatalogChangedEvent, CatalogEntity, ExtensionsChangedEvent, FingerprintChangedEvent,
    ProfilesChangedEvent, ProxiesChangedEvent, RuntimeStatusEvent,
};
use crate::models::extension::ExtensionSource;
use crate::models::fingerprint::FingerprintCapabilities;
use crate::models::jobs::JobKind;
use crate::models::profile::{Profile, RuntimeStatus, WindowSize};
use crate::models::proxy::{ProxyCheckOutcome, ProxyCheckStatus, ProxyGeo};
use crate::models::settings::{AppSettings, SettingsPatch};
use crate::paths::AppPaths;
use crate::proxy::checker::{
    launch_blocker, CancelToken, CheckLimiter, CheckerOptions, ProxyChecker, MAX_PARALLEL_CHECKS,
};
use crate::proxy::forwarder::UpstreamProxy;
use crate::proxy::geoip::{GeoIpClient, GeoIpOptions, GeoProviderId, DEFAULT_TRACE_URL};
use crate::proxy::pool::{ForwarderPool, ForwarderPoolOptions};
use crate::proxy::real_ip::{RealIpOptions, RealIpProbe, DEFAULT_REAL_IP_URLS};
use crate::secrets::{default_secret_box, SecretBox};

pub type EventEmitFn = Arc<dyn Fn(&str, Value) + Send + Sync>;

pub trait DialogProvider: Send + Sync {
    fn pick_open_file(&self, title: &str, extensions: &[&str]) -> Option<PathBuf>;
    fn pick_save_file(
        &self,
        title: &str,
        default_name: &str,
        extensions: &[&str],
    ) -> Option<PathBuf>;
    fn pick_folder(&self, title: &str) -> Option<PathBuf>;
    fn open_in_file_manager(&self, path: &Path) -> AppResult<()>;
    fn request_restart_for_restore(&self);
}

#[derive(Debug, Default)]
pub struct HeadlessDialogProvider {
    override_path: Mutex<Option<PathBuf>>,
    restart_requested: AtomicBool,
}

impl HeadlessDialogProvider {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_path(path: Option<PathBuf>) -> Self {
        Self {
            override_path: Mutex::new(path),
            restart_requested: AtomicBool::new(false),
        }
    }

    pub fn set_path(&self, path: Option<PathBuf>) {
        if let Ok(mut guard) = self.override_path.lock() {
            *guard = path;
        }
    }

    pub fn restart_requested(&self) -> bool {
        self.restart_requested.load(Ordering::SeqCst)
    }

    fn resolve_path(&self) -> Option<PathBuf> {
        if let Ok(guard) = self.override_path.lock() {
            if let Some(ref p) = *guard {
                return Some(p.clone());
            }
        }
        let env_val = std::env::var("FACET_TEST_DIALOG_PATH")
            .ok()
            .or_else(|| std::env::var("FACET_TEST_DIALOG_FILE").ok())?;
        let trimmed = env_val.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("cancel") {
            return None;
        }
        Some(PathBuf::from(trimmed))
    }
}

impl DialogProvider for HeadlessDialogProvider {
    fn pick_open_file(&self, _title: &str, _extensions: &[&str]) -> Option<PathBuf> {
        self.resolve_path()
    }

    fn pick_save_file(
        &self,
        _title: &str,
        default_name: &str,
        _extensions: &[&str],
    ) -> Option<PathBuf> {
        let p = self.resolve_path()?;
        if p.is_dir() {
            Some(p.join(default_name))
        } else {
            Some(p)
        }
    }

    fn pick_folder(&self, _title: &str) -> Option<PathBuf> {
        self.resolve_path()
    }

    fn open_in_file_manager(&self, path: &Path) -> AppResult<()> {
        if !path.exists() {
            return Err(AppError::not_found("Pasta não encontrada"));
        }
        Ok(())
    }

    fn request_restart_for_restore(&self) {
        self.restart_requested.store(true, Ordering::SeqCst);
    }
}

#[derive(Clone)]
pub struct ContainerOptions {
    pub paths: AppPaths,
    pub emit: EventEmitFn,
    pub dialogs: Arc<dyn DialogProvider>,
    pub logger: Option<Logger>,
    pub secrets: Option<Arc<dyn SecretBox>>,
    pub host_timezone: Option<String>,
    pub host_languages: Option<Vec<String>>,
    pub is_packaged: bool,
    pub resource_dirs: Vec<PathBuf>,
    pub builtin_extension_dir: Option<PathBuf>,
    pub relaunch_command: Option<String>,
    pub work_area: Option<Arc<dyn Fn() -> Option<WindowSize> + Send + Sync>>,
}

impl ContainerOptions {
    pub fn headless(paths: AppPaths, emit: EventEmitFn) -> Self {
        Self {
            paths,
            emit,
            dialogs: Arc::new(HeadlessDialogProvider::new()),
            logger: None,
            secrets: None,
            host_timezone: None,
            host_languages: None,
            is_packaged: false,
            resource_dirs: Vec::new(),
            builtin_extension_dir: None,
            relaunch_command: None,
            work_area: None,
        }
    }
}

pub struct ProxyCheckState {
    pub batches: usize,
    pub total: usize,
    pub done: usize,
    pub online: usize,
    pub offline: usize,
}

impl Default for ProxyCheckState {
    fn default() -> Self {
        Self {
            batches: 0,
            total: 0,
            done: 0,
            online: 0,
            offline: 0,
        }
    }
}

pub struct FacetContainer {
    pub paths: AppPaths,
    pub logger: Logger,
    pub db: Arc<Database>,
    pub repos: Arc<Repositories>,
    pub secrets: Arc<dyn SecretBox>,
    pub dialogs: Arc<dyn DialogProvider>,
    pub emit: EventEmitFn,

    pub pool: Arc<ForwarderPool>,
    pub real_ip: RealIpProbe,
    pub geo: Arc<GeoIpClient>,
    pub checker: Arc<ProxyChecker>,
    pub limiter: Arc<CheckLimiter>,

    pub updater: Arc<BrowserUpdater>,
    pub engine: Arc<UngoogledEngine>,
    pub runtime: Arc<BrowserRuntime>,
    pub extension_store: Arc<ExtensionStore>,
    pub extension_installer: Arc<ExtensionInstaller>,
    pub extension_runtime: Arc<ExtensionRuntime>,
    pub identity_store: Arc<ProfileIdentityStore>,
    pub window_identity: Arc<WindowIdentity>,
    pub cookie_applier: Arc<PendingCookieApplier>,

    pub jobs: Arc<JobRunner>,
    pub transfer: Arc<TransferService>,
    pub profiles_root: Arc<ProfilesRootService>,
    pub backup: Arc<BackupService>,
    pub backup_scheduler: Arc<BackupScheduler>,
    pub cloud: Arc<CloudSyncService>,

    pub files: Arc<Mutex<ProfileFiles>>,
    pub current_root: Arc<RwLock<PathBuf>>,
    pub browser_info: Arc<RwLock<BrowserInfo>>,
    pub geo_ip_token_cache: Arc<Mutex<Option<Option<String>>>>,
    pub proxy_check_cancel: Mutex<CancelToken>,
    pub proxy_check_state: Arc<Mutex<ProxyCheckState>>,

    pub host_timezone: String,
    pub host_languages: Vec<String>,
    pub is_packaged: bool,
    pub resource_dirs: Vec<PathBuf>,
    pub builtin_extension_dir: Option<PathBuf>,

    shutdown_tx: watch::Sender<bool>,
    shutting_down: Arc<AtomicBool>,
    auto_update_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl FacetContainer {
    pub fn build(opts: ContainerOptions) -> AppResult<Arc<Self>> {
        opts.paths.ensure_all_dirs()?;
        let logger = match opts.logger {
            Some(l) => l,
            None => Logger::new(LoggerOptions {
                mirror_to_console: !opts.is_packaged,
                ..LoggerOptions::new(&opts.paths.logs_dir)
            })
            .map_err(|e| AppError::io(format!("Falha ao abrir diretório de logs: {e}")))?,
        };

        let (db, broken_refs) = Database::open(&opts.paths.database_file)?;
        if broken_refs > 0 {
            logger.error(format!(
                "Banco com {broken_refs} referências quebradas após as migrations"
            ));
        }

        let host_languages = opts
            .host_languages
            .unwrap_or_else(detect_system_languages);
        let initial_patch = interface_language_for(&host_languages).map(|lang| SettingsPatch {
            language: Some(lang),
            ..Default::default()
        });

        let secrets = opts
            .secrets
            .unwrap_or_else(|| default_secret_box(&opts.paths));

        let repos = Arc::new(Repositories::new(
            db.clone(),
            secrets.clone(),
            Some(&opts.paths.settings_file),
            initial_patch.as_ref(),
        )?);

        // Resume any interrupted profiles-root relocation before building ProfileFiles.
        let journal_file = crate::archive::relocation_journal_file(&opts.paths);
        let repos_reloc = repos.clone();
        let default_profiles_dir = opts.paths.profiles_dir.clone();
        resume_relocation(
            &journal_file,
            |new_root| {
                let stored = if same_path(new_root, &default_profiles_dir) {
                    String::new()
                } else {
                    new_root.to_string_lossy().into_owned()
                };
                repos_reloc
                    .settings
                    .load()
                    .and_then(|mut s| {
                        s.profiles_root = stored;
                        repos_reloc.settings.save(&s)
                    })
            },
            &logger,
        )?;

        let settings = repos.settings.load()?;
        let resolved_root = if settings.profiles_root.trim().is_empty() {
            opts.paths.profiles_dir.clone()
        } else {
            PathBuf::from(settings.profiles_root.trim())
        };
        let files = Arc::new(Mutex::new(ProfileFiles::new(&resolved_root)?));
        let current_root = Arc::new(RwLock::new(
            files.lock().unwrap().root().to_path_buf(),
        ));

        recover_pending_deletions(
            &current_root.read().unwrap(),
            &opts.paths.identity_dir,
            &repos.profiles,
        )?;

        let host_timezone = opts
            .host_timezone
            .unwrap_or_else(detect_system_timezone);

        let mut resource_dirs = opts.resource_dirs.clone();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                resource_dirs.push(dir.to_path_buf());
                resource_dirs.push(dir.join("resources"));
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            resource_dirs.push(cwd.join("resources"));
            resource_dirs.push(cwd);
        }

        let builtin_extension_dir = opts.builtin_extension_dir.or_else(|| {
            if !opts.is_packaged {
                if let Ok(val) = std::env::var("FACET_TEST_BUILTIN_EXTENSION_DIR") {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        return Some(PathBuf::from(trimmed));
                    }
                }
            }
            for dir in &resource_dirs {
                let direct = dir.join("facet-extension");
                if direct.join("manifest.json").is_file() {
                    return Some(direct);
                }
                let nested = dir.join("resources").join("facet-extension");
                if nested.join("manifest.json").is_file() {
                    return Some(nested);
                }
            }
            None
        });

        let emit = opts.emit.clone();

        // Geo-IP token cache
        let geo_ip_token_cache: Arc<Mutex<Option<Option<String>>>> = Arc::new(Mutex::new(None));
        let token_cache_for_geo = geo_ip_token_cache.clone();
        let repos_for_geo_token = repos.clone();
        let logger_for_geo_token = logger.clone();
        let geo_token_fn: Arc<dyn Fn() -> Option<String> + Send + Sync> = Arc::new(move || {
            if let Ok(guard) = token_cache_for_geo.lock() {
                if let Some(ref cached) = *guard {
                    return cached.clone();
                }
            }
            let loaded = match repos_for_geo_token
                .secret_settings
                .get(SecretSettingKey::GeoIpToken)
            {
                Ok(val) => val,
                Err(err) => {
                    logger_for_geo_token.warn(format!(
                        "Token de geo-IP ilegível; consultando sem token: {}",
                        err.message
                    ));
                    None
                }
            };
            if let Ok(mut guard) = token_cache_for_geo.lock() {
                *guard = Some(loaded.clone());
            }
            loaded
        });

        let repos_for_geo_provider = repos.clone();
        let mut geo_url_overrides = HashMap::new();
        if let Ok(geo_url) = std::env::var("FACET_TEST_GEOIP_URL") {
            let trimmed = geo_url.trim();
            if !trimmed.is_empty() {
                for provider in [
                    GeoProviderId::Ipwhois,
                    GeoProviderId::Geojs,
                    GeoProviderId::Ipinfo,
                    GeoProviderId::Ipapi,
                ] {
                    geo_url_overrides.insert(provider, trimmed.to_string());
                }
            }
        }
        let geo = Arc::new(GeoIpClient::new(GeoIpOptions {
            provider: Arc::new(move || {
                repos_for_geo_provider
                    .settings
                    .load()
                    .map(|s| s.geo_ip_provider)
                    .unwrap_or_default()
            }),
            token: geo_token_fn,
            url_overrides: geo_url_overrides,
            ..GeoIpOptions::default()
        }));

        let trace_url = std::env::var("FACET_TEST_TRACE_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let real_ip_url = std::env::var("FACET_TEST_REAL_IP_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let real_ip = if let Some(url) = real_ip_url {
            RealIpProbe::new(RealIpOptions {
                urls: vec![url],
                ttl: Duration::ZERO,
                failure_ttl: Duration::ZERO,
                confirm_after: Duration::ZERO,
                logger: logger.clone(),
                ..RealIpOptions::default()
            })
        } else if trace_url.is_some() {
            RealIpProbe::disabled()
        } else {
            RealIpProbe::new(RealIpOptions {
                urls: DEFAULT_REAL_IP_URLS.iter().map(|s| (*s).to_string()).collect(),
                logger: logger.clone(),
                ..RealIpOptions::default()
            })
        };

        let mut checker_opts = CheckerOptions::new(geo.clone(), logger.clone())
            .with_trace_url(trace_url.unwrap_or_else(|| DEFAULT_TRACE_URL.to_string()))
            .with_real_ip(real_ip.clone());
        if std::env::var("FACET_TEST_ACCEPT_INVALID_CERTS").as_deref() == Ok("1") {
            checker_opts.accept_invalid_certs = true;
        }
        let checker = Arc::new(ProxyChecker::new(checker_opts));
        let limiter = Arc::new(CheckLimiter::new(MAX_PARALLEL_CHECKS));

        let emit_health = emit.clone();
        let emit_traffic = emit.clone();
        let pool = Arc::new(
            ForwarderPool::new(
                ForwarderPoolOptions::new(logger.clone())
                    .with_on_health(Arc::new(move |ev| {
                        if let Ok(val) = serde_json::to_value(&ev) {
                            emit_health("runtime.proxyHealth", val);
                        }
                    }))
                    .with_on_traffic(Arc::new(move |ev| {
                        if let Ok(val) = serde_json::to_value(&ev) {
                            emit_traffic("runtime.traffic", val);
                        }
                    })),
            ),
        );

        let session_repo = Arc::new(SessionRepository::new(db.clone()));
        let browser_cache_repo = Arc::new(BrowserCacheRepository::new(db.clone()));
        let extension_repo = Arc::new(ExtensionRepository::new(db.clone(), secrets.clone()));
        let pending_cookie_repo = Arc::new(PendingCookieRepository::new(db.clone(), secrets.clone()));
        let profile_repo = Arc::new(ProfileRepository::new(db.clone()));

        let updater = match std::env::var("FACET_TEST_GITHUB_API_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            Some(base) => Arc::new(BrowserUpdater::with_api_base(
                opts.paths.clone(),
                session_repo.clone(),
                logger.clone(),
                settings.browser_auto_update,
                resource_dirs.clone(),
                base,
            )),
            None => Arc::new(BrowserUpdater::new(
                opts.paths.clone(),
                session_repo.clone(),
                logger.clone(),
                settings.browser_auto_update,
                resource_dirs.clone(),
            )),
        };

        let engine = Arc::new(UngoogledEngine::new(
            opts.paths.clone(),
            updater.clone(),
            browser_cache_repo,
            logger.clone(),
        ));

        let extension_store = Arc::new(ExtensionStore::new(&opts.paths.extensions_dir, logger.clone())?);
        let webstore_url = std::env::var("FACET_TEST_WEBSTORE_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let extension_installer = Arc::new(ExtensionInstaller::new(
            extension_store.clone(),
            WebStoreClient::new(webstore_url),
        ));
        let emit_ext_cfg = emit.clone();
        let extension_runtime = Arc::new(ExtensionRuntime::new(
            extension_repo,
            session_repo.clone(),
            extension_store.clone(),
            logger.clone(),
            move |payload| {
                let ev = crate::models::events::ExtensionConfigResultEvent {
                    profile_id: payload.profile_id,
                    extension_id: payload.extension_id,
                    ok: payload.ok,
                    error: payload.error,
                    at: payload.at,
                };
                if let Ok(val) = serde_json::to_value(&ev) {
                    emit_ext_cfg("extensions.configResult", val);
                }
            },
        ));

        let identity_store = Arc::new(ProfileIdentityStore::new(&opts.paths.identity_dir, logger.clone()));
        let window_identity = Arc::new(WindowIdentity::new(logger.clone()));

        let emit_cookies = emit.clone();
        let cookie_applier = Arc::new(PendingCookieApplier::new(
            pending_cookie_repo,
            logger.clone(),
            move |ev| {
                if let Ok(val) = serde_json::to_value(&ev) {
                    emit_cookies("cookies.applied", val);
                }
            },
        ));

        let initial_browser_info = BrowserInfo {
            kind: BrowserKind::Ungoogled,
            name: BROWSER_NAME_UNGOOGLED.to_string(),
            available: false,
            executable_path: None,
            source: None,
            product: None,
            user_agent: None,
            profiles_dir: current_root.read().unwrap().to_string_lossy().into_owned(),
            error: None,
            checking: true,
            fingerprint_capabilities: None,
        };
        let browser_info = Arc::new(RwLock::new(initial_browser_info));

        let jobs_emit = emit.clone();
        let jobs = Arc::new(JobRunner::new(Arc::new(move |ev| {
            if let Ok(val) = serde_json::to_value(&ev) {
                jobs_emit("jobs.progress", val);
            }
        })));

        let cloud = Arc::new(CloudSyncService::new(CloudSyncDeps::with_defaults(
            opts.paths.clone(),
            repos.clone(),
            logger.clone(),
        )));

        let shutting_down = Arc::new(AtomicBool::new(false));
        let (shutdown_tx, _) = watch::channel(false);

        let network_bridge = Arc::new(ContainerNetwork {
            repos: repos.clone(),
            pool: pool.clone(),
            checker: checker.clone(),
            limiter: limiter.clone(),
            emit: emit.clone(),
            logger: logger.clone(),
            host_timezone: host_timezone.clone(),
            host_languages: host_languages.clone(),
        });

        let relaunch_command = opts.relaunch_command.unwrap_or_else(|| {
            std::env::current_exe()
                .map(|p| format!("\"{}\"", p.display()))
                .unwrap_or_else(|_| "\"Facet\"".to_string())
        });

        let work_area_provider = opts
            .work_area
            .unwrap_or_else(|| Arc::new(|| None));

        let repos_for_settings = repos.clone();
        let host_tz_for_locale = host_timezone.clone();
        let host_langs_for_locale = host_languages.clone();

        let emit_status = emit.clone();
        let repos_for_status = repos.clone();
        let cloud_for_status = cloud.clone();
        let shutting_down_for_status = shutting_down.clone();
        let logger_for_status = logger.clone();

        let emit_profile_upd = emit.clone();
        let emit_fp_changed = emit.clone();

        let runtime = Arc::new(BrowserRuntime::new(BrowserRuntimeDeps {
            engine: engine.clone(),
            profiles: profile_repo,
            sessions: session_repo,
            extensions: extension_runtime.clone(),
            cookies: cookie_applier.clone(),
            identity_store: identity_store.clone(),
            windows: window_identity.clone(),
            network: network_bridge,
            files: files.clone(),
            logger: logger.clone(),
            settings_provider: Arc::new(move || {
                repos_for_settings.settings.load().unwrap_or_default()
            }),
            host_locale_provider: Arc::new(move || HostLocale {
                timezone: host_tz_for_locale.clone(),
                languages: host_langs_for_locale.clone(),
            }),
            work_area_provider,
            relaunch_command,
            on_status: Arc::new(move |ev: RuntimeStatusEvent| {
                if let Ok(val) = serde_json::to_value(&ev) {
                    emit_status("runtime.statusChanged", val);
                }
                if let Ok(Some(profile)) = repos_for_status.profiles.get(&ev.profile_id) {
                    if ev.status == RuntimeStatus::Running && !ev.recovered.unwrap_or(false) {
                        if let Ok(updated) = repos_for_status.profiles.update(
                            &profile.id,
                            &ProfileDbPatch {
                                last_opened_at: Some(Some(ev.at)),
                                open_count: Some(profile.open_count + 1),
                                ..Default::default()
                            },
                        ) {
                            emit_profiles_upserted(&emit_status, &[updated]);
                        }
                    } else if ev.status == RuntimeStatus::Stopped {
                        if let Some(last_opened) = profile.last_opened_at {
                            if profile.last_closed_at.unwrap_or(0) < last_opened {
                                if let Ok(updated) = repos_for_status.profiles.update(
                                    &profile.id,
                                    &ProfileDbPatch {
                                        last_closed_at: Some(Some(ev.at)),
                                        ..Default::default()
                                    },
                                ) {
                                    emit_profiles_upserted(&emit_status, &[updated]);
                                }
                            }
                        }

                        // Hook autoSync: when a profile stops and cloud auto_sync is enabled, push in background.
                        if !shutting_down_for_status.load(Ordering::Acquire) {
                            if let Ok(st) = repos_for_status.settings.load() {
                                if st.cloud.enabled && st.cloud.auto_sync {
                                    let cloud_bg = cloud_for_status.clone();
                                    let pid_bg = ev.profile_id.clone();
                                    let emit_bg = emit_status.clone();
                                    let logger_bg = logger_for_status.clone();
                                    tokio::spawn(async move {
                                        match cloud_bg.push_profiles(Some(&[pid_bg.clone()]), None).await {
                                            Ok(res) if res.uploaded > 0 => {
                                                if let Ok(status) = cloud_bg.status() {
                                                    if let Ok(val) = serde_json::to_value(&status) {
                                                        emit_bg("cloud.changed", val);
                                                    }
                                                }
                                            }
                                            Ok(_) => {}
                                            Err(err) => {
                                                logger_bg.warn(format!(
                                                    "Auto-sync em nuvem para {pid_bg} falhou: {}",
                                                    err.message
                                                ));
                                            }
                                        }
                                    });
                                }
                            }
                        }
                    }
                }
            }),
            on_profile_updated: Arc::new(move |item| {
                let ev = ProfilesChangedEvent {
                    upserted: vec![item],
                    removed_ids: Vec::new(),
                };
                if let Ok(val) = serde_json::to_value(&ev) {
                    emit_profile_upd("profiles.changed", val);
                }
            }),
            on_fingerprint_changed: Arc::new(move |profile_id| {
                let ev = FingerprintChangedEvent { profile_id };
                if let Ok(val) = serde_json::to_value(&ev) {
                    emit_fp_changed("fingerprint.changed", val);
                }
            }),
        }));

        let runtime_for_root = runtime.clone();
        let profiles_root = Arc::new(ProfilesRootService::new(
            opts.paths.clone(),
            repos.clone(),
            current_root.clone(),
            Arc::new(move || runtime_for_root.has_active()),
            logger.clone(),
        ));

        let current_root_transfer = current_root.clone();
        let transfer_runtime_hook = Arc::new(ContainerTransferRuntimeHook {
            runtime: runtime.clone(),
            engine: engine.clone(),
            repos: repos.clone(),
            current_root: current_root.clone(),
            browser_info: browser_info.clone(),
        });
        let transfer_ext_hook = Arc::new(ContainerTransferExtensionHook {
            store: extension_store.clone(),
            installer: extension_installer.clone(),
            repos: repos.clone(),
            runtime: extension_runtime.clone(),
            emit: emit.clone(),
        });
        let transfer = Arc::new(TransferService::new(TransferDeps {
            paths: opts.paths.clone(),
            repos: repos.clone(),
            profiles_root: Arc::new(move || current_root_transfer.read().unwrap().clone()),
            runtime: transfer_runtime_hook,
            extensions: transfer_ext_hook,
            app_version: APP_VERSION.to_string(),
            logger: logger.clone(),
            now: Arc::new(|| Utc::now().timestamp_millis()),
            kdf_override: None,
        }));

        let current_root_backup = current_root.clone();
        let backup_runtime_hook = Arc::new(ContainerBackupRuntimeHook {
            runtime: runtime.clone(),
        });
        let backup = Arc::new(BackupService::new(BackupDeps {
            paths: opts.paths.clone(),
            repos: repos.clone(),
            profiles_root: Arc::new(move || current_root_backup.read().unwrap().clone()),
            runtime: backup_runtime_hook,
            app_version: APP_VERSION.to_string(),
            now: Arc::new(|| Utc::now().timestamp_millis()),
        }));

        let backup_for_sched = backup.clone();
        let jobs_for_sched = jobs.clone();
        let repos_for_sched = repos.clone();
        let emit_for_sched = emit.clone();
        let logger_for_sched = logger.clone();
        let backup_scheduler = Arc::new(BackupScheduler::new(
            repos.clone(),
            Arc::new(move || {
                let backup = backup_for_sched.clone();
                let jobs = jobs_for_sched.clone();
                let repos = repos_for_sched.clone();
                let emit = emit_for_sched.clone();
                let logger = logger_for_sched.clone();
                Box::pin(async move {
                    let settings = repos.settings.load()?;
                    let job_id = Uuid::new_v4().to_string();
                    let include_profiles = settings.backup.include_profiles;

                    let res = jobs
                        .run(job_id, JobKind::Backup, |ctx| async move {
                            backup
                                .run_backup(
                                    &BackupRunInput {
                                        job_id: ctx.job_id.clone(),
                                        include_profiles,
                                    },
                                    &ctx,
                                )
                                .await
                        })
                        .await;

                    let now = Utc::now().timestamp_millis();
                    let mut next = repos.settings.load()?;
                    match res {
                        Ok(b) => {
                            next.backup_state = BackupState {
                                last_at: Some(now),
                                last_file: Some(b.file_name),
                                last_error: None,
                                skipped: b.skipped,
                            };
                            repos.settings.save(&next)?;
                            if let Ok(v) = serde_json::to_value(&next) {
                                emit("settings.changed", v);
                            }
                            Ok(())
                        }
                        Err(err) => {
                            if err.code != ErrorCode::JobBusy {
                                next.backup_state.last_at = Some(now);
                                next.backup_state.last_error = Some(err.message.clone());
                                let _ = repos.settings.save(&next);
                                if let Ok(v) = serde_json::to_value(&next) {
                                    emit("settings.changed", v);
                                }
                                logger.warn(format!("Backup agendado falhou: {}", err.message));
                            }
                            Err(err)
                        }
                    }
                })
            }),
            Arc::new(|| Utc::now().timestamp_millis()),
            logger.clone(),
        ));

        Ok(Arc::new(Self {
            paths: opts.paths,
            logger,
            db,
            repos,
            secrets,
            dialogs: opts.dialogs,
            emit,
            pool,
            real_ip,
            geo,
            checker,
            limiter,
            updater,
            engine,
            runtime,
            extension_store,
            extension_installer,
            extension_runtime,
            identity_store,
            window_identity,
            cookie_applier,
            jobs,
            transfer,
            profiles_root,
            backup,
            backup_scheduler,
            cloud,
            files,
            current_root,
            browser_info,
            geo_ip_token_cache,
            proxy_check_cancel: Mutex::new(CancelToken::new()),
            proxy_check_state: Arc::new(Mutex::new(ProxyCheckState::default())),
            host_timezone,
            host_languages,
            is_packaged: opts.is_packaged,
            resource_dirs,
            builtin_extension_dir,
            shutdown_tx,
            shutting_down,
            auto_update_handle: Mutex::new(None),
        }))
    }

    pub async fn initialize(self: &Arc<Self>) -> AppResult<()> {
        // 1. Clean temp_dir & import staging, recover orphaned sessions, clean extension staging/GC, install builtin extension
        let _ = fs::remove_dir_all(&self.paths.temp_dir);
        let _ = fs::create_dir_all(&self.paths.temp_dir);
        let import_staging = self.current_root().join(".import-staging");
        if import_staging.exists() {
            let _ = fs::remove_dir_all(&import_staging);
        }

        self.runtime.recover().await?;
        let _ = self.extension_store.clean_staging();
        let _ = self.extension_runtime.collect_garbage();

        if let Some(ref ext_dir) = self.builtin_extension_dir {
            ensure_builtin_facet(
                ext_dir,
                &self.db,
                &self.repos.extensions,
                &self.repos.profiles,
                &self.extension_store,
                &self.extension_installer,
                &self.logger,
            );
        }

        // 2. Seed Geo-IP cache from previously online SQLite proxies
        for proxy in self.repos.proxies.list()? {
            if proxy.check_status == ProxyCheckStatus::Online {
                if let (Some(exit_ip), Some(cc), Some(checked_at)) = (
                    proxy.exit_ip.as_deref(),
                    proxy.country_code.as_deref(),
                    proxy.checked_at,
                ) {
                    let geo = ProxyGeo {
                        country_code: Some(cc.to_string()),
                        country_name: proxy.country_name.clone(),
                        region: proxy.region.clone(),
                        city: proxy.city.clone(),
                        timezone: proxy.timezone.clone(),
                        latitude: proxy.latitude,
                        longitude: proxy.longitude,
                    };
                    self.geo.remember(exit_ip, &geo, checked_at);
                }
            }
        }

        // 3. Resolve & probe Ungoogled Chromium using BrowserCacheRepository (<0.5ms on cache hit)
        let settings = self.repos.settings.load()?;
        let test_bundled_override = std::env::var("FACET_TEST_BUNDLED_BROWSER").ok();
        let skip_download = test_bundled_override
            .as_deref()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("none"));

        if let Some(resolved) = self.updater.resolve(&settings) {
            let info = self.probe_resolved(&resolved.executable_path, resolved.source).await;
            self.set_browser_info(info);
            self.emit_browsers_changed();
        } else {
            let unavailable = BrowserInfo {
                kind: BrowserKind::Ungoogled,
                name: BROWSER_NAME_UNGOOGLED.to_string(),
                available: false,
                executable_path: None,
                source: None,
                product: None,
                user_agent: None,
                profiles_dir: self.current_root().to_string_lossy().into_owned(),
                error: Some("Ungoogled Chromium não encontrado".to_string()),
                checking: !skip_download,
                fingerprint_capabilities: None,
            };
            self.set_browser_info(unavailable);
            self.emit_browsers_changed();

            if !skip_download {
                let container = self.clone();
                let settings_bg = settings.clone();
                tokio::spawn(async move {
                    container.emit_update_progress();
                    let status_poller_stop = Arc::new(AtomicBool::new(false));
                    let poller_flag = status_poller_stop.clone();
                    let poller_c = container.clone();
                    let poller = tokio::spawn(async move {
                        let mut last_pct = None;
                        while !poller_flag.load(Ordering::Acquire) {
                            let st = poller_c.updater.status();
                            if st.progress != last_pct {
                                last_pct = st.progress;
                                poller_c.emit_update_progress();
                            }
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                    });

                    let res = container.updater.ensure_installed(&settings_bg).await;
                    status_poller_stop.store(true, Ordering::Release);
                    poller.abort();

                    match res {
                        Ok(resolved) => {
                            let info = container
                                .probe_resolved(&resolved.executable_path, resolved.source)
                                .await;
                            container.set_browser_info(info);
                        }
                        Err(err) => {
                            let info = BrowserInfo {
                                kind: BrowserKind::Ungoogled,
                                name: BROWSER_NAME_UNGOOGLED.to_string(),
                                available: false,
                                executable_path: None,
                                source: None,
                                product: None,
                                user_agent: None,
                                profiles_dir: container.current_root().to_string_lossy().into_owned(),
                                error: Some(err.message),
                                checking: false,
                                fingerprint_capabilities: None,
                            };
                            container.set_browser_info(info);
                        }
                    }
                    container.emit_update_progress();
                    container.emit_browsers_changed();
                });
            }
        }

        // 4. Start BackupScheduler & 6h auto-update loop
        self.backup_scheduler.start();
        let has_mock_github = std::env::var("FACET_TEST_GITHUB_API_URL")
            .ok()
            .is_some_and(|s| !s.trim().is_empty());
        if settings.browser_auto_update && (!skip_download || has_mock_github) {
            let handle = self
                .updater
                .spawn_auto_update_loop(self.shutdown_tx.subscribe());
            *self.auto_update_handle.lock().unwrap() = Some(handle);
        }

        Ok(())
    }

    pub async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.auto_update_handle.lock().unwrap().take() {
            handle.abort();
        }
        self.backup_scheduler.stop();
        if let Ok(guard) = self.proxy_check_cancel.lock() {
            guard.cancel();
        }
        self.transfer.close();
        if let Err(err) = self.runtime.stop_all().await {
            self.logger.warn(format!(
                "Erro ao encerrar perfis no shutdown: {}",
                err.message
            ));
        }
        self.window_identity.close();
        self.pool.close_all().await;
    }

    pub fn current_root(&self) -> PathBuf {
        self.current_root.read().unwrap().clone()
    }

    pub fn browser_info(&self) -> BrowserInfo {
        let mut info = self.browser_info.read().unwrap().clone();
        info.profiles_dir = self.current_root().to_string_lossy().into_owned();
        info
    }

    pub fn set_browser_info(&self, info: BrowserInfo) {
        *self.browser_info.write().unwrap() = info;
    }

    pub fn emit_browsers_changed(&self) {
        let settings = self.repos.settings.load().unwrap_or_default();
        let payload = crate::models::browser::BrowsersInfo {
            default_browser: settings.default_browser,
            browsers: vec![self.browser_info()],
        };
        if let Ok(val) = serde_json::to_value(&payload) {
            (self.emit)("browsers.changed", val);
        }
    }

    pub fn emit_update_progress(&self) {
        let st = self.updater.status();
        if let Ok(val) = serde_json::to_value(&st) {
            (self.emit)("browser.updateProgress", val);
        }
    }

    pub fn emit_event<T: serde::Serialize>(&self, channel: &str, payload: &T) {
        if let Ok(val) = serde_json::to_value(payload) {
            (self.emit)(channel, val);
        }
    }

    pub fn capabilities_or_preview(&self) -> FingerprintCapabilities {
        self.browser_info
            .read()
            .ok()
            .and_then(|b| b.fingerprint_capabilities.clone())
            .unwrap_or_else(|| preview_capabilities(Some(PREVIEW_ENGINE_MAJOR)))
    }

    pub fn engine_product(&self) -> Option<String> {
        self.browser_info
            .read()
            .ok()
            .and_then(|b| b.product.clone())
    }

    pub fn prod_version(&self) -> String {
        prod_version_from(self.engine_product().as_deref())
    }

    pub fn host_locale(&self) -> HostLocale {
        HostLocale {
            timezone: self.host_timezone.clone(),
            languages: self.host_languages.clone(),
        }
    }

    pub async fn probe_resolved(&self, executable: &Path, source: BrowserSource) -> BrowserInfo {
        let probe_dir = self.paths.temp_dir.join("probe-ungoogled");
        let profiles_dir = self.current_root();
        match probe_browser_info(
            executable,
            source,
            &profiles_dir,
            &probe_dir,
            Some(&self.repos.browser_cache),
            &self.logger,
        )
        .await
        {
            Ok(info) => info,
            Err(err) => BrowserInfo {
                kind: BrowserKind::Ungoogled,
                name: BROWSER_NAME_UNGOOGLED.to_string(),
                available: false,
                executable_path: Some(executable.to_string_lossy().into_owned()),
                source: Some(source),
                product: None,
                user_agent: None,
                profiles_dir: profiles_dir.to_string_lossy().into_owned(),
                error: Some(err.message),
                checking: false,
                fingerprint_capabilities: None,
            },
        }
    }

    pub async fn refresh_browser_detection(&self) -> BrowserInfo {
        let settings = self.repos.settings.load().unwrap_or_default();
        if let Some(resolved) = resolve_executable(&self.paths, &settings, &self.resource_dirs) {
            let info = self
                .probe_resolved(&resolved.executable_path, resolved.source)
                .await;
            self.set_browser_info(info.clone());
            self.emit_browsers_changed();
            return info;
        }
        let info = BrowserInfo {
            kind: BrowserKind::Ungoogled,
            name: BROWSER_NAME_UNGOOGLED.to_string(),
            available: false,
            executable_path: None,
            source: None,
            product: None,
            user_agent: None,
            profiles_dir: self.current_root().to_string_lossy().into_owned(),
            error: Some("Ungoogled Chromium não encontrado".to_string()),
            checking: false,
            fingerprint_capabilities: None,
        };
        self.set_browser_info(info.clone());
        self.emit_browsers_changed();
        info
    }

    pub fn stage_and_delete_profile_dir(&self, id: &str) -> AppResult<()> {
        let root = self.current_root();
        let pending = root.join(".pending-delete");
        fs::create_dir_all(&pending)?;
        let dir = root.join(id);
        let target = pending.join(id);
        if target.exists() {
            return Err(AppError::io("Exclusão anterior ainda pendente"));
        }
        if dir.exists() {
            fs::rename(&dir, &target)?;
        }
        Ok(())
    }

    pub fn rollback_profile_dir(&self, id: &str) -> AppResult<()> {
        let root = self.current_root();
        let pending = root.join(".pending-delete");
        let source = pending.join(id);
        let dir = root.join(id);
        if source.exists() && !dir.exists() {
            fs::rename(&source, &dir)?;
        }
        Ok(())
    }

    pub fn finish_profile_dir_deletion(&self, id: &str) -> AppResult<()> {
        let _ = fs::remove_dir_all(self.paths.identity_dir.join(id));
        let target = self.current_root().join(".pending-delete").join(id);
        if target.exists() {
            fs::remove_dir_all(&target)?;
        }
        Ok(())
    }

    pub fn save_and_emit_settings(&self, settings: &AppSettings) -> AppResult<()> {
        self.repos.settings.save(settings)?;
        self.updater.set_auto_update(settings.browser_auto_update);
        self.emit_event("settings.changed", settings);
        Ok(())
    }

    pub fn record_proxy_check(&self, id: &str, outcome: &ProxyCheckOutcome) -> AppResult<()> {
        let saved = match self.repos.proxies.save_check(id, outcome) {
            Ok(s) => s,
            Err(err) if err.code == ErrorCode::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        self.emit_event(
            "proxies.changed",
            &ProxiesChangedEvent {
                upserted: vec![saved.clone()],
                removed_ids: Vec::new(),
            },
        );
        if outcome.error.as_ref().is_some_and(|e| e.code == ErrorCode::ProxyRealIp) {
            self.logger.warn(format!(
                "Proxy {}:{} sai pelo IP real desta conexão; perfis com ele não abrem",
                saved.host, saved.port
            ));
        }
        if outcome.status == ProxyCheckStatus::Online {
            let proxy_geo = ProxyGeo {
                country_code: saved.country_code.clone(),
                country_name: saved.country_name.clone(),
                region: saved.region.clone(),
                city: saved.city.clone(),
                timezone: saved.timezone.clone(),
                latitude: saved.latitude,
                longitude: saved.longitude,
            };
            let host = self.host_locale();
            let now = Utc::now().timestamp_millis();
            let mut changed_profiles = Vec::new();
            for profile in self
                .repos
                .profiles
                .list(crate::models::profile::ProfileScope::Active)?
            {
                if profile.proxy_id.as_deref() != Some(saved.id.as_str()) {
                    continue;
                }
                let next_fp = crate::browser::fingerprint::sync_fingerprint(
                    &profile.fingerprint,
                    Some(&proxy_geo),
                    &host,
                );
                if !crate::browser::fingerprint::same_fingerprint(&next_fp, &profile.fingerprint) {
                    let updated = self.repos.profiles.update(
                        &profile.id,
                        &ProfileDbPatch {
                            fingerprint: Some(next_fp),
                            updated_at: Some(now),
                            ..Default::default()
                        },
                    )?;
                    changed_profiles.push(updated);
                }
            }
            if !changed_profiles.is_empty() {
                emit_profiles_upserted(&self.emit, &changed_profiles);
                for p in &changed_profiles {
                    self.emit_event(
                        "fingerprint.changed",
                        &FingerprintChangedEvent {
                            profile_id: p.id.clone(),
                        },
                    );
                }
            }
        }
        Ok(())
    }
}

fn emit_profiles_upserted(emit: &EventEmitFn, profiles: &[Profile]) {
    if profiles.is_empty() {
        return;
    }
    let ev = ProfilesChangedEvent {
        upserted: profiles.iter().map(Profile::to_list_item).collect(),
        removed_ids: Vec::new(),
    };
    if let Ok(val) = serde_json::to_value(&ev) {
        emit("profiles.changed", val);
    }
}

fn recover_pending_deletions(
    root: &Path,
    identity_dir: &Path,
    profiles: &crate::db::ProfileRepository,
) -> AppResult<()> {
    let pending = root.join(".pending-delete");
    if !pending.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(&pending)? {
        let entry = entry?;
        let id = entry.file_name().to_string_lossy().into_owned();
        if Uuid::parse_str(&id).is_err() {
            continue;
        }
        let target = root.join(&id);
        if profiles.get(&id)?.is_some() {
            if !target.exists() {
                let _ = fs::rename(entry.path(), &target);
            }
        } else {
            let _ = fs::remove_dir_all(identity_dir.join(&id));
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    Ok(())
}

struct ContainerNetwork {
    repos: Arc<Repositories>,
    pool: Arc<ForwarderPool>,
    checker: Arc<ProxyChecker>,
    limiter: Arc<CheckLimiter>,
    emit: EventEmitFn,
    logger: Logger,
    host_timezone: String,
    host_languages: Vec<String>,
}

impl RuntimeNetwork for ContainerNetwork {
    fn open_proxy(
        &self,
        profile_id: &str,
        proxy_id: &str,
        fixed_port: Option<u16>,
    ) -> Pin<Box<dyn Future<Output = AppResult<(u16, ProxyGeo)>> + Send + '_>> {
        let profile_id = profile_id.to_string();
        let proxy_id = proxy_id.to_string();
        Box::pin(async move {
            let proxy = self
                .repos
                .proxies
                .get(&proxy_id)?
                .ok_or_else(|| {
                    AppError::new(
                        ErrorCode::ProxyUnavailable,
                        "O proxy do perfil não existe mais",
                    )
                })?;
            let secrets = self
                .repos
                .proxies
                .secrets(&proxy_id)?
                .ok_or_else(|| {
                    AppError::new(
                        ErrorCode::ProxyUnavailable,
                        "O proxy do perfil não existe mais",
                    )
                })?;
            let upstream = UpstreamProxy::new(
                proxy.id.clone(),
                proxy.proxy_type,
                proxy.host.clone(),
                proxy.port,
                proxy.username.clone(),
                secrets.password,
                secrets.change_ip_url,
            );

            let port = self
                .pool
                .open(&profile_id, &proxy_id, upstream.clone(), fixed_port)
                .await?;

            let secret_owned = upstream.redacted_secrets();
            let secret_refs: Vec<&str> = secret_owned.iter().map(String::as_str).collect();
            let outcome = match self
                .limiter
                .run(None, || self.checker.check_port(port, None, &secret_refs))
                .await
            {
                Ok(out) => out,
                Err(err) => {
                    self.pool.close(&profile_id).await;
                    return Err(err);
                }
            };

            if let Ok(saved) = self.repos.proxies.save_check(&proxy_id, &outcome) {
                if let Ok(val) = serde_json::to_value(&ProxiesChangedEvent {
                    upserted: vec![saved],
                    removed_ids: Vec::new(),
                }) {
                    (self.emit)("proxies.changed", val);
                }
            }

            if let Some(blocker) = launch_blocker(&outcome) {
                self.pool.close(&profile_id).await;
                if blocker.code == ErrorCode::ProxyRealIp {
                    self.logger.warn(format!(
                        "Proxy {}:{} sai pelo IP real desta conexão; abertura bloqueada",
                        proxy.host, proxy.port
                    ));
                }
                return Err(blocker);
            }

            let geo = ProxyGeo {
                country_code: outcome.country_code,
                country_name: outcome.country_name,
                region: outcome.region,
                city: outcome.city,
                timezone: outcome.timezone,
                latitude: outcome.latitude,
                longitude: outcome.longitude,
            };
            // Sync active profiles using this proxy if geo changed
            if outcome.status == ProxyCheckStatus::Online {
                let host = HostLocale {
                    timezone: self.host_timezone.clone(),
                    languages: self.host_languages.clone(),
                };
                let now = Utc::now().timestamp_millis();
                if let Ok(profiles) = self
                    .repos
                    .profiles
                    .list(crate::models::profile::ProfileScope::Active)
                {
                    let mut changed = Vec::new();
                    for prof in profiles {
                        if prof.proxy_id.as_deref() == Some(proxy_id.as_str()) {
                            let next_fp = crate::browser::fingerprint::sync_fingerprint(
                                &prof.fingerprint,
                                Some(&geo),
                                &host,
                            );
                            if !crate::browser::fingerprint::same_fingerprint(
                                &next_fp,
                                &prof.fingerprint,
                            ) {
                                if let Ok(upd) = self.repos.profiles.update(
                                    &prof.id,
                                    &ProfileDbPatch {
                                        fingerprint: Some(next_fp),
                                        updated_at: Some(now),
                                        ..Default::default()
                                    },
                                ) {
                                    changed.push(upd);
                                }
                            }
                        }
                    }
                    emit_profiles_upserted(&self.emit, &changed);
                }
            }

            Ok((port, geo))
        })
    }

    fn close_proxy(
        &self,
        profile_id: &str,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let profile_id = profile_id.to_string();
        Box::pin(async move {
            self.pool.close(&profile_id).await;
        })
    }
}

struct ContainerTransferRuntimeHook {
    runtime: Arc<BrowserRuntime>,
    engine: Arc<UngoogledEngine>,
    repos: Arc<Repositories>,
    current_root: Arc<RwLock<PathBuf>>,
    browser_info: Arc<RwLock<BrowserInfo>>,
}

impl TransferRuntimeHook for ContainerTransferRuntimeHook {
    fn is_active(&self, profile_id: &str) -> bool {
        self.runtime.status(profile_id).is_active()
    }

    fn stop_for_export<'a>(
        &'a self,
        profile_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = AppResult<bool>> + Send + 'a>> {
        Box::pin(async move {
            if !self.runtime.status(profile_id).is_active() {
                return Ok(false);
            }
            self.runtime.stop(profile_id).await?;
            Ok(true)
        })
    }

    fn read_cookies<'a>(
        &'a self,
        profile_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = AppResult<Vec<BrowserCookie>>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(client) = self.runtime.client(profile_id).await {
                return read_cookies_cdp(&client).await;
            }
            let dir = self.current_root.read().unwrap().join(profile_id);
            if !dir.exists() {
                return Ok(Vec::new());
            }
            let settings = self.repos.settings.load()?;
            let offline = self.engine.open_offline(&dir, &settings).await?;
            let res = read_cookies_cdp(&offline.client).await;
            let _ = offline.close().await;
            res
        })
    }

    fn engine_product(&self) -> Option<String> {
        self.browser_info
            .read()
            .ok()
            .and_then(|b| b.product.clone())
    }
}

struct ContainerTransferExtensionHook {
    store: Arc<ExtensionStore>,
    installer: Arc<ExtensionInstaller>,
    repos: Arc<Repositories>,
    runtime: Arc<ExtensionRuntime>,
    emit: EventEmitFn,
}

impl TransferExtensionHook for ContainerTransferExtensionHook {
    fn extension_dir(&self, id: &str, dir_name: &str) -> PathBuf {
        self.store
            .directory(id, dir_name)
            .unwrap_or_else(|_| self.store.root().join(id).join(dir_name))
    }

    fn import_folder<'a>(
        &'a self,
        dir: &'a Path,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'a>> {
        Box::pin(async move {
            let pkg = self.installer.from_folder(
                dir,
                ExtensionSource::Folder,
                &InstallRequest::default(),
            )?;
            let now = Utc::now().timestamp_millis();
            let (summary, _) = self.repos.extensions.save_package(&pkg, now)?;
            self.store.settle(&pkg.id, &pkg.dir_name);
            let _ = self.runtime.collect_garbage();
            if let Ok(val) = serde_json::to_value(&ExtensionsChangedEvent {
                upserted: vec![summary],
                removed_ids: Vec::new(),
            }) {
                (self.emit)("extensions.changed", val);
            }
            Ok(())
        })
    }
}

struct ContainerBackupRuntimeHook {
    runtime: Arc<BrowserRuntime>,
}

impl BackupRuntimeHook for ContainerBackupRuntimeHook {
    fn is_active(&self, profile_id: &str) -> bool {
        self.runtime.status(profile_id).is_active()
    }
}

pub fn interface_language_for(locales: &[String]) -> Option<Language> {
    for locale in locales {
        let base = locale
            .trim()
            .to_ascii_lowercase()
            .split(['-', '_'])
            .next()
            .unwrap_or("")
            .to_string();
        match base.as_str() {
            "pt" => return Some(Language::PtBr),
            "es" => return Some(Language::Es),
            "en" => return Some(Language::En),
            _ => {}
        }
    }
    None
}

pub fn detect_system_languages() -> Vec<String> {
    let raw = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_MESSAGES"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_else(|_| "en-US".to_string());
    let cleaned = raw
        .split('.')
        .next()
        .unwrap_or("en-US")
        .replace('_', "-")
        .trim()
        .to_string();
    if cleaned.is_empty() || cleaned.eq_ignore_ascii_case("C") || cleaned.eq_ignore_ascii_case("POSIX") {
        vec!["en-US".to_string(), "en".to_string()]
    } else {
        vec![cleaned, "en-US".to_string(), "en".to_string()]
    }
}

pub fn detect_system_timezone() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        let trimmed = tz.trim();
        if !trimmed.is_empty() && crate::browser::data::valid_timezone(trimmed) {
            return trimmed.to_string();
        }
    }
    #[cfg(unix)]
    if let Ok(link) = fs::read_link("/etc/localtime") {
        let s = link.to_string_lossy();
        if let Some(pos) = s.find("zoneinfo/") {
            let candidate = &s[pos + "zoneinfo/".len()..];
            if crate::browser::data::valid_timezone(candidate) {
                return candidate.to_string();
            }
        }
    }
    #[cfg(unix)]
    if let Ok(tz) = fs::read_to_string("/etc/timezone") {
        let trimmed = tz.trim();
        if !trimmed.is_empty() && crate::browser::data::valid_timezone(trimmed) {
            return trimmed.to_string();
        }
    }
    "UTC".to_string()
}

pub fn platform_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

pub fn arch_name() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        "x64"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        std::env::consts::ARCH
    }
}

pub fn ensure_catalog_changed(emit: &EventEmitFn, entity: CatalogEntity) {
    if let Ok(val) = serde_json::to_value(&CatalogChangedEvent { entity }) {
        emit("catalog.changed", val);
    }
}
