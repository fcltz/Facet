use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::db::SessionRepository;
use crate::error::{AppError, AppResult, ErrorCode};
use crate::logger::Logger;
use crate::models::browser::BrowserSource;
use crate::models::settings::AppSettings;
use crate::paths::AppPaths;

const DEFAULT_GITHUB_API_BASE: &str = "https://api.github.com";
const AUTO_UPDATE_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const MAX_DOWNLOAD_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserUpdateStatus {
    pub installed_version: Option<String>,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub updating: bool,
    pub progress: Option<u8>,
    pub auto_update: bool,
    pub last_checked_at: Option<i64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentBrowserManifest {
    pub version: String,
    pub executable: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserVersionMetadata {
    pub version: String,
    pub executable: String,
    pub sha256: String,
    pub installed_at: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GithubRelease {
    pub tag_name: String,
    #[serde(default)]
    pub assets: Vec<GithubReleaseAsset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GithubReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetPlatform {
    WindowsX64,
    WindowsArm64,
    LinuxX64,
    LinuxArm64,
}

impl TargetPlatform {
    pub fn current() -> AppResult<Self> {
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        return Ok(Self::WindowsX64);
        #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
        return Ok(Self::WindowsArm64);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        return Ok(Self::LinuxX64);
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        return Ok(Self::LinuxArm64);
        #[cfg(not(any(
            all(target_os = "windows", target_arch = "x86_64"),
            all(target_os = "windows", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "aarch64"),
        )))]
        Err(AppError::new(
            ErrorCode::BrowserNotFound,
            "Plataforma não suportada para download automático do Ungoogled Chromium",
        ))
    }

    pub fn release_repo(self) -> &'static str {
        match self {
            Self::WindowsX64 | Self::WindowsArm64 => {
                "ungoogled-software/ungoogled-chromium-windows"
            }
            Self::LinuxX64 | Self::LinuxArm64 => {
                "ungoogled-software/ungoogled-chromium-portablelinux"
            }
        }
    }

    pub fn matches_asset(self, asset_name: &str) -> bool {
        let lower = asset_name.to_ascii_lowercase();
        match self {
            Self::WindowsX64 => lower.ends_with("_windows_x64.zip"),
            Self::WindowsArm64 => {
                lower.ends_with("_windows_arm64.zip") || lower.ends_with("_arm64.zip")
            }
            Self::LinuxX64 => {
                lower.ends_with("-x86_64_linux.tar.xz") || lower.ends_with("_x86_64_linux.tar.xz")
            }
            Self::LinuxArm64 => {
                lower.ends_with("-arm64_linux.tar.xz") || lower.ends_with("_arm64_linux.tar.xz")
            }
        }
    }

    pub fn executable_candidates(self) -> &'static [&'static str] {
        match self {
            Self::WindowsX64 | Self::WindowsArm64 => &["chrome.exe"],
            Self::LinuxX64 | Self::LinuxArm64 => &["chrome", "chrome-wrapper"],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBrowser {
    pub executable_path: PathBuf,
    pub source: BrowserSource,
    pub managed_version: Option<String>,
}

fn managed_root(paths: &AppPaths) -> PathBuf {
    paths.browsers_dir.join("ungoogled-chromium")
}

fn current_manifest_path(paths: &AppPaths) -> PathBuf {
    managed_root(paths).join("current.json")
}

pub fn read_current_manifest(paths: &AppPaths) -> Option<CurrentBrowserManifest> {
    let raw = fs::read_to_string(current_manifest_path(paths)).ok()?;
    serde_json::from_str::<CurrentBrowserManifest>(&raw).ok()
}

fn exe_candidates_for_host() -> &'static [&'static str] {
    if cfg!(target_os = "windows") {
        &["chrome.exe"]
    } else {
        &["chrome", "chrome-wrapper"]
    }
}

fn bundled_candidates(resource_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let exe_names = exe_candidates_for_host();
    let mut out = Vec::new();
    for dir in resource_dirs {
        let base = dir.join("browsers").join("ungoogled-chromium");
        for name in exe_names {
            out.push(base.join(name));
        }
    }
    let vendor_base = PathBuf::from("vendor").join("ungoogled-chromium");
    for name in exe_names {
        out.push(vendor_base.join(name));
    }
    out
}

fn parse_version_sort_key(version: &str) -> (Vec<u64>, String) {
    let nums = version
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<u64>().ok())
        .collect::<Vec<_>>();
    (nums, version.to_string())
}

fn resolve_legacy_browser_dir(paths: &AppPaths) -> Option<ResolvedBrowser> {
    let legacy_root = paths.user_data.join("browser");
    if !legacy_root.is_dir() {
        return None;
    }
    let entries = fs::read_dir(&legacy_root).ok()?;
    let exe_names = exe_candidates_for_host();
    let mut best: Option<((Vec<u64>, String), String, PathBuf)> = None;

    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(name) = dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with('.') || !is_safe_version_dir(name) {
            continue;
        }
        let Some(exe) = exe_names
            .iter()
            .map(|candidate| dir.join(candidate))
            .find(|p| p.is_file())
        else {
            continue;
        };
        let key = parse_version_sort_key(name);
        if best.as_ref().is_none_or(|(best_key, _, _)| key > *best_key) {
            best = Some((key, name.to_string(), exe));
        }
    }

    best.map(|(_, version, executable_path)| ResolvedBrowser {
        executable_path,
        source: BrowserSource::Bundled,
        managed_version: Some(version),
    })
}

/// Resolves the Ungoogled Chromium executable strictly in the required order:
/// 1) `FACET_TEST_BUNDLED_BROWSER` (`"none"` skips bundled; explicit path resolves immediately)
/// 2) `settings.browser_paths.ungoogled` (if non-empty)
/// 3) Managed version in `<paths.browsers_dir>/ungoogled-chromium/current.json` -> `<version>/`
/// 4) Legacy `<user_data>/browser/<version>/` (picks the latest version found)
/// 5) Bundled binary (`<resources>/browsers/ungoogled-chromium/` or `vendor/ungoogled-chromium/`)
pub fn resolve_executable(
    paths: &AppPaths,
    settings: &AppSettings,
    resource_dirs: &[PathBuf],
) -> Option<ResolvedBrowser> {
    let test_override = std::env::var("FACET_TEST_BUNDLED_BROWSER").ok();
    let skip_bundled = test_override
        .as_deref()
        .map(|v| v.trim().eq_ignore_ascii_case("none"))
        .unwrap_or(false);

    if let Some(ref raw) = test_override {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("none") {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(ResolvedBrowser {
                    executable_path: p,
                    source: BrowserSource::Bundled,
                    managed_version: None,
                });
            }
            return None;
        }
    }

    let manual = settings.browser_paths.ungoogled.trim();
    if !manual.is_empty() {
        let p = PathBuf::from(manual);
        if p.is_file() {
            return Some(ResolvedBrowser {
                executable_path: p,
                source: BrowserSource::Custom,
                managed_version: None,
            });
        }
    }

    if let Some(current) = read_current_manifest(paths) {
        if is_safe_version_dir(&current.version) {
            let version_dir = managed_root(paths).join(&current.version);
            let candidate = version_dir.join(&current.executable);
            if candidate.is_file() {
                return Some(ResolvedBrowser {
                    executable_path: candidate,
                    source: BrowserSource::Bundled,
                    managed_version: Some(current.version),
                });
            }
        }
    }

    if !skip_bundled {
        if let Some(legacy) = resolve_legacy_browser_dir(paths) {
            return Some(legacy);
        }

        for candidate in bundled_candidates(resource_dirs) {
            if candidate.is_file() {
                return Some(ResolvedBrowser {
                    executable_path: candidate,
                    source: BrowserSource::Bundled,
                    managed_version: None,
                });
            }
        }
    }

    None
}

fn is_safe_version_dir(version: &str) -> bool {
    !version.is_empty()
        && !version.contains('/')
        && !version.contains('\\')
        && !version.contains("..")
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

pub fn parse_sha256_digest(digest: Option<&str>) -> AppResult<String> {
    let raw = digest.ok_or_else(|| {
        AppError::new(
            ErrorCode::BrowserNotFound,
            "Asset do release sem digest SHA-256",
        )
    })?;
    let hex_part = raw.trim().strip_prefix("sha256:").ok_or_else(|| {
        AppError::new(
            ErrorCode::BrowserNotFound,
            format!("Formato de digest não suportado: {raw}"),
        )
    })?;
    if hex_part.len() != 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AppError::new(
            ErrorCode::BrowserNotFound,
            "Digest SHA-256 inválido no asset",
        ));
    }
    Ok(hex_part.to_ascii_lowercase())
}

pub fn select_release_asset(
    release: &GithubRelease,
    platform: TargetPlatform,
) -> AppResult<&GithubReleaseAsset> {
    release
        .assets
        .iter()
        .find(|asset| platform.matches_asset(&asset.name))
        .ok_or_else(|| {
            AppError::new(
                ErrorCode::BrowserNotFound,
                format!(
                    "Nenhum asset compatível encontrado no release {} para {:?}",
                    release.tag_name, platform
                ),
            )
        })
}

fn sanitize_relative_path(raw_path: &Path) -> AppResult<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in raw_path.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(AppError::io(format!(
                    "Caminho inválido durante extração (path traversal): {}",
                    raw_path.display()
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(AppError::io("Entrada vazia no arquivo do navegador"));
    }
    Ok(clean)
}

pub fn extract_tar_xz(archive_path: &Path, dest_dir: &Path) -> AppResult<()> {
    let file = File::open(archive_path)?;
    let reader = BufReader::new(file);
    let xz = xz2::read::XzDecoder::new(reader);
    let mut archive = tar::Archive::new(xz);

    let entries = archive.entries().map_err(|e| {
        AppError::io(format!("Falha ao ler arquivo tar.xz do navegador: {e}"))
    })?;

    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| {
            AppError::io(format!("Entrada tar.xz corrompida: {e}"))
        })?;
        let entry_type = entry.header().entry_type();
        let rel = sanitize_relative_path(&entry.path().map_err(|e| {
            AppError::io(format!("Caminho inválido no tar.xz: {e}"))
        })?)?;
        let target = dest_dir.join(&rel);

        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err(AppError::io(format!(
                "Links não são permitidos no pacote do navegador: {}",
                rel.display()
            )));
        } else if entry_type.is_dir() {
            fs::create_dir_all(&target)?;
        } else if entry_type.is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out = File::create(&target)?;
            std::io::copy(&mut entry, &mut out)?;
            out.flush()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(mode) = entry.header().mode() {
                    let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o777));
                }
            }
        }
    }
    Ok(())
}

pub fn extract_zip(archive_path: &Path, dest_dir: &Path) -> AppResult<()> {
    let file = File::open(archive_path)?;
    let mut archive = zip::ZipArchive::new(BufReader::new(file))
        .map_err(|e| AppError::io(format!("Arquivo ZIP do navegador inválido: {e}")))?;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| AppError::io(format!("Entrada ZIP corrompida: {e}")))?;
        let rel = sanitize_relative_path(Path::new(entry.name()))?;

        #[cfg(unix)]
        let is_symlink = entry
            .unix_mode()
            .map(|m| (m & 0o170000) == 0o120000)
            .unwrap_or(false);
        #[cfg(not(unix))]
        let is_symlink = false;

        if is_symlink {
            return Err(AppError::io(format!(
                "Links simbólicos não são permitidos no ZIP do navegador: {}",
                rel.display()
            )));
        }

        let target = dest_dir.join(&rel);
        if entry.is_dir() {
            fs::create_dir_all(&target)?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out = File::create(&target)?;
            std::io::copy(&mut entry, &mut out)?;
            out.flush()?;
            #[cfg(unix)]
            if let Some(mode) = entry.unix_mode() {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o777));
            }
        }
    }
    Ok(())
}

/// If extraction placed everything inside a single top-level directory, promote its contents
/// directly into `root` so `<version>/chrome` or `<version>/chrome.exe` lives at a predictable path.
fn flatten_single_root_dir(root: &Path) -> AppResult<()> {
    let entries: Vec<_> = fs::read_dir(root)?.collect::<Result<Vec<_>, _>>()?;
    if entries.len() == 1 && entries[0].file_type()?.is_dir() {
        let inner = entries[0].path();
        let temp_move = root.join(format!(".flatten-{}", Uuid::new_v4()));
        fs::rename(&inner, &temp_move)?;
        for child in fs::read_dir(&temp_move)? {
            let child = child?;
            let dest = root.join(child.file_name());
            fs::rename(child.path(), dest)?;
        }
        let _ = fs::remove_dir(&temp_move);
    }
    Ok(())
}

fn find_executable_in_dir(dir: &Path, platform: TargetPlatform) -> Option<String> {
    for candidate in platform.executable_candidates() {
        let p = dir.join(candidate);
        if p.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o755));
            }
            return Some((*candidate).to_string());
        }
    }
    None
}

pub fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> AppResult<()> {
    let parent = path
        .parent()
        .ok_or_else(|| AppError::io("Caminho sem diretório pai"))?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("tmp"),
        Uuid::new_v4()
    ));
    let json = serde_json::to_string_pretty(value)?;
    fs::write(&tmp, json)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn normalize_release_version(tag: &str) -> String {
    tag.trim().trim_start_matches('v').to_string()
}

pub struct BrowserUpdater {
    paths: AppPaths,
    sessions: Arc<SessionRepository>,
    logger: Logger,
    api_base_url: String,
    http: reqwest::Client,
    status: Arc<Mutex<BrowserUpdateStatus>>,
    install_lock: Arc<AsyncMutex<()>>,
    resource_dirs: Vec<PathBuf>,
}

impl BrowserUpdater {
    pub fn new(
        paths: AppPaths,
        sessions: Arc<SessionRepository>,
        logger: Logger,
        auto_update: bool,
        resource_dirs: Vec<PathBuf>,
    ) -> Self {
        Self::with_api_base(
            paths,
            sessions,
            logger,
            auto_update,
            resource_dirs,
            DEFAULT_GITHUB_API_BASE.to_string(),
        )
    }

    pub fn with_api_base(
        paths: AppPaths,
        sessions: Arc<SessionRepository>,
        logger: Logger,
        auto_update: bool,
        resource_dirs: Vec<PathBuf>,
        api_base_url: String,
    ) -> Self {
        let installed_version = read_current_manifest(&paths).map(|m| m.version);
        let http = reqwest::Client::builder()
            .user_agent("Facet-Browsers-Antidetect/1.0")
            .timeout(Duration::from_secs(300))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            paths,
            sessions,
            logger,
            api_base_url: api_base_url.trim_end_matches('/').to_string(),
            http,
            status: Arc::new(Mutex::new(BrowserUpdateStatus {
                installed_version,
                latest_version: None,
                update_available: false,
                updating: false,
                progress: None,
                auto_update,
                last_checked_at: None,
                error: None,
            })),
            install_lock: Arc::new(AsyncMutex::new(())),
            resource_dirs,
        }
    }

    pub fn status(&self) -> BrowserUpdateStatus {
        self.status
            .lock()
            .map(|s| s.clone())
            .unwrap_or(BrowserUpdateStatus {
                installed_version: None,
                latest_version: None,
                update_available: false,
                updating: false,
                progress: None,
                auto_update: true,
                last_checked_at: None,
                error: Some("Status lock poisoned".to_string()),
            })
    }

    pub fn set_auto_update(&self, enabled: bool) {
        if let Ok(mut st) = self.status.lock() {
            st.auto_update = enabled;
        }
    }

    pub fn resolve(&self, settings: &AppSettings) -> Option<ResolvedBrowser> {
        resolve_executable(&self.paths, settings, &self.resource_dirs)
    }

    pub async fn fetch_latest_release(
        &self,
        platform: TargetPlatform,
    ) -> AppResult<GithubRelease> {
        let url = format!(
            "{}/repos/{}/releases/latest",
            self.api_base_url,
            platform.release_repo()
        );
        let resp = self
            .http
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|e| {
                AppError::new(
                    ErrorCode::BrowserNotFound,
                    format!("Falha ao consultar atualizações do Ungoogled Chromium: {e}"),
                )
            })?;
        if !resp.status().is_success() {
            return Err(AppError::new(
                ErrorCode::BrowserNotFound,
                format!("GitHub Releases respondeu HTTP {}", resp.status()),
            ));
        }
        resp.json::<GithubRelease>().await.map_err(|e| {
            AppError::new(
                ErrorCode::BrowserNotFound,
                format!("Resposta inválida do GitHub Releases: {e}"),
            )
        })
    }

    pub async fn check_for_updates(
        &self,
        platform: TargetPlatform,
    ) -> AppResult<BrowserUpdateStatus> {
        let release = match self.fetch_latest_release(platform).await {
            Ok(r) => r,
            Err(err) => {
                if let Ok(mut st) = self.status.lock() {
                    st.last_checked_at = Some(Utc::now().timestamp_millis());
                    st.error = Some(err.message.clone());
                }
                return Err(err);
            }
        };
        let latest = normalize_release_version(&release.tag_name);
        let current = read_current_manifest(&self.paths).map(|m| m.version);
        let update_available = current.as_deref() != Some(latest.as_str());
        let now = Utc::now().timestamp_millis();

        if let Ok(mut st) = self.status.lock() {
            st.installed_version = current;
            st.latest_version = Some(latest);
            st.update_available = update_available;
            st.last_checked_at = Some(now);
            st.error = None;
        }
        Ok(self.status())
    }

    /// Downloads, verifies SHA-256, extracts to staging, writes `facet-browser.json`, and
    /// atomically updates `current.json` without touching currently running browser processes.
    pub async fn install_latest(&self, platform: TargetPlatform) -> AppResult<ResolvedBrowser> {
        let _guard = self.install_lock.lock().await;
        if let Ok(mut st) = self.status.lock() {
            st.updating = true;
            st.progress = Some(0);
            st.error = None;
        }

        let res = self.install_latest_inner(platform).await;
        if let Ok(mut st) = self.status.lock() {
            st.updating = false;
            match &res {
                Ok(resolved) => {
                    st.installed_version = resolved.managed_version.clone();
                    st.latest_version = resolved.managed_version.clone();
                    st.update_available = false;
                    st.progress = Some(100);
                    st.error = None;
                    st.last_checked_at = Some(Utc::now().timestamp_millis());
                }
                Err(err) => {
                    st.progress = None;
                    st.error = Some(err.message.clone());
                }
            }
        }
        res
    }

    async fn install_latest_inner(&self, platform: TargetPlatform) -> AppResult<ResolvedBrowser> {
        let release = self.fetch_latest_release(platform).await?;
        let asset = select_release_asset(&release, platform)?;
        let expected_sha = parse_sha256_digest(asset.digest.as_deref())?;
        let version = normalize_release_version(&release.tag_name);
        if !is_safe_version_dir(&version) {
            return Err(AppError::io(format!(
                "Versão de release inválida: {version}"
            )));
        }

        let base_dir = managed_root(&self.paths);
        let version_dir = base_dir.join(&version);
        if version_dir.is_dir() {
            if let Some(exe) = find_executable_in_dir(&version_dir, platform) {
                let current = CurrentBrowserManifest {
                    version: version.clone(),
                    executable: exe.clone(),
                    updated_at: Utc::now().timestamp_millis(),
                };
                atomic_write_json(&current_manifest_path(&self.paths), &current)?;
                return Ok(ResolvedBrowser {
                    executable_path: version_dir.join(exe),
                    source: BrowserSource::Bundled,
                    managed_version: Some(version),
                });
            }
        }

        let staging_root = base_dir.join(".staging").join(Uuid::new_v4().to_string());
        fs::create_dir_all(&staging_root)?;
        let archive_path = staging_root.join(&asset.name);
        let extract_dir = staging_root.join("extracted");
        fs::create_dir_all(&extract_dir)?;

        let result = async {
            let computed_sha = self
                .download_and_hash(&asset.browser_download_url, &archive_path, asset.size)
                .await?;
            if computed_sha != expected_sha {
                return Err(AppError::new(
                    ErrorCode::BrowserNotFound,
                    format!(
                        "Verificação SHA-256 falhou para {}: esperado {expected_sha}, obtido {computed_sha}",
                        asset.name
                    ),
                ));
            }

            let lower_name = asset.name.to_ascii_lowercase();
            let archive_clone = archive_path.clone();
            let extract_clone = extract_dir.clone();
            tokio::task::spawn_blocking(move || {
                if lower_name.ends_with(".tar.xz") {
                    extract_tar_xz(&archive_clone, &extract_clone)
                } else if lower_name.ends_with(".zip") {
                    extract_zip(&archive_clone, &extract_clone)
                } else {
                    Err(AppError::io("Formato de pacote do navegador não suportado"))
                }
            })
            .await
            .map_err(|e| AppError::internal(format!("Falha ao extrair navegador: {e}")))??;

            flatten_single_root_dir(&extract_dir)?;
            let exe_name = find_executable_in_dir(&extract_dir, platform).ok_or_else(|| {
                AppError::new(
                    ErrorCode::BrowserNotFound,
                    "Executável do Ungoogled Chromium não encontrado após extração",
                )
            })?;

            let now = Utc::now().timestamp_millis();
            let meta = BrowserVersionMetadata {
                version: version.clone(),
                executable: exe_name.clone(),
                sha256: computed_sha,
                installed_at: now,
            };
            atomic_write_json(&extract_dir.join("facet-browser.json"), &meta)?;

            if version_dir.exists() {
                let _ = fs::remove_dir_all(&version_dir);
            }
            fs::rename(&extract_dir, &version_dir)?;

            let current = CurrentBrowserManifest {
                version: version.clone(),
                executable: exe_name.clone(),
                updated_at: now,
            };
            atomic_write_json(&current_manifest_path(&self.paths), &current)?;

            let _ = self.collect_garbage();

            Ok(ResolvedBrowser {
                executable_path: version_dir.join(exe_name),
                source: BrowserSource::Bundled,
                managed_version: Some(version),
            })
        }
        .await;

        let _ = fs::remove_dir_all(&staging_root);
        result
    }

    async fn download_and_hash(
        &self,
        url: &str,
        dest: &Path,
        declared_size: u64,
    ) -> AppResult<String> {
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| AppError::io(format!("Falha ao baixar Ungoogled Chromium: {e}")))?;
        if !resp.status().is_success() {
            return Err(AppError::io(format!(
                "Download do navegador retornou HTTP {}",
                resp.status()
            )));
        }

        let total_bytes = resp.content_length().or((declared_size > 0).then_some(declared_size));
        if let Some(total) = total_bytes {
            if total > MAX_DOWNLOAD_BYTES {
                return Err(AppError::io("Pacote do navegador excede o limite de tamanho"));
            }
        }

        let mut file = File::create(dest)?;
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        let mut stream = resp.bytes_stream();

        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res
                .map_err(|e| AppError::io(format!("Erro de rede durante download: {e}")))?;
            downloaded += chunk.len() as u64;
            if downloaded > MAX_DOWNLOAD_BYTES {
                return Err(AppError::io("Pacote do navegador excede o limite de tamanho"));
            }
            hasher.update(&chunk);
            file.write_all(&chunk)?;
            if let Some(total) = total_bytes {
                if total > 0 {
                    let pct = ((downloaded * 100) / total).min(99) as u8;
                    if let Ok(mut st) = self.status.lock() {
                        st.progress = Some(pct);
                    }
                }
            }
        }
        file.flush()?;
        Ok(hex::encode(hasher.finalize()))
    }

    /// Ensures Ungoogled Chromium is installed. If missing on first launch, downloads and installs it.
    pub async fn ensure_installed(&self, settings: &AppSettings) -> AppResult<ResolvedBrowser> {
        if let Some(resolved) = self.resolve(settings) {
            return Ok(resolved);
        }
        let platform = TargetPlatform::current()?;
        self.logger
            .info("Ungoogled Chromium ausente; baixando versão mais recente...");
        self.install_latest(platform).await
    }

    /// Removes old managed versions not referenced by `current.json` or any active session.
    pub fn collect_garbage(&self) -> AppResult<usize> {
        let base_dir = managed_root(&self.paths);
        if !base_dir.is_dir() {
            return Ok(0);
        }
        let current_ver = read_current_manifest(&self.paths).map(|m| m.version);
        let active_sessions = self.sessions.list().unwrap_or_default();
        let active_paths: HashSet<PathBuf> = active_sessions
            .into_iter()
            .map(|s| PathBuf::from(s.executable_path))
            .collect();

        let mut removed = 0usize;
        for entry in fs::read_dir(&base_dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if current_ver.as_deref() == Some(name) {
                continue;
            }
            let in_use_by_session = active_paths.iter().any(|exe| exe.starts_with(&path));
            if in_use_by_session {
                continue;
            }
            if fs::remove_dir_all(&path).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Background auto-updater loop: checks on boot and every 6 hours if `auto_update` is enabled,
    /// downloading new versions side-by-side without interrupting running profiles.
    pub fn spawn_auto_update_loop(
        self: &Arc<Self>,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let updater = self.clone();
        tokio::spawn(async move {
            loop {
                if updater.status().auto_update {
                    if let Ok(platform) = TargetPlatform::current() {
                        match updater.check_for_updates(platform).await {
                            Ok(st) if st.update_available => {
                                updater.logger.info(format!(
                                    "Nova versão do Ungoogled Chromium disponível ({}); baixando em segundo plano",
                                    st.latest_version.as_deref().unwrap_or("?")
                                ));
                                if let Err(err) = updater.install_latest(platform).await {
                                    updater.logger.warn(format!(
                                        "Falha na atualização automática do navegador: {}",
                                        err.message
                                    ));
                                }
                            }
                            Ok(_) => {}
                            Err(err) => {
                                updater.logger.debug(format!(
                                    "Verificação de atualização do navegador falhou: {}",
                                    err.message
                                ));
                            }
                        }
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(AUTO_UPDATE_INTERVAL) => {}
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        })
    }
}

pub fn sha256_file_hex(path: &Path) -> AppResult<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16384];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}
