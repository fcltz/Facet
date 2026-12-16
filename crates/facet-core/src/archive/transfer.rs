use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::future::Future;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use uuid::Uuid;

use crate::archive::crypto::{
    check_verifier, decrypt_reader_to_writer, default_kdf_params, derive_key,
    encrypt_reader_to_writer, new_kdf_params, verifier_for,
};
use crate::archive::jobs::JobContext;
use crate::archive::profile_data::{
    sanitize_imported_profile, sanitize_local_state, should_include_profile_entry, ProfileDataMode,
};
use crate::archive::zip_parallel::{
    collect_directory_entries, extract_zip_entry_to_writer, read_zip_entry_bytes, read_zip_safe,
    write_zip_parallel, ZipEntrySource, ZipLimits,
};
use crate::constants::{APP_NAME, APP_VERSION, DEFAULT_COLOR, FACET_EXTENSION_ID, LIMITS};
use crate::db::{NewProxy, ProxyEndpoint, Repositories};
use crate::error::{AppError, AppErrorPayload, AppResult, ErrorCode};
use crate::logger::Logger;
use crate::models::common::BrowserKind;
use crate::models::cookies::BrowserCookie;
use crate::models::group_tag::{Group, Tag};
use crate::models::profile::{NewProfile, Profile};
use crate::models::transfer::{
    EncryptedManifest, ExportOptions, KdfParams, PackageAppInfo, PackageExtensionEntry,
    PackageManifest, PackageProfile, PackageProfileEntry, PackageProxy, TransferExportInput,
    TransferExportResult, TransferFailedItem, TransferImportInput, TransferImportResult,
    TransferPreview, TransferPreviewExtension, TransferPreviewProfile, TransferPreviewProxy,
    PACKAGE_FORMAT,
};
use crate::paths::AppPaths;

const TOKEN_TTL_MS: i64 = 30 * 60 * 1000;
const MANIFEST_NAME: &str = "facet-export.json";
const MANIFEST_MAX_BYTES: usize = 1024 * 1024;

/// Abstract runtime hook for stopping running profiles and extracting live cookies via CDP
/// without creating a circular dependency on `browser/`.
pub trait TransferRuntimeHook: Send + Sync {
    fn is_active(&self, profile_id: &str) -> bool;

    fn stop_for_export<'a>(
        &'a self,
        profile_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = AppResult<bool>> + Send + 'a>> {
        let was_active = self.is_active(profile_id);
        Box::pin(async move { Ok(was_active) })
    }

    fn read_cookies<'a>(
        &'a self,
        _profile_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = AppResult<Vec<BrowserCookie>>> + Send + 'a>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn engine_product(&self) -> Option<String> {
        None
    }
}

/// Abstract extension store hook for resolving extension directories and installing imported extensions.
pub trait TransferExtensionHook: Send + Sync {
    fn extension_dir(&self, id: &str, dir_name: &str) -> PathBuf;

    fn import_folder<'a>(
        &'a self,
        _dir: &'a Path,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Debug, Default)]
pub struct NoopTransferRuntimeHook;

impl TransferRuntimeHook for NoopTransferRuntimeHook {
    fn is_active(&self, _profile_id: &str) -> bool {
        false
    }
}

pub struct DefaultTransferExtensionHook {
    extensions_dir: PathBuf,
}

impl DefaultTransferExtensionHook {
    pub fn new(extensions_dir: PathBuf) -> Self {
        Self { extensions_dir }
    }
}

impl TransferExtensionHook for DefaultTransferExtensionHook {
    fn extension_dir(&self, id: &str, dir_name: &str) -> PathBuf {
        self.extensions_dir.join(id).join(dir_name)
    }
}

#[derive(Clone)]
pub struct TransferDeps {
    pub paths: AppPaths,
    pub repos: Arc<Repositories>,
    pub profiles_root: Arc<dyn Fn() -> PathBuf + Send + Sync>,
    pub runtime: Arc<dyn TransferRuntimeHook>,
    pub extensions: Arc<dyn TransferExtensionHook>,
    pub app_version: String,
    pub logger: Logger,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// Optional KDF override (useful for fast deterministic tests).
    pub kdf_override: Option<(u32, u32, u32)>,
}

impl TransferDeps {
    pub fn with_defaults(paths: AppPaths, repos: Arc<Repositories>, logger: Logger) -> Self {
        let default_root = paths.profiles_dir.clone();
        let repos_for_root = repos.clone();
        let exts_dir = paths.extensions_dir.clone();
        Self {
            paths,
            repos,
            profiles_root: Arc::new(move || {
                repos_for_root
                    .settings
                    .load()
                    .ok()
                    .map(|s| s.profiles_root)
                    .filter(|r| !r.trim().is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| default_root.clone())
            }),
            runtime: Arc::new(NoopTransferRuntimeHook),
            extensions: Arc::new(DefaultTransferExtensionHook::new(exts_dir)),
            app_version: APP_VERSION.to_string(),
            logger,
            now: Arc::new(|| Utc::now().timestamp_millis()),
            kdf_override: None,
        }
    }
}

fn transfer_invalid(msg: impl Into<String>, reason: &str) -> AppError {
    AppError::with_details(
        ErrorCode::TransferInvalid,
        msg,
        serde_json::json!({ "reason": reason }),
    )
}

fn build_package_profile(
    profile: &Profile,
    repos: &Repositories,
    options: &ExportOptions,
) -> AppResult<PackageProfile> {
    let proxy = if options.proxy {
        if let Some(proxy_id) = &profile.proxy_id {
            if let Some(summary) = repos.proxies.get(proxy_id)? {
                let secrets = if options.proxy_secrets {
                    repos.proxies.secrets(proxy_id)?
                } else {
                    None
                };
                Some(PackageProxy {
                    proxy_type: summary.proxy_type,
                    host: summary.host,
                    port: summary.port,
                    username: summary.username,
                    name: summary.name,
                    password: secrets.as_ref().and_then(|s| s.password.clone()),
                    change_ip_url: secrets.and_then(|s| s.change_ip_url),
                })
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let group = match &profile.group_id {
        Some(gid) => repos.groups.get(gid)?.map(|g| g.name),
        None => None,
    };

    let mut tags = Vec::new();
    for tid in &profile.tag_ids {
        if let Some(tag) = repos.tags.get(tid)? {
            tags.push(tag.name);
        }
    }

    let last_urls = repos.sessions.get_urls(&profile.id)?;

    Ok(PackageProfile {
        name: profile.name.clone(),
        notes: profile.notes.clone(),
        color: profile.color.clone(),
        browser: Some(profile.browser),
        os: profile.os,
        fingerprint: profile.fingerprint.clone(),
        launch_options: profile.launch_options.clone(),
        last_urls,
        group,
        tags,
        extension_ids: profile.extension_ids.clone(),
        proxy,
    })
}

fn major_of_engine(product: Option<&str>) -> Option<u32> {
    let text = product?;
    for marker in ["Chrome/", "Chromium/"] {
        if let Some(pos) = text.find(marker) {
            let digits: String = text[pos + marker.len()..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(major) = digits.parse::<u32>() {
                return Some(major);
            }
        }
    }
    None
}

fn is_web_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// Validates Chromium cookie constraints matching `src/shared/cookies/formats.ts`.
pub fn is_valid_cookie(cookie: &BrowserCookie) -> bool {
    let has_ctrl = |s: &str| s.bytes().any(|b| b < 0x20 || b == 0x7f);
    if has_ctrl(&cookie.name)
        || cookie.name.contains(';')
        || cookie.name.contains('=')
        || (cookie.name.is_empty() && cookie.value.is_empty())
    {
        return false;
    }
    if has_ctrl(&cookie.value) || cookie.value.contains(';') {
        return false;
    }
    if cookie.name.len() + cookie.value.len() > LIMITS.cookie_max_bytes {
        return false;
    }
    let host = cookie.domain.strip_prefix('.').unwrap_or(&cookie.domain);
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if !cookie.path.starts_with('/')
        || has_ctrl(&cookie.path)
        || cookie.path.contains(';')
        || cookie.path.len() > LIMITS.cookie_path_max
    {
        return false;
    }
    let lower = cookie.name.to_ascii_lowercase();
    if lower.starts_with("__secure-") && !cookie.secure {
        return false;
    }
    if lower.starts_with("__host-")
        && (!cookie.secure || cookie.domain.starts_with('.') || cookie.path != "/")
    {
        return false;
    }
    if matches!(cookie.same_site, Some(crate::models::cookies::CookieSameSite::None))
        && !cookie.secure
    {
        return false;
    }
    if let Some(part) = &cookie.partition_key {
        let site_lower = part.top_level_site.to_ascii_lowercase();
        if !(site_lower.starts_with("https://") || site_lower.starts_with("http://"))
            || !cookie.secure
        {
            return false;
        }
    }
    true
}

struct OpenPackage {
    token: String,
    file: PathBuf,
    file_name: String,
    opened_at: i64,
    header: Option<EncryptedManifest>,
    content_file: Option<PathBuf>,
    manifest: Option<PackageManifest>,
    profiles: HashMap<String, PackageProfile>,
}

struct TempPathGuard(Option<PathBuf>);

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = fs::remove_file(p);
        }
    }
}

pub struct TransferService {
    deps: TransferDeps,
    open: Mutex<HashMap<String, OpenPackage>>,
}

impl TransferService {
    pub fn new(deps: TransferDeps) -> Self {
        Self {
            deps,
            open: Mutex::new(HashMap::new()),
        }
    }

    /// Exports selected profiles into a `.zip` package (plain or `FACETENC1`-encrypted).
    pub async fn export(
        &self,
        input: &TransferExportInput,
        dest_file: &Path,
        job: &JobContext,
    ) -> AppResult<TransferExportResult> {
        if input.options.proxy_secrets
            && (!input.options.proxy || input.options.password.is_none())
        {
            return Err(AppError::new(
                ErrorCode::ValidationError,
                "Segredos de proxy exigem proxy habilitado e senha no pacote",
            ));
        }
        if let Some(pw) = &input.options.password {
            let len = pw.chars().count();
            if len < LIMITS.transfer_password_min || len > LIMITS.transfer_password_max {
                return Err(AppError::new(
                    ErrorCode::ValidationError,
                    "Tamanho de senha inválido para o pacote",
                ));
            }
        }

        let fetched = self.deps.repos.profiles.get_many(&input.ids)?;
        let profiles: Vec<Profile> = fetched
            .into_iter()
            .filter(|p| p.deleted_at.is_none())
            .collect();
        if profiles.is_empty() {
            return Err(AppError::not_found("Nenhum perfil para exportar"));
        }

        fs::create_dir_all(&self.deps.paths.temp_dir)?;
        let encrypted = input.options.password.is_some();
        let temp_content = if encrypted {
            Some(
                self.deps
                    .paths
                    .temp_dir
                    .join(format!("{}.zip", Uuid::new_v4())),
            )
        } else {
            None
        };
        let mut temp_guard = TempPathGuard(temp_content.clone());
        let content_target = temp_content.as_deref().unwrap_or(dest_file);

        let profiles_root = (self.deps.profiles_root)();
        let mut entries: Vec<ZipEntrySource> = Vec::new();
        let mut manifest_profiles = Vec::with_capacity(profiles.len());
        let mut cookies_total = 0usize;
        let mut stopped = 0usize;
        let mut extension_ids_seen = HashSet::new();
        let mut extension_ids_ordered = Vec::new();

        for (index, profile) in profiles.iter().enumerate() {
            job.check_cancelled()?;
            job.progress("profiles", index, profiles.len(), Some(&profile.name));

            let cookies = if input.options.cookies {
                let live = self.deps.runtime.read_cookies(&profile.id).await?;
                if live.is_empty() {
                    self.deps
                        .repos
                        .pending_cookies
                        .get(&profile.id)?
                        .unwrap_or_default()
                } else {
                    live
                }
            } else {
                Vec::new()
            };

            if self.deps.runtime.stop_for_export(&profile.id).await? {
                stopped += 1;
            }

            let key = format!("p{}", index + 1);
            let prefix = format!("profiles/{key}");
            let mut data_bytes = 0u64;
            let mut has_data = false;

            let profile_dir = profiles_root.join(&profile.id);
            if input.options.browser_data && profile_dir.exists() {
                has_data = true;
                let (dir_entries, bytes) = collect_directory_entries(
                    &profile_dir,
                    &format!("{prefix}/data"),
                    |segs, is_dir| {
                        !(segs.len() == 1 && segs[0].eq_ignore_ascii_case("Local State"))
                            && should_include_profile_entry(segs, is_dir, ProfileDataMode::Portable)
                    },
                )?;
                data_bytes += bytes;
                entries.extend(dir_entries);

                let local_state = profile_dir.join("Local State");
                if local_state.exists() {
                    if let Some(clean) = sanitize_local_state(&fs::read(&local_state)?) {
                        data_bytes += clean.len() as u64;
                        entries.push(ZipEntrySource::Bytes {
                            zip_path: format!("{prefix}/data/Local State"),
                            data: clean,
                            compress: true,
                        });
                    }
                }
            }

            let pkg_profile = build_package_profile(profile, &self.deps.repos, &input.options)?;
            entries.push(ZipEntrySource::Bytes {
                zip_path: format!("{prefix}/profile.json"),
                data: serde_json::to_vec_pretty(&pkg_profile)?,
                compress: true,
            });
            if input.options.cookies {
                entries.push(ZipEntrySource::Bytes {
                    zip_path: format!("{prefix}/cookies.json"),
                    data: serde_json::to_vec(&cookies)?,
                    compress: true,
                });
            }

            cookies_total += cookies.len();
            manifest_profiles.push(PackageProfileEntry {
                key,
                name: profile.name.clone(),
                os: profile.os,
                data: has_data,
                data_bytes,
                cookies: cookies.len(),
            });

            for eid in &profile.extension_ids {
                if extension_ids_seen.insert(eid.clone()) {
                    extension_ids_ordered.push(eid.clone());
                }
            }
        }

        let mut manifest_extensions = Vec::new();
        if input.options.extensions {
            job.progress("extensions", profiles.len(), profiles.len(), None);
            for eid in extension_ids_ordered {
                if eid == FACET_EXTENSION_ID {
                    continue;
                }
                let Some(row) = self.deps.repos.extensions.row(&eid)? else {
                    continue;
                };
                let ext_dir = self
                    .deps
                    .extensions
                    .extension_dir(&row.package.id, &row.package.dir_name);
                if !ext_dir.exists() {
                    continue;
                }
                let (ext_entries, _) =
                    collect_directory_entries(&ext_dir, &format!("extensions/{}", row.package.id), |_, _| true)?;
                entries.extend(ext_entries);
                manifest_extensions.push(PackageExtensionEntry {
                    id: row.package.id,
                    name: row.package.name,
                    version: row.package.version,
                });
            }
        }

        let now = (self.deps.now)();
        let manifest = PackageManifest {
            format: PACKAGE_FORMAT,
            kind: "facet-profiles".to_string(),
            app: PackageAppInfo {
                name: APP_NAME.to_string(),
                version: self.deps.app_version.clone(),
            },
            created_at: now,
            engine: self.deps.runtime.engine_product(),
            profiles: manifest_profiles,
            extensions: manifest_extensions,
        };
        entries.push(ZipEntrySource::Bytes {
            zip_path: MANIFEST_NAME.to_string(),
            data: serde_json::to_vec_pretty(&manifest)?,
            compress: true,
        });

        job.progress("finishing", profiles.len(), profiles.len(), None);
        let mut final_bytes = write_zip_parallel(content_target, &entries, || job.check_cancelled())?;

        if let Some(password) = &input.options.password {
            job.progress("encrypting", profiles.len(), profiles.len(), None);
            let kdf: KdfParams = match self.deps.kdf_override {
                Some((n, r, p)) => new_kdf_params(n, r, p),
                None => default_kdf_params(),
            };
            let key = derive_key(password, &kdf)?;
            let enc_header = EncryptedManifest {
                format: PACKAGE_FORMAT,
                kind: "facet-profiles-encrypted".to_string(),
                app: PackageAppInfo {
                    name: APP_NAME.to_string(),
                    version: self.deps.app_version.clone(),
                },
                created_at: now,
                kdf,
                verifier: verifier_for(&key),
            };

            let enc_payload_path = self
                .deps
                .paths
                .temp_dir
                .join(format!("{}.bin", Uuid::new_v4()));
            let _enc_guard = TempPathGuard(Some(enc_payload_path.clone()));
            {
                let mut src = BufReader::new(File::open(content_target)?);
                let mut dst = BufWriter::new(File::create(&enc_payload_path)?);
                encrypt_reader_to_writer(&key, &mut src, &mut dst)?;
            }

            let outer_entries = vec![
                ZipEntrySource::Bytes {
                    zip_path: MANIFEST_NAME.to_string(),
                    data: serde_json::to_vec_pretty(&enc_header)?,
                    compress: true,
                },
                ZipEntrySource::File {
                    zip_path: "payload.bin".to_string(),
                    disk_path: enc_payload_path.clone(),
                    size: fs::metadata(&enc_payload_path)?.len(),
                    compress: false,
                },
            ];
            final_bytes = write_zip_parallel(dest_file, &outer_entries, || job.check_cancelled())?;
        }

        // Clean up temporary zip explicitly (guard also cleans on early return).
        if let Some(p) = temp_guard.0.take() {
            let _ = fs::remove_file(p);
        }

        Ok(TransferExportResult {
            file: dest_file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned()),
            profiles: profiles.len(),
            bytes: final_bytes,
            cookies: cookies_total,
            stopped,
        })
    }

    pub fn pick_import(&self, file: &Path) -> AppResult<TransferPreview> {
        self.expire();
        let (header, mut manifest, mut profiles) = read_outer_manifest(file)?;
        if header.is_none() {
            let content = inspect_content_zip(file)?;
            manifest = Some(content.0);
            profiles = content.1;
        }
        let token = Uuid::new_v4().to_string();
        let file_name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "package.zip".to_string());

        let pkg = OpenPackage {
            token: token.clone(),
            file: file.to_path_buf(),
            file_name,
            opened_at: (self.deps.now)(),
            content_file: if header.is_some() {
                None
            } else {
                Some(file.to_path_buf())
            },
            header,
            manifest,
            profiles,
        };
        let preview = self.build_preview(&pkg)?;
        self.open.lock().unwrap().insert(token, pkg);
        Ok(preview)
    }

    /// Verifies `password` via HMAC-SHA256 before decrypting `payload.bin`, then inspects contents.
    pub fn unlock(&self, token: &str, password: &str) -> AppResult<TransferPreview> {
        let (file, header) = {
            let guard = self.open.lock().unwrap();
            let pkg = guard.get(token).ok_or_else(|| {
                AppError::not_found("O pacote não está mais aberto; escolha o arquivo de novo")
            })?;
            if pkg.content_file.is_some() {
                return self.build_preview(pkg);
            }
            let header = pkg.header.clone().ok_or_else(|| {
                transfer_invalid("Manifesto cifrado ausente", "package")
            })?;
            (pkg.file.clone(), header)
        };

        let key = derive_key(password, &header.kdf)?;
        if !check_verifier(&key, &header.verifier) {
            return Err(AppError::new(
                ErrorCode::TransferPassword,
                "Senha incorreta",
            ));
        }

        fs::create_dir_all(&self.deps.paths.temp_dir)?;
        let decrypted_zip = self
            .deps
            .paths
            .temp_dir
            .join(format!("{token}.zip"));
        decrypt_payload_from_zip(&file, &key, &decrypted_zip)?;

        let (manifest, profiles) = match inspect_content_zip(&decrypted_zip) {
            Ok(v) => v,
            Err(err) => {
                let _ = fs::remove_file(&decrypted_zip);
                return Err(err);
            }
        };

        let mut guard = self.open.lock().unwrap();
        let pkg = guard.get_mut(token).ok_or_else(|| {
            let _ = fs::remove_file(&decrypted_zip);
            AppError::not_found("O pacote não está mais aberto; escolha o arquivo de novo")
        })?;
        pkg.content_file = Some(decrypted_zip);
        pkg.manifest = Some(manifest);
        pkg.profiles = profiles;
        self.build_preview(pkg)
    }

    pub async fn import(
        &self,
        input: &TransferImportInput,
        job: &JobContext,
    ) -> AppResult<TransferImportResult> {
        let (content_file, manifest, profiles_map) = {
            let guard = self.open.lock().unwrap();
            let pkg = guard.get(&input.token).ok_or_else(|| {
                AppError::not_found("O pacote não está mais aberto; escolha o arquivo de novo")
            })?;
            let (Some(cf), Some(man)) = (&pkg.content_file, &pkg.manifest) else {
                return Err(AppError::new(
                    ErrorCode::TransferPassword,
                    "Pacote protegido: informe a senha antes de importar",
                ));
            };
            (cf.clone(), man.clone(), pkg.profiles.clone())
        };

        let selected: Vec<PackageProfileEntry> = manifest
            .profiles
            .into_iter()
            .filter(|e| input.keys.iter().any(|k| k == &e.key))
            .collect();
        if selected.is_empty() {
            return Err(AppError::not_found(
                "Nenhum perfil do pacote foi escolhido",
            ));
        }

        let res = self
            .execute_import(&input.token, &content_file, &selected, &profiles_map, job)
            .await;
        self.discard(&input.token);
        res
    }

    async fn execute_import(
        &self,
        token: &str,
        content_file: &Path,
        selected: &[PackageProfileEntry],
        profiles_map: &HashMap<String, PackageProfile>,
        job: &JobContext,
    ) -> AppResult<TransferImportResult> {
        let profiles_root = (self.deps.profiles_root)();
        let staging = profiles_root.join(".import-staging").join(token);
        let ext_staging = self.deps.paths.temp_dir.join(token).join("extensions");
        fs::create_dir_all(&staging)?;

        let library: HashSet<String> = self
            .deps
            .repos
            .extensions
            .list()?
            .into_iter()
            .map(|e| e.id)
            .collect();
        let wanted_keys: HashSet<&str> = selected.iter().map(|e| e.key.as_str()).collect();
        let needed_exts: HashSet<String> = selected
            .iter()
            .filter_map(|e| profiles_map.get(&e.key))
            .flat_map(|p| p.extension_ids.iter().cloned())
            .filter(|id| !library.contains(id))
            .collect();

        let total_data_bytes: u64 = selected.iter().map(|e| e.data_bytes).sum();
        let mut extracted_bytes = 0u64;
        let mut budget = 0u64;
        let mut cookies_map: HashMap<String, Vec<BrowserCookie>> = HashMap::new();
        let mut ext_dirs_to_install: HashSet<String> = HashSet::new();

        {
            let file = File::open(content_file)?;
            let (mut archive, entries) = read_zip_safe(
                BufReader::new(file),
                ZipLimits::default(),
                ErrorCode::TransferInvalid,
            )?;

            for meta in &entries {
                job.check_cancelled()?;
                if meta.is_dir {
                    continue;
                }
                let segs = &meta.segments;
                if segs.len() >= 3 && segs[0] == "profiles" && wanted_keys.contains(segs[1].as_str())
                {
                    let key = &segs[1];
                    let kind = &segs[2];
                    if kind == "data" && segs.len() > 3 {
                        let mut dest = staging.join(key);
                        for s in &segs[3..] {
                            dest.push(s);
                        }
                        if let Some(parent) = dest.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        let mut out = File::options().write(true).create_new(true).open(&dest)?;
                        let n = extract_zip_entry_to_writer(
                            &mut archive,
                            meta,
                            &mut out,
                            &mut budget,
                            LIMITS.transfer_max_bytes,
                            ErrorCode::TransferInvalid,
                        )?;
                        extracted_bytes += n;
                        job.progress(
                            "extracting",
                            extracted_bytes.min(total_data_bytes) as usize,
                            total_data_bytes as usize,
                            None,
                        );
                    } else if kind == "cookies.json" && segs.len() == 3 {
                        let raw = read_zip_entry_bytes(
                            &mut archive,
                            meta,
                            LIMITS.transfer_json_max_bytes,
                            ErrorCode::TransferInvalid,
                        )?;
                        let parsed: Vec<BrowserCookie> = serde_json::from_slice(&raw)
                            .map_err(|_| transfer_invalid("cookies.json inválido", "package"))?;
                        if parsed.len() > LIMITS.cookies_import_max {
                            return Err(transfer_invalid("cookies.json excede o limite", "tooLarge"));
                        }
                        let valid: Vec<BrowserCookie> =
                            parsed.into_iter().filter(is_valid_cookie).collect();
                        cookies_map.insert(key.clone(), valid);
                    }
                } else if segs.len() >= 3
                    && segs[0] == "extensions"
                    && needed_exts.contains(&segs[1])
                {
                    let ext_id = &segs[1];
                    let mut dest = ext_staging.join(ext_id);
                    for s in &segs[2..] {
                        dest.push(s);
                    }
                    if let Some(parent) = dest.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    let mut out = File::options().write(true).create_new(true).open(&dest)?;
                    extract_zip_entry_to_writer(
                        &mut archive,
                        meta,
                        &mut out,
                        &mut budget,
                        LIMITS.transfer_max_bytes,
                        ErrorCode::TransferInvalid,
                    )?;
                    ext_dirs_to_install.insert(ext_id.clone());
                }
            }
        }

        let mut extensions_installed = 0usize;
        for ext_id in ext_dirs_to_install {
            let dir = ext_staging.join(&ext_id);
            match self.deps.extensions.import_folder(&dir).await {
                Ok(()) => extensions_installed += 1,
                Err(err) => {
                    self.deps.logger.warn(format!(
                        "Extensão do pacote ({ext_id}) não pôde ser instalada: {}",
                        err.message
                    ));
                }
            }
        }

        let available_exts: HashSet<String> = self
            .deps
            .repos
            .extensions
            .list()?
            .into_iter()
            .map(|e| e.id)
            .collect();

        let mut result = TransferImportResult {
            created_ids: Vec::new(),
            proxies_created: 0,
            groups_created: 0,
            tags_created: 0,
            extensions_installed,
            cookies: 0,
            failed: Vec::new(),
        };

        let now = (self.deps.now)();
        for (idx, entry) in selected.iter().enumerate() {
            job.check_cancelled()?;
            job.progress("profiles", idx, selected.len(), Some(&entry.name));

            let Some(data) = profiles_map.get(&entry.key) else {
                continue;
            };

            let mut created_id: Option<String> = None;
            let per_profile: AppResult<()> = (|| {
                let group_id = match &data.group {
                    Some(gname) => Some(resolve_or_create_group(
                        &self.deps.repos,
                        gname,
                        now,
                        &mut result.groups_created,
                    )?),
                    None => None,
                };

                let mut tag_ids = Vec::new();
                let mut seen_tags = HashSet::new();
                for tname in &data.tags {
                    let tid = resolve_or_create_tag(
                        &self.deps.repos,
                        tname,
                        now,
                        &mut result.tags_created,
                    )?;
                    if seen_tags.insert(tid.clone()) {
                        tag_ids.push(tid);
                    }
                }

                let proxy_id = match &data.proxy {
                    Some(proxy) => Some(resolve_or_create_proxy(
                        &self.deps.repos,
                        proxy,
                        now,
                        &mut result.proxies_created,
                    )?),
                    None => None,
                };

                let filtered_exts: Vec<String> = data
                    .extension_ids
                    .iter()
                    .filter(|id| available_exts.contains(*id))
                    .cloned()
                    .collect();

                let new_id = Uuid::new_v4().to_string();
                let inserted = self.deps.repos.profiles.insert_many(&[NewProfile {
                    id: new_id.clone(),
                    name: data.name.clone(),
                    group_id,
                    proxy_id,
                    tag_ids,
                    extension_ids: filtered_exts,
                    color: data.color.clone(),
                    notes: data.notes.clone(),
                    browser: BrowserKind::Ungoogled,
                    os: data.os,
                    user_agent: data.fingerprint.user_agent.clone(),
                    fingerprint: data.fingerprint.clone(),
                    launch_options: data.launch_options.clone(),
                    last_opened_at: None,
                    last_closed_at: None,
                    open_count: 0,
                    deleted_at: None,
                    created_at: now,
                    updated_at: now,
                }])?;
                let profile = inserted
                    .into_iter()
                    .next()
                    .ok_or_else(|| AppError::internal("Falha ao inserir perfil importado"))?;
                created_id = Some(profile.id.clone());

                let urls: Vec<String> = data
                    .last_urls
                    .iter()
                    .filter(|u| is_web_url(u))
                    .take(100)
                    .cloned()
                    .collect();
                if !urls.is_empty() {
                    self.deps.repos.sessions.save_urls(&profile.id, &urls)?;
                }

                let staged_data = staging.join(&entry.key);
                if staged_data.exists() {
                    sanitize_imported_profile(&staged_data)?;
                    let dest_dir = profiles_root.join(&profile.id);
                    if dest_dir.exists() {
                        return Err(AppError::io("A pasta do perfil já existe"));
                    }
                    fs::create_dir_all(&profiles_root)?;
                    fs::rename(&staged_data, &dest_dir)?;
                }

                if let Some(cookies) = cookies_map.get(&entry.key) {
                    if !cookies.is_empty() {
                        self.deps
                            .repos
                            .pending_cookies
                            .add(&profile.id, cookies, now)?;
                        result.cookies += cookies.len();
                    }
                }

                result.created_ids.push(profile.id);
                Ok(())
            })();

            if let Err(err) = per_profile {
                if let Some(id) = created_id {
                    let _ = fs::remove_dir_all(profiles_root.join(&id));
                    let _ = self.deps.repos.profiles.delete_many(&[id]);
                }
                result.failed.push(TransferFailedItem {
                    name: entry.name.clone(),
                    error: AppErrorPayload {
                        code: err.code,
                        message: err.message,
                        details: err.details,
                    },
                });
            }
        }

        job.progress("profiles", selected.len(), selected.len(), None);
        Ok(result)
    }

    pub fn discard(&self, token: &str) {
        let removed = self.open.lock().unwrap().remove(token);
        if let Some(pkg) = removed {
            if pkg.header.is_some() {
                if let Some(cf) = pkg.content_file {
                    let _ = fs::remove_file(cf);
                }
            }
        }
        let temp_token_dir = self.deps.paths.temp_dir.join(token);
        if temp_token_dir.exists() {
            let _ = fs::remove_dir_all(temp_token_dir);
        }
        let profiles_root = (self.deps.profiles_root)();
        let import_staging = profiles_root.join(".import-staging").join(token);
        if import_staging.exists() {
            let _ = fs::remove_dir_all(import_staging);
        }
    }

    pub fn close(&self) {
        let tokens: Vec<String> = self.open.lock().unwrap().keys().cloned().collect();
        for token in tokens {
            self.discard(&token);
        }
    }

    fn expire(&self) {
        let now = (self.deps.now)();
        let expired: Vec<String> = self
            .open
            .lock()
            .unwrap()
            .values()
            .filter(|p| now - p.opened_at > TOKEN_TTL_MS)
            .map(|p| p.token.clone())
            .collect();
        for token in expired {
            self.discard(&token);
        }
    }

    fn build_preview(&self, pkg: &OpenPackage) -> AppResult<TransferPreview> {
        let local_major = major_of_engine(self.deps.runtime.engine_product().as_deref());
        let remote_major = pkg
            .manifest
            .as_ref()
            .and_then(|m| major_of_engine(m.engine.as_deref()));

        let library: HashSet<String> = self
            .deps
            .repos
            .extensions
            .list()?
            .into_iter()
            .map(|e| e.id)
            .collect();
        let included: HashSet<String> = pkg
            .manifest
            .as_ref()
            .map(|m| m.extensions.iter().map(|e| e.id.clone()).collect())
            .unwrap_or_default();

        let profiles = pkg
            .manifest
            .as_ref()
            .map(|m| {
                m.profiles
                    .iter()
                    .filter_map(|entry| {
                        let p = pkg.profiles.get(&entry.key)?;
                        Some(TransferPreviewProfile {
                            key: entry.key.clone(),
                            name: p.name.clone(),
                            os: p.os,
                            data: entry.data,
                            data_bytes: entry.data_bytes,
                            cookies: entry.cookies,
                            group: p.group.clone(),
                            tags: p.tags.clone(),
                            proxy: p.proxy.as_ref().map(|pr| TransferPreviewProxy {
                                proxy_type: pr.proxy_type,
                                host: pr.host.clone(),
                                port: pr.port,
                                has_password: pr.password.as_ref().is_some_and(|s| !s.is_empty()),
                            }),
                            extension_ids: p.extension_ids.clone(),
                            extensions_missing: p
                                .extension_ids
                                .iter()
                                .filter(|id| !library.contains(*id) && !included.contains(*id))
                                .cloned()
                                .collect(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let extensions = pkg
            .manifest
            .as_ref()
            .map(|m| {
                m.extensions
                    .iter()
                    .map(|e| TransferPreviewExtension {
                        id: e.id.clone(),
                        name: e.name.clone(),
                        version: e.version.clone(),
                        in_library: library.contains(&e.id),
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(TransferPreview {
            token: pkg.token.clone(),
            file_name: pkg.file_name.clone(),
            encrypted: pkg.header.is_some(),
            locked: pkg.manifest.is_none(),
            created_at: pkg
                .manifest
                .as_ref()
                .map(|m| m.created_at)
                .or_else(|| pkg.header.as_ref().map(|h| h.created_at))
                .unwrap_or(0),
            app_version: pkg
                .manifest
                .as_ref()
                .map(|m| m.app.version.clone())
                .or_else(|| pkg.header.as_ref().map(|h| h.app.version.clone()))
                .unwrap_or_default(),
            engine: pkg.manifest.as_ref().and_then(|m| m.engine.clone()),
            engine_newer: matches!((local_major, remote_major), (Some(l), Some(r)) if r > l),
            profiles,
            extensions,
        })
    }
}

pub(crate) fn resolve_or_create_group(
    repos: &Repositories,
    name: &str,
    now: i64,
    created_counter: &mut usize,
) -> AppResult<String> {
    if let Some(existing) = repos.groups.find_by_name(name)? {
        return Ok(existing.id);
    }
    let group = Group {
        id: Uuid::new_v4().to_string(),
        name: name.trim().to_string(),
        color: DEFAULT_COLOR.to_string(),
        sort_order: 0,
        created_at: now,
        updated_at: now,
    };
    repos.groups.insert(&group)?;
    *created_counter += 1;
    Ok(group.id)
}

pub(crate) fn resolve_or_create_tag(
    repos: &Repositories,
    name: &str,
    now: i64,
    created_counter: &mut usize,
) -> AppResult<String> {
    if let Some(existing) = repos.tags.find_by_name(name)? {
        return Ok(existing.id);
    }
    let tag = Tag {
        id: Uuid::new_v4().to_string(),
        name: name.trim().to_string(),
        color: DEFAULT_COLOR.to_string(),
        created_at: now,
    };
    repos.tags.insert(&tag)?;
    *created_counter += 1;
    Ok(tag.id)
}

pub(crate) fn resolve_or_create_proxy(
    repos: &Repositories,
    proxy: &PackageProxy,
    now: i64,
    created_counter: &mut usize,
) -> AppResult<String> {
    if let Some(existing) = repos.proxies.find_by_endpoint(&ProxyEndpoint {
        proxy_type: proxy.proxy_type,
        host: proxy.host.to_lowercase(),
        port: proxy.port,
        username: proxy.username.clone(),
    })? {
        return Ok(existing.id);
    }
    let new_id = Uuid::new_v4().to_string();
    repos.proxies.insert_many(&[NewProxy {
        id: new_id.clone(),
        name: proxy.name.clone().filter(|s| !s.trim().is_empty()),
        proxy_type: proxy.proxy_type,
        host: proxy.host.clone(),
        port: proxy.port,
        username: proxy.username.clone(),
        password: proxy.password.clone().filter(|s| !s.is_empty()),
        change_ip_url: proxy.change_ip_url.clone().filter(|s| !s.is_empty()),
        notes: String::new(),
        created_at: now,
        updated_at: now,
    }])?;
    *created_counter += 1;
    Ok(new_id)
}

fn read_outer_manifest(
    file: &Path,
) -> AppResult<(
    Option<EncryptedManifest>,
    Option<PackageManifest>,
    HashMap<String, PackageProfile>,
)> {
    let reader = File::open(file)
        .map_err(|e| transfer_invalid(format!("O arquivo não é um ZIP válido: {e}"), "package"))?;
    let (mut archive, entries) = read_zip_safe(
        BufReader::new(reader),
        ZipLimits::default(),
        ErrorCode::TransferInvalid,
    )?;

    let manifest_meta = entries
        .iter()
        .find(|m| !m.is_dir && m.segments.len() == 1 && m.segments[0] == MANIFEST_NAME)
        .ok_or_else(|| transfer_invalid("Este ZIP não é um pacote de perfis do Facet", "notPackage"))?;

    let raw = read_zip_entry_bytes(
        &mut archive,
        manifest_meta,
        MANIFEST_MAX_BYTES,
        ErrorCode::TransferInvalid,
    )?;
    let val: serde_json::Value = serde_json::from_slice(&raw)
        .map_err(|_| transfer_invalid("Manifesto inválido", "package"))?;
    let kind = val.get("kind").and_then(|k| k.as_str()).unwrap_or("");
    if kind == "facet-profiles-encrypted" {
        let header: EncryptedManifest = serde_json::from_value(val)
            .map_err(|_| transfer_invalid("Manifesto cifrado inválido", "package"))?;
        if header.format != PACKAGE_FORMAT {
            return Err(transfer_invalid("Formato de pacote não suportado", "package"));
        }
        Ok((Some(header), None, HashMap::new()))
    } else if kind == "facet-profiles" {
        let manifest: PackageManifest = serde_json::from_value(val)
            .map_err(|_| transfer_invalid("Manifesto inválido", "package"))?;
        if manifest.format != PACKAGE_FORMAT {
            return Err(transfer_invalid("Formato de pacote não suportado", "package"));
        }
        Ok((None, Some(manifest), HashMap::new()))
    } else {
        Err(transfer_invalid(
            "Este ZIP não é um pacote de perfis do Facet",
            "notPackage",
        ))
    }
}

fn inspect_content_zip(
    file: &Path,
) -> AppResult<(PackageManifest, HashMap<String, PackageProfile>)> {
    let reader = File::open(file).map_err(|e| {
        transfer_invalid(format!("Conteúdo do pacote inválido: {e}"), "package")
    })?;
    let (mut archive, entries) = read_zip_safe(
        BufReader::new(reader),
        ZipLimits::default(),
        ErrorCode::TransferInvalid,
    )?;

    let mut manifest: Option<PackageManifest> = None;
    let mut profiles = HashMap::new();

    for meta in &entries {
        if meta.is_dir {
            continue;
        }
        if meta.segments.len() == 1 && meta.segments[0] == MANIFEST_NAME {
            let raw = read_zip_entry_bytes(
                &mut archive,
                meta,
                MANIFEST_MAX_BYTES,
                ErrorCode::TransferInvalid,
            )?;
            let parsed: PackageManifest = serde_json::from_slice(&raw)
                .map_err(|_| transfer_invalid("Manifesto inválido", "package"))?;
            manifest = Some(parsed);
        } else if meta.segments.len() == 3
            && meta.segments[0] == "profiles"
            && meta.segments[2] == "profile.json"
        {
            let raw = read_zip_entry_bytes(
                &mut archive,
                meta,
                LIMITS.transfer_json_max_bytes,
                ErrorCode::TransferInvalid,
            )?;
            let profile: PackageProfile = serde_json::from_slice(&raw)
                .map_err(|_| transfer_invalid("profile.json inválido", "package"))?;
            profiles.insert(meta.segments[1].clone(), profile);
        }
    }

    let manifest = manifest.ok_or_else(|| transfer_invalid("Pacote sem manifesto", "notPackage"))?;
    for entry in &manifest.profiles {
        if !profiles.contains_key(&entry.key) {
            return Err(transfer_invalid(
                format!("Pacote incompleto: falta o perfil {}", entry.name),
                "package",
            ));
        }
    }
    Ok((manifest, profiles))
}

fn decrypt_payload_from_zip(file: &Path, key: &[u8; 32], target: &Path) -> AppResult<()> {
    let reader = File::open(file)?;
    let (mut archive, entries) = read_zip_safe(
        BufReader::new(reader),
        ZipLimits {
            max_entries: 16,
            max_total_bytes: LIMITS.transfer_max_bytes,
        },
        ErrorCode::TransferInvalid,
    )?;

    let payload_meta = entries
        .iter()
        .find(|m| !m.is_dir && m.segments.len() == 1 && m.segments[0] == "payload.bin")
        .ok_or_else(|| transfer_invalid("Pacote protegido sem conteúdo", "package"))?;

    if payload_meta.uncompressed_size > LIMITS.transfer_max_bytes {
        return Err(transfer_invalid("Pacote grande demais", "tooLarge"));
    }

    let mut entry_reader = archive
        .by_index(payload_meta.index)
        .map_err(|e| transfer_invalid(format!("ZIP inválido: {e}"), "package"))?;

    let mut out = BufWriter::new(File::create(target)?);
    if let Err(err) = decrypt_reader_to_writer(key, &mut entry_reader, &mut out) {
        drop(out);
        let _ = fs::remove_file(target);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::models::common::OsName;
    use crate::models::cookies::CookieSameSite;
    use crate::models::fingerprint::{
        FingerprintConfig, FingerprintMode, GeoMode, GeolocationConfig, LanguagesConfig,
        NavigatorConfig, NoiseConfig, NoiseMode, ScreenConfig, TimezoneConfig, UaBrand,
        UaDataConfig, ValueMode, WebrtcConfig, WebrtcMode,
    };
    use crate::models::jobs::JobKind;
    use crate::models::profile::LaunchOptions;
    use crate::models::proxy::ProxyType;
    use crate::secrets::TestSecretBox;
    use tempfile::tempdir;

    fn sample_fp() -> FingerprintConfig {
        FingerprintConfig {
            version: 2,
            mode: FingerprintMode::Emulated,
            os: OsName::Windows,
            engine_major: 158,
            user_agent: "Mozilla/5.0".to_string(),
            ua_data: UaDataConfig {
                brands: vec![UaBrand {
                    brand: "Chromium".to_string(),
                    version: "158".to_string(),
                }],
                full_version_list: vec![],
                platform: "Windows".to_string(),
                platform_version: "10.0.0".to_string(),
                architecture: "x86".to_string(),
                bitness: "64".to_string(),
                model: String::new(),
                mobile: false,
                wow64: false,
            },
            navigator: NavigatorConfig {
                platform: "Win32".to_string(),
                hardware_concurrency: 8,
                device_memory: Some(8.0),
                max_touch_points: 0,
            },
            screen: ScreenConfig {
                width: 1920,
                height: 1080,
                avail_width: 1920,
                avail_height: 1040,
                color_depth: 24,
                pixel_ratio: 1.0,
            },
            device: None,
            languages: LanguagesConfig {
                mode: ValueMode::Auto,
                list: vec!["en-US".to_string()],
            },
            timezone: TimezoneConfig {
                mode: ValueMode::Auto,
                id: "UTC".to_string(),
            },
            geolocation: GeolocationConfig {
                mode: GeoMode::Auto,
                latitude: None,
                longitude: None,
                accuracy: 10.0,
            },
            webrtc: WebrtcConfig {
                mode: WebrtcMode::ProxyOnly,
            },
            noise: NoiseConfig {
                canvas: NoiseMode::Brave,
                webgl: NoiseMode::Brave,
                audio: NoiseMode::Brave,
            },
        }
    }

    #[tokio::test]
    async fn encrypted_transfer_export_unlock_import_roundtrip() {
        let src_root = tempdir().unwrap();
        let src_paths = AppPaths::from_user_data(src_root.path());
        src_paths.ensure_all_dirs().unwrap();
        let (src_db, _) = Database::open(&src_paths.database_file).unwrap();
        let src_repos = Arc::new(
            Repositories::new(src_db, Arc::new(TestSecretBox), None, None).unwrap(),
        );

        let group_id = Uuid::new_v4().to_string();
        src_repos
            .groups
            .insert(&Group {
                id: group_id.clone(),
                name: "Ads".to_string(),
                color: DEFAULT_COLOR.to_string(),
                sort_order: 0,
                created_at: 1000,
                updated_at: 1000,
            })
            .unwrap();
        let tag_id = Uuid::new_v4().to_string();
        src_repos
            .tags
            .insert(&Tag {
                id: tag_id.clone(),
                name: "VIP".to_string(),
                color: DEFAULT_COLOR.to_string(),
                created_at: 1000,
            })
            .unwrap();
        let proxy_id = Uuid::new_v4().to_string();
        src_repos
            .proxies
            .insert_many(&[NewProxy {
                id: proxy_id.clone(),
                name: Some("US".to_string()),
                proxy_type: ProxyType::Http,
                host: "127.0.0.1".to_string(),
                port: 8080,
                username: "user".to_string(),
                password: Some("pass123".to_string()),
                change_ip_url: None,
                notes: String::new(),
                created_at: 1000,
                updated_at: 1000,
            }])
            .unwrap();

        let pid = Uuid::new_v4().to_string();
        src_repos
            .profiles
            .insert_many(&[NewProfile {
                id: pid.clone(),
                name: "Export Me".to_string(),
                group_id: Some(group_id),
                proxy_id: Some(proxy_id),
                tag_ids: vec![tag_id],
                extension_ids: vec![],
                color: Some("#3B82F6".to_string()),
                notes: "notes".to_string(),
                browser: BrowserKind::Ungoogled,
                os: OsName::Windows,
                user_agent: "Mozilla/5.0".to_string(),
                fingerprint: sample_fp(),
                launch_options: LaunchOptions::default(),
                last_opened_at: None,
                last_closed_at: None,
                open_count: 0,
                deleted_at: None,
                created_at: 1000,
                updated_at: 1000,
            }])
            .unwrap();

        let pdir = src_paths.profiles_dir.join(&pid);
        fs::create_dir_all(pdir.join("Default/Network")).unwrap();
        fs::write(
            pdir.join("Local State"),
            r#"{"os_crypt":{"encrypted_key":"win-dpapi"},"profile":{"last_used":"Default"}}"#,
        )
        .unwrap();
        fs::write(pdir.join("Default/Network/Cookies"), b"dpapi-cookies").unwrap();
        fs::write(pdir.join("Default/Preferences"), br#"{"ok":1}"#).unwrap();

        src_repos
            .pending_cookies
            .add(
                &pid,
                &[BrowserCookie {
                    name: "sid".to_string(),
                    value: "abc".to_string(),
                    domain: ".example.com".to_string(),
                    path: "/".to_string(),
                    expires: None,
                    http_only: true,
                    secure: true,
                    same_site: Some(CookieSameSite::Lax),
                    partition_key: None,
                }],
                1000,
            )
            .unwrap();

        let mut src_deps = TransferDeps::with_defaults(src_paths.clone(), src_repos, Logger::silent());
        src_deps.kdf_override = Some((1024, 8, 1));
        let exporter = TransferService::new(src_deps);

        let pkg_file = src_root.path().join("bundle.zip");
        let export_res = exporter
            .export(
                &TransferExportInput {
                    job_id: "exp-1".to_string(),
                    ids: vec![pid],
                    options: ExportOptions {
                        browser_data: true,
                        cookies: true,
                        extensions: false,
                        proxy: true,
                        proxy_secrets: true,
                        password: Some("secret123".to_string()),
                    },
                },
                &pkg_file,
                &JobContext::noop("exp-1", JobKind::Export),
            )
            .await
            .unwrap();
        assert_eq!(export_res.profiles, 1);
        assert_eq!(export_res.cookies, 1);

        // Import into a brand new database / paths
        let dst_root = tempdir().unwrap();
        let dst_paths = AppPaths::from_user_data(dst_root.path());
        dst_paths.ensure_all_dirs().unwrap();
        let (dst_db, _) = Database::open(&dst_paths.database_file).unwrap();
        let dst_repos = Arc::new(
            Repositories::new(dst_db, Arc::new(TestSecretBox), None, None).unwrap(),
        );
        let importer = TransferService::new(TransferDeps::with_defaults(
            dst_paths.clone(),
            dst_repos.clone(),
            Logger::silent(),
        ));

        let locked_preview = importer.pick_import(&pkg_file).unwrap();
        assert!(locked_preview.encrypted);
        assert!(locked_preview.locked);

        // Wrong password fails fast via HMAC verifier
        let wrong_err = importer.unlock(&locked_preview.token, "wrong-pw").unwrap_err();
        assert_eq!(wrong_err.code, ErrorCode::TransferPassword);

        let unlocked = importer
            .unlock(&locked_preview.token, "secret123")
            .unwrap();
        assert!(!unlocked.locked);
        assert_eq!(unlocked.profiles.len(), 1);
        assert_eq!(unlocked.profiles[0].cookies, 1);
        assert!(unlocked.profiles[0].proxy.as_ref().unwrap().has_password);

        let import_res = importer
            .import(
                &TransferImportInput {
                    token: unlocked.token,
                    job_id: "imp-1".to_string(),
                    keys: vec!["p1".to_string()],
                },
                &JobContext::noop("imp-1", JobKind::Import),
            )
            .await
            .unwrap();
        assert_eq!(import_res.created_ids.len(), 1);
        assert_eq!(import_res.groups_created, 1);
        assert_eq!(import_res.tags_created, 1);
        assert_eq!(import_res.proxies_created, 1);
        assert_eq!(import_res.cookies, 1);

        let new_id = &import_res.created_ids[0];
        let imported_dir = dst_paths.profiles_dir.join(new_id);
        assert!(imported_dir.join("Default/Preferences").exists());
        assert!(!imported_dir.join("Default/Network/Cookies").exists());
        let ls: serde_json::Value =
            serde_json::from_slice(&fs::read(imported_dir.join("Local State")).unwrap()).unwrap();
        assert!(ls.get("os_crypt").is_none());

        let pending = dst_repos.pending_cookies.get(new_id).unwrap().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].name, "sid");
    }
}
