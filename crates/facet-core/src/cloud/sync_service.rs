use std::collections::HashSet;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::archive::crypto::{
    check_verifier, decrypt_bytes, default_kdf_params, derive_key, encrypt_bytes,
    new_kdf_params, verifier_for,
};
use crate::archive::profile_data::{
    sanitize_imported_profile, sanitize_local_state, should_include_profile_entry, ProfileDataMode,
};
use crate::archive::transfer::{
    is_valid_cookie, resolve_or_create_group, resolve_or_create_proxy, resolve_or_create_tag,
};
use crate::archive::zip_parallel::{
    collect_directory_entries, extract_zip_entry_to_writer, read_zip_entry_bytes, read_zip_safe,
    write_zip_in_memory, ZipEntrySource, ZipLimits,
};
use crate::cloud::s3_client::{S3Client, S3Config};
use crate::cloud::{CloudConfigureInput, CloudStatus, RemoteCloudProfile};
use crate::constants::LIMITS;
use crate::db::{ProfileDbPatch, Repositories, SecretSettingKey};
use crate::error::{AppError, AppResult, ErrorCode};
use crate::logger::Logger;
use crate::models::cloud::{CloudProfileRecord, CloudSyncConfig, CloudSyncResult, CloudTestResult};
use crate::models::common::{BrowserKind, OsName};
use crate::models::cookies::BrowserCookie;
use crate::models::profile::{NewProfile, Profile, ProfileScope};
use crate::models::proxy::PasswordChange;
use crate::models::settings::SettingsPatch;
use crate::models::transfer::{KdfParams, PackageProfile, PackageProxy};
use crate::paths::AppPaths;

const BUNDLE_MAGIC: &[u8; 4] = b"FCLD";
const CLOUD_BUNDLE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudRemoteManifest {
    pub version: u32,
    pub profile_id: String,
    pub name: String,
    pub os: OsName,
    pub content_sha256: String,
    pub size_bytes: u64,
    pub encrypted: bool,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudEncryptedHeader {
    pub version: u32,
    pub kdf: KdfParams,
    pub verifier: String,
}

#[derive(Clone)]
pub struct CloudSyncDeps {
    pub paths: AppPaths,
    pub repos: Arc<Repositories>,
    pub profiles_root: Arc<dyn Fn() -> PathBuf + Send + Sync>,
    pub logger: Logger,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub kdf_override: Option<(u32, u32, u32)>,
}

impl CloudSyncDeps {
    pub fn with_defaults(paths: AppPaths, repos: Arc<Repositories>, logger: Logger) -> Self {
        let default_root = paths.profiles_dir.clone();
        let repos_for_root = repos.clone();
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
            logger,
            now: Arc::new(|| Utc::now().timestamp_millis()),
            kdf_override: None,
        }
    }
}

pub type CookiesLookup<'a> = &'a (dyn Fn(&str) -> Vec<BrowserCookie> + Send + Sync);

pub struct CloudSyncService {
    deps: CloudSyncDeps,
}

impl CloudSyncService {
    pub fn new(deps: CloudSyncDeps) -> Self {
        Self { deps }
    }

    pub fn status(&self) -> AppResult<CloudStatus> {
        let settings = self.deps.repos.settings.load()?;
        let has_secret_key = self
            .deps
            .repos
            .secret_settings
            .has(SecretSettingKey::CloudSecretKey)?;
        let has_encryption_password = self
            .deps
            .repos
            .secret_settings
            .has(SecretSettingKey::CloudPassphrase)?;
        let profiles = self.deps.repos.cloud_profiles.list()?;
        Ok(CloudStatus {
            config: settings.cloud,
            has_secret_key,
            has_encryption_password,
            profiles,
        })
    }

    pub fn configure(&self, input: CloudConfigureInput) -> AppResult<CloudStatus> {
        if input.config.enabled {
            if input.config.endpoint.trim().is_empty()
                || input.config.bucket.trim().is_empty()
                || input.config.access_key_id.trim().is_empty()
            {
                return Err(AppError::new(
                    ErrorCode::CloudNotConfigured,
                    "Endpoint, bucket e accessKeyId são obrigatórios",
                ));
            }
            url::Url::parse(input.config.endpoint.trim()).map_err(|e| {
                AppError::new(
                    ErrorCode::CloudNotConfigured,
                    format!("Endpoint S3 inválido: {e}"),
                )
            })?;
        }

        self.deps.repos.settings.patch(&SettingsPatch {
            cloud: Some(input.config),
            ..Default::default()
        })?;

        apply_secret_change(
            &self.deps.repos,
            SecretSettingKey::CloudSecretKey,
            input.secret_access_key,
        )?;
        apply_secret_change(
            &self.deps.repos,
            SecretSettingKey::CloudPassphrase,
            input.encryption_password,
        )?;

        self.status()
    }

    fn require_s3_client(&self) -> AppResult<(CloudSyncConfig, S3Client)> {
        let settings = self.deps.repos.settings.load()?;
        let config = settings.cloud;
        if !config.enabled {
            return Err(AppError::new(
                ErrorCode::CloudNotConfigured,
                "Sincronização em nuvem desativada",
            ));
        }
        let secret_key = self
            .deps
            .repos
            .secret_settings
            .get(SecretSettingKey::CloudSecretKey)?
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::CloudNotConfigured,
                    "Secret Access Key da nuvem não configurada",
                )
            })?;
        let client = S3Client::new(S3Config {
            endpoint: config.endpoint.clone(),
            bucket: config.bucket.clone(),
            region: config.region.clone(),
            access_key_id: config.access_key_id.clone(),
            secret_access_key: secret_key,
        })?;
        Ok((config, client))
    }

    fn require_passphrase(&self) -> AppResult<String> {
        self.deps
            .repos
            .secret_settings
            .get(SecretSettingKey::CloudPassphrase)?
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::CloudNotConfigured,
                    "Senha de criptografia E2E não configurada",
                )
            })
    }

    pub async fn test_connection(&self) -> AppResult<CloudTestResult> {
        let (_config, client) = self.require_s3_client()?;
        let started = Instant::now();
        match client.head_bucket_or_list().await {
            Ok(()) => Ok(CloudTestResult {
                ok: true,
                message: None,
                latency_ms: Some(started.elapsed().as_millis() as u64),
            }),
            Err(err) => Ok(CloudTestResult {
                ok: false,
                message: Some(err.message),
                latency_ms: Some(started.elapsed().as_millis() as u64),
            }),
        }
    }

    pub async fn push_profiles(
        &self,
        profile_ids: Option<&[String]>,
        cookies_lookup: Option<CookiesLookup<'_>>,
    ) -> AppResult<CloudSyncResult> {
        let (config, client) = self.require_s3_client()?;
        let passphrase = if config.encrypt {
            Some(self.require_passphrase()?)
        } else {
            None
        };

        let profiles: Vec<Profile> = match profile_ids {
            Some(ids) => self
                .deps
                .repos
                .profiles
                .get_many(ids)?
                .into_iter()
                .filter(|p| p.deleted_at.is_none())
                .collect(),
            None => self.deps.repos.profiles.list(ProfileScope::Active)?,
        };

        let mut result = CloudSyncResult {
            uploaded: 0,
            downloaded: 0,
            skipped: 0,
            failed: 0,
        };

        let profiles_root = (self.deps.profiles_root)();
        let now = (self.deps.now)();

        for profile in profiles {
            let per_profile: AppResult<bool> = async {
                let cookies = match cookies_lookup {
                    Some(cb) => cb(&profile.id),
                    None => self
                        .deps
                        .repos
                        .pending_cookies
                        .get(&profile.id)?
                        .unwrap_or_default(),
                };

                let zip_bytes = build_portable_bundle_zip(
                    &profile,
                    &self.deps.repos,
                    &profiles_root,
                    config.sync_browser_data,
                    &cookies,
                )?;
                let content_sha256 = sha256_hex(&zip_bytes);

                let manifest_key = remote_manifest_key(&config.prefix, &profile.id);
                let bundle_key = remote_bundle_key(&config.prefix, &profile.id);

                if let Some(local_rec) = self.deps.repos.cloud_profiles.get(&profile.id)? {
                    if local_rec.content_sha256 == content_sha256
                        && local_rec.encrypted == config.encrypt
                    {
                        return Ok(false); // skipped
                    }
                }

                // Also check remote manifest to deduplicate even across fresh local DBs
                if let Some(raw_man) = client.get_object(&manifest_key).await? {
                    if let Ok(remote_man) = serde_json::from_slice::<CloudRemoteManifest>(&raw_man)
                    {
                        if remote_man.content_sha256 == content_sha256
                            && remote_man.encrypted == config.encrypt
                        {
                            self.deps.repos.cloud_profiles.upsert(&CloudProfileRecord {
                                profile_id: profile.id.clone(),
                                remote_key: bundle_key,
                                content_sha256,
                                size_bytes: remote_man.size_bytes as i64,
                                encrypted: remote_man.encrypted,
                                last_synced_at: now,
                                remote_updated_at: remote_man.updated_at,
                            })?;
                            return Ok(false); // skipped
                        }
                    }
                }

                let payload = match &passphrase {
                    Some(pw) => seal_bundle(&zip_bytes, pw, self.deps.kdf_override)?,
                    None => zip_bytes,
                };
                let size_bytes = payload.len() as u64;

                client
                    .put_object(&bundle_key, payload, Some("application/octet-stream"))
                    .await?;

                let manifest = CloudRemoteManifest {
                    version: CLOUD_BUNDLE_VERSION,
                    profile_id: profile.id.clone(),
                    name: profile.name.clone(),
                    os: profile.os,
                    content_sha256: content_sha256.clone(),
                    size_bytes,
                    encrypted: config.encrypt,
                    updated_at: now,
                };
                client
                    .put_object(
                        &manifest_key,
                        serde_json::to_vec_pretty(&manifest)?,
                        Some("application/json"),
                    )
                    .await?;

                self.deps.repos.cloud_profiles.upsert(&CloudProfileRecord {
                    profile_id: profile.id.clone(),
                    remote_key: bundle_key,
                    content_sha256,
                    size_bytes: size_bytes as i64,
                    encrypted: config.encrypt,
                    last_synced_at: now,
                    remote_updated_at: now,
                })?;

                Ok(true)
            }
            .await;

            match per_profile {
                Ok(true) => result.uploaded += 1,
                Ok(false) => result.skipped += 1,
                Err(err) => {
                    self.deps.logger.warn(format!(
                        "Falha ao enviar perfil {} para nuvem: {}",
                        profile.id, err.message
                    ));
                    result.failed += 1;
                }
            }
        }

        Ok(result)
    }

    pub async fn list_remote(&self) -> AppResult<Vec<RemoteCloudProfile>> {
        let (config, client) = self.require_s3_client()?;
        let base_prefix = format!("{}profiles/", normalize_prefix(&config.prefix));
        let objects = client.list_objects_v2(&base_prefix).await?;

        let mut remotes = Vec::new();
        for obj in objects {
            if !obj.key.ends_with("/manifest.json") {
                continue;
            }
            let Some(raw) = client.get_object(&obj.key).await? else {
                continue;
            };
            let Ok(manifest) = serde_json::from_slice::<CloudRemoteManifest>(&raw) else {
                continue;
            };
            let exists_locally = self
                .deps
                .repos
                .profiles
                .get(&manifest.profile_id)?
                .is_some();
            let local_synced_at = self
                .deps
                .repos
                .cloud_profiles
                .get(&manifest.profile_id)?
                .map(|r| r.last_synced_at);
            remotes.push(RemoteCloudProfile {
                remote_key: remote_bundle_key(&config.prefix, &manifest.profile_id),
                profile_id: manifest.profile_id,
                name: if manifest.name.trim().is_empty() {
                    None
                } else {
                    Some(manifest.name)
                },
                size_bytes: manifest.size_bytes,
                encrypted: manifest.encrypted,
                updated_at: manifest.updated_at,
                local_synced_at,
                os: manifest.os,
                content_sha256: manifest.content_sha256,
                exists_locally,
            });
        }
        remotes.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(remotes)
    }

    pub async fn pull_profiles(
        &self,
        profile_ids: Option<&[String]>,
    ) -> AppResult<CloudSyncResult> {
        let (_config, client) = self.require_s3_client()?;
        let remotes = self.list_remote().await?;
        let wanted: Option<HashSet<&str>> =
            profile_ids.map(|ids| ids.iter().map(String::as_str).collect());

        let mut result = CloudSyncResult {
            uploaded: 0,
            downloaded: 0,
            skipped: 0,
            failed: 0,
        };

        let profiles_root = (self.deps.profiles_root)();
        let now = (self.deps.now)();

        for remote in remotes {
            if let Some(filter) = &wanted {
                if !filter.contains(remote.profile_id.as_str()) {
                    continue;
                }
            }

            let per_profile: AppResult<bool> = async {
                if let Some(local_rec) = self.deps.repos.cloud_profiles.get(&remote.profile_id)? {
                    if local_rec.content_sha256 == remote.content_sha256 && remote.exists_locally {
                        return Ok(false); // skipped
                    }
                }

                let bundle_bytes = client
                    .get_object(&remote.remote_key)
                    .await?
                    .ok_or_else(|| {
                        AppError::new(
                            ErrorCode::CloudSyncFailed,
                            format!("Bundle ausente na nuvem: {}", remote.remote_key),
                        )
                    })?;

                let zip_bytes = if remote.encrypted || bundle_bytes.starts_with(BUNDLE_MAGIC) {
                    let passphrase = self.require_passphrase()?;
                    unseal_bundle(&bundle_bytes, &passphrase)?
                } else {
                    bundle_bytes
                };

                apply_pulled_bundle(
                    &remote.profile_id,
                    &zip_bytes,
                    &self.deps.repos,
                    &profiles_root,
                    &self.deps.paths.temp_dir,
                    now,
                )?;

                self.deps.repos.cloud_profiles.upsert(&CloudProfileRecord {
                    profile_id: remote.profile_id.clone(),
                    remote_key: remote.remote_key,
                    content_sha256: remote.content_sha256,
                    size_bytes: remote.size_bytes as i64,
                    encrypted: remote.encrypted,
                    last_synced_at: now,
                    remote_updated_at: remote.updated_at,
                })?;

                Ok(true)
            }
            .await;

            match per_profile {
                Ok(true) => result.downloaded += 1,
                Ok(false) => result.skipped += 1,
                Err(err) => {
                    if err.code == ErrorCode::CloudDecryptFailed
                        || err.code == ErrorCode::CloudNotConfigured
                    {
                        return Err(err);
                    }
                    self.deps.logger.warn(format!(
                        "Falha ao baixar perfil {} da nuvem: {}",
                        remote.profile_id, err.message
                    ));
                    result.failed += 1;
                }
            }
        }

        Ok(result)
    }

    pub async fn delete_remote(&self, profile_id: &str) -> AppResult<()> {
        let (config, client) = self.require_s3_client()?;
        let manifest_key = remote_manifest_key(&config.prefix, profile_id);
        let bundle_key = remote_bundle_key(&config.prefix, profile_id);
        client.delete_object(&bundle_key).await?;
        client.delete_object(&manifest_key).await?;
        self.deps.repos.cloud_profiles.delete(profile_id)?;
        Ok(())
    }
}

fn apply_secret_change(
    repos: &Repositories,
    key: SecretSettingKey,
    change: PasswordChange,
) -> AppResult<()> {
    match change {
        PasswordChange::Keep => Ok(()),
        PasswordChange::Clear => repos.secret_settings.set(key, None),
        PasswordChange::Set { value } => {
            if value.is_empty() {
                repos.secret_settings.set(key, None)
            } else {
                repos.secret_settings.set(key, Some(&value))
            }
        }
    }
}

fn normalize_prefix(prefix: &str) -> String {
    let trimmed = prefix.trim().trim_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("{trimmed}/")
    }
}

fn remote_manifest_key(prefix: &str, profile_id: &str) -> String {
    format!("{}profiles/{profile_id}/manifest.json", normalize_prefix(prefix))
}

fn remote_bundle_key(prefix: &str, profile_id: &str) -> String {
    format!("{}profiles/{profile_id}/bundle.facet", normalize_prefix(prefix))
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn build_portable_bundle_zip(
    profile: &Profile,
    repos: &Repositories,
    profiles_root: &Path,
    sync_browser_data: bool,
    cookies: &[BrowserCookie],
) -> AppResult<Vec<u8>> {
    let proxy = match &profile.proxy_id {
        Some(pid) => match repos.proxies.get(pid)? {
            Some(summary) => {
                let secrets = repos.proxies.secrets(pid)?;
                Some(PackageProxy {
                    proxy_type: summary.proxy_type,
                    host: summary.host,
                    port: summary.port,
                    username: summary.username,
                    name: summary.name,
                    password: secrets.as_ref().and_then(|s| s.password.clone()),
                    change_ip_url: secrets.and_then(|s| s.change_ip_url),
                })
            }
            None => None,
        },
        None => None,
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

    let pkg_profile = PackageProfile {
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
    };

    let mut entries: Vec<ZipEntrySource> = vec![ZipEntrySource::Bytes {
        zip_path: "profile.json".to_string(),
        data: serde_json::to_vec_pretty(&pkg_profile)?,
        compress: true,
    }];

    if !cookies.is_empty() {
        entries.push(ZipEntrySource::Bytes {
            zip_path: "cookies.json".to_string(),
            data: serde_json::to_vec(cookies)?,
            compress: true,
        });
    }

    if sync_browser_data {
        let pdir = profiles_root.join(&profile.id);
        if pdir.exists() {
            let (dir_entries, _) = collect_directory_entries(&pdir, "data", |segs, is_dir| {
                !(segs.len() == 1 && segs[0].eq_ignore_ascii_case("Local State"))
                    && should_include_profile_entry(segs, is_dir, ProfileDataMode::Portable)
            })?;
            entries.extend(dir_entries);

            let local_state = pdir.join("Local State");
            if local_state.exists() {
                if let Some(clean) = sanitize_local_state(&fs::read(&local_state)?) {
                    entries.push(ZipEntrySource::Bytes {
                        zip_path: "data/Local State".to_string(),
                        data: clean,
                        compress: true,
                    });
                }
            }
        }
    }

    entries.sort_by(|a, b| a.zip_path().cmp(b.zip_path()));
    write_zip_in_memory(&entries)
}

fn seal_bundle(
    zip_bytes: &[u8],
    passphrase: &str,
    kdf_override: Option<(u32, u32, u32)>,
) -> AppResult<Vec<u8>> {
    let kdf = match kdf_override {
        Some((n, r, p)) => new_kdf_params(n, r, p),
        None => default_kdf_params(),
    };
    let key = derive_key(passphrase, &kdf)?;
    let header = CloudEncryptedHeader {
        version: CLOUD_BUNDLE_VERSION,
        kdf,
        verifier: verifier_for(&key),
    };
    let header_json = serde_json::to_vec(&header)?;
    let encrypted = encrypt_bytes(&key, zip_bytes)?;

    let mut out = Vec::with_capacity(BUNDLE_MAGIC.len() + 4 + header_json.len() + encrypted.len());
    out.extend_from_slice(BUNDLE_MAGIC);
    out.extend_from_slice(&(header_json.len() as u32).to_be_bytes());
    out.extend_from_slice(&header_json);
    out.extend_from_slice(&encrypted);
    Ok(out)
}

fn unseal_bundle(bundle_bytes: &[u8], passphrase: &str) -> AppResult<Vec<u8>> {
    let decrypt_err = |msg: &str| AppError::new(ErrorCode::CloudDecryptFailed, msg);

    if bundle_bytes.len() < BUNDLE_MAGIC.len() + 4 || &bundle_bytes[..4] != BUNDLE_MAGIC {
        return Err(decrypt_err("Cabeçalho cifrado da nuvem inválido"));
    }
    let header_len = u32::from_be_bytes(bundle_bytes[4..8].try_into().unwrap()) as usize;
    let header_end = 8usize.saturating_add(header_len);
    if header_len == 0 || header_len > 64 * 1024 || bundle_bytes.len() <= header_end {
        return Err(decrypt_err("Tamanho de cabeçalho cifrado inválido"));
    }
    let header: CloudEncryptedHeader = serde_json::from_slice(&bundle_bytes[8..header_end])
        .map_err(|_| decrypt_err("Metadados de criptografia inválidos"))?;
    let key = derive_key(passphrase, &header.kdf)
        .map_err(|_| decrypt_err("Parâmetros KDF inválidos"))?;
    if !check_verifier(&key, &header.verifier) {
        return Err(decrypt_err("Senha de criptografia E2E incorreta"));
    }
    decrypt_bytes(&key, &bundle_bytes[header_end..])
        .map_err(|_| decrypt_err("Falha ao decifrar pacote da nuvem (dados corrompidos)"))
}

fn apply_pulled_bundle(
    profile_id: &str,
    zip_bytes: &[u8],
    repos: &Repositories,
    profiles_root: &Path,
    temp_dir: &Path,
    now: i64,
) -> AppResult<()> {
    let (mut archive, entries) = read_zip_safe(
        std::io::Cursor::new(zip_bytes),
        ZipLimits::default(),
        ErrorCode::CloudSyncFailed,
    )?;

    let profile_meta = entries
        .iter()
        .find(|m| !m.is_dir && m.segments.len() == 1 && m.segments[0] == "profile.json")
        .ok_or_else(|| {
            AppError::new(ErrorCode::CloudSyncFailed, "Bundle sem profile.json")
        })?;
    let profile_raw = read_zip_entry_bytes(
        &mut archive,
        profile_meta,
        LIMITS.transfer_json_max_bytes,
        ErrorCode::CloudSyncFailed,
    )?;
    let pkg_profile: PackageProfile = serde_json::from_slice(&profile_raw).map_err(|e| {
        AppError::new(
            ErrorCode::CloudSyncFailed,
            format!("profile.json inválido: {e}"),
        )
    })?;

    let mut cookies: Vec<BrowserCookie> = Vec::new();
    if let Some(cookies_meta) = entries
        .iter()
        .find(|m| !m.is_dir && m.segments.len() == 1 && m.segments[0] == "cookies.json")
    {
        let raw = read_zip_entry_bytes(
            &mut archive,
            cookies_meta,
            LIMITS.transfer_json_max_bytes,
            ErrorCode::CloudSyncFailed,
        )?;
        let parsed: Vec<BrowserCookie> = serde_json::from_slice(&raw).unwrap_or_default();
        cookies = parsed.into_iter().filter(is_valid_cookie).collect();
    }

    let mut _created_groups = 0usize;
    let mut _created_tags = 0usize;
    let mut _created_proxies = 0usize;

    let group_id = match &pkg_profile.group {
        Some(g) => Some(resolve_or_create_group(repos, g, now, &mut _created_groups)?),
        None => None,
    };
    let mut tag_ids = Vec::new();
    let mut seen_tags = HashSet::new();
    for t in &pkg_profile.tags {
        let tid = resolve_or_create_tag(repos, t, now, &mut _created_tags)?;
        if seen_tags.insert(tid.clone()) {
            tag_ids.push(tid);
        }
    }
    let proxy_id = match &pkg_profile.proxy {
        Some(pr) => Some(resolve_or_create_proxy(repos, pr, now, &mut _created_proxies)?),
        None => None,
    };

    let available_exts: HashSet<String> = repos
        .extensions
        .list()?
        .into_iter()
        .map(|e| e.id)
        .collect();
    let filtered_exts: Vec<String> = pkg_profile
        .extension_ids
        .iter()
        .filter(|id| available_exts.contains(*id))
        .cloned()
        .collect();

    if repos.profiles.get(profile_id)?.is_some() {
        repos.profiles.update(
            profile_id,
            &ProfileDbPatch {
                name: Some(pkg_profile.name.clone()),
                group_id: Some(group_id),
                proxy_id: Some(proxy_id),
                tag_ids: Some(tag_ids),
                extension_ids: Some(filtered_exts),
                color: Some(pkg_profile.color.clone()),
                notes: Some(pkg_profile.notes.clone()),
                browser: Some(BrowserKind::Ungoogled),
                os: Some(pkg_profile.os),
                user_agent: Some(pkg_profile.fingerprint.user_agent.clone()),
                fingerprint: Some(pkg_profile.fingerprint.clone()),
                launch_options: Some(pkg_profile.launch_options.clone()),
                deleted_at: Some(None),
                updated_at: Some(now),
                ..Default::default()
            },
        )?;
    } else {
        repos.profiles.insert_many(&[NewProfile {
            id: profile_id.to_string(),
            name: pkg_profile.name.clone(),
            group_id,
            proxy_id,
            tag_ids,
            extension_ids: filtered_exts,
            color: pkg_profile.color.clone(),
            notes: pkg_profile.notes.clone(),
            browser: BrowserKind::Ungoogled,
            os: pkg_profile.os,
            user_agent: pkg_profile.fingerprint.user_agent.clone(),
            fingerprint: pkg_profile.fingerprint.clone(),
            launch_options: pkg_profile.launch_options.clone(),
            last_opened_at: None,
            last_closed_at: None,
            open_count: 0,
            deleted_at: None,
            created_at: now,
            updated_at: now,
        }])?;
    }

    let web_urls: Vec<String> = pkg_profile
        .last_urls
        .iter()
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        .take(100)
        .cloned()
        .collect();
    if !web_urls.is_empty() {
        repos.sessions.save_urls(profile_id, &web_urls)?;
    }

    if !cookies.is_empty() {
        repos.pending_cookies.add(profile_id, &cookies, now)?;
    }

    let data_entries: Vec<_> = entries
        .iter()
        .filter(|m| m.segments.first().map(|s| s.as_str()) == Some("data") && m.segments.len() > 1)
        .collect();

    if !data_entries.is_empty() {
        fs::create_dir_all(temp_dir)?;
        let stage_dir = temp_dir.join(format!("cloud-pull-{}-{}", profile_id, Uuid::new_v4()));
        fs::create_dir_all(&stage_dir)?;
        let mut budget = 0u64;

        let extract_res: AppResult<()> = (|| {
            for meta in data_entries {
                let mut dest = stage_dir.clone();
                for seg in &meta.segments[1..] {
                    dest.push(seg);
                }
                if meta.is_dir {
                    fs::create_dir_all(&dest)?;
                    continue;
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
                    ErrorCode::CloudSyncFailed,
                )?;
            }
            sanitize_imported_profile(&stage_dir)?;
            let target = profiles_root.join(profile_id);
            if target.exists() {
                fs::remove_dir_all(&target)?;
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            match fs::rename(&stage_dir, &target) {
                Ok(()) => {}
                Err(_) => {
                    copy_dir_all(&stage_dir, &target)?;
                    fs::remove_dir_all(&stage_dir)?;
                }
            }
            Ok(())
        })();

        if let Err(err) = extract_res {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(err);
        }
    }

    // Keep BufReader imported cleanly for callers if needed
    let _ = std::marker::PhantomData::<BufReader<File>>;
    Ok(())
}

fn copy_dir_all(src: &Path, dst: &Path) -> AppResult<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let target = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_all(&entry.path(), &target)?;
        } else if ft.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Database, ProfileDbPatch};
    use crate::models::cookies::CookieSameSite;
    use crate::models::fingerprint::{
        FingerprintConfig, FingerprintMode, GeoMode, GeolocationConfig, LanguagesConfig,
        NavigatorConfig, NoiseConfig, NoiseMode, ScreenConfig, TimezoneConfig, UaBrand,
        UaDataConfig, ValueMode, WebrtcConfig, WebrtcMode,
    };
    use crate::models::profile::LaunchOptions;
    use crate::secrets::TestSecretBox;
    use axum::body::Bytes;
    use axum::extract::{Path as AxumPath, Query, State};
    use axum::http::{HeaderMap, Method, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::any;
    use axum::Router;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    #[derive(Clone, Default)]
    struct MockS3State {
        objects: Arc<tokio::sync::RwLock<BTreeMap<String, Vec<u8>>>>,
        requests: Arc<AtomicUsize>,
        validated_sigv4: Arc<AtomicUsize>,
    }

    fn validate_sigv4_headers(headers: &HeaderMap) -> bool {
        let has_auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| {
                s.starts_with("AWS4-HMAC-SHA256 ")
                    && s.contains("Credential=")
                    && s.contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date")
                    && s.contains("Signature=")
            });
        let has_date = headers
            .get("x-amz-date")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.len() == 16 && s.ends_with('Z'));
        let has_sha = headers
            .get("x-amz-content-sha256")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.len() == 64);
        has_auth && has_date && has_sha
    }

    async fn mock_s3_bucket_handler(
        State(state): State<MockS3State>,
        method: Method,
        headers: HeaderMap,
        AxumPath(_bucket): AxumPath<String>,
        Query(params): Query<std::collections::HashMap<String, String>>,
    ) -> impl IntoResponse {
        state.requests.fetch_add(1, Ordering::SeqCst);
        if !validate_sigv4_headers(&headers) {
            return (StatusCode::FORBIDDEN, "Missing SigV4 headers").into_response();
        }
        state.validated_sigv4.fetch_add(1, Ordering::SeqCst);

        if method == Method::HEAD {
            return StatusCode::OK.into_response();
        }

        if method == Method::GET && params.get("list-type").map(String::as_str) == Some("2") {
            let prefix = params.get("prefix").cloned().unwrap_or_default();
            let objs = state.objects.read().await;
            let mut xml = String::from(
                r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><IsTruncated>false</IsTruncated>"#,
            );
            for (k, v) in objs.iter() {
                if k.starts_with(&prefix) {
                    xml.push_str(&format!(
                        "<Contents><Key>{}</Key><Size>{}</Size><ETag>\"{}\"</ETag></Contents>",
                        k,
                        v.len(),
                        sha256_hex(v)
                    ));
                }
            }
            xml.push_str("</ListBucketResult>");
            return (StatusCode::OK, xml).into_response();
        }

        (StatusCode::BAD_REQUEST, "Unsupported bucket operation").into_response()
    }

    async fn mock_s3_object_handler(
        State(state): State<MockS3State>,
        method: Method,
        headers: HeaderMap,
        AxumPath((_bucket, key)): AxumPath<(String, String)>,
        body: Bytes,
    ) -> impl IntoResponse {
        state.requests.fetch_add(1, Ordering::SeqCst);
        if !validate_sigv4_headers(&headers) {
            return (StatusCode::FORBIDDEN, "Missing SigV4 headers").into_response();
        }
        state.validated_sigv4.fetch_add(1, Ordering::SeqCst);

        let expected_sha = sha256_hex(&body);
        if headers
            .get("x-amz-content-sha256")
            .and_then(|v| v.to_str().ok())
            != Some(expected_sha.as_str())
        {
            return (StatusCode::BAD_REQUEST, "Payload SHA256 mismatch").into_response();
        }

        match method {
            Method::PUT => {
                let etag = format!("\"{expected_sha}\"");
                state.objects.write().await.insert(key, body.to_vec());
                (StatusCode::OK, [("etag", etag)], "").into_response()
            }
            Method::GET => {
                if let Some(data) = state.objects.read().await.get(&key).cloned() {
                    (StatusCode::OK, data).into_response()
                } else {
                    (StatusCode::NOT_FOUND, "NoSuchKey").into_response()
                }
            }
            Method::HEAD => {
                if let Some(data) = state.objects.read().await.get(&key) {
                    (
                        StatusCode::OK,
                        [("content-length", data.len().to_string())],
                        "",
                    )
                        .into_response()
                } else {
                    StatusCode::NOT_FOUND.into_response()
                }
            }
            Method::DELETE => {
                state.objects.write().await.remove(&key);
                StatusCode::NO_CONTENT.into_response()
            }
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        }
    }

    async fn start_mock_s3() -> (String, MockS3State, tokio::task::JoinHandle<()>) {
        let state = MockS3State::default();
        let app = Router::new()
            .route("/:bucket", any(mock_s3_bucket_handler))
            .route("/:bucket/*key", any(mock_s3_object_handler))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), state, handle)
    }

    fn sample_fp(os: OsName) -> FingerprintConfig {
        FingerprintConfig {
            version: 2,
            mode: FingerprintMode::Emulated,
            os,
            engine_major: 158,
            user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)".to_string(),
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
    async fn cloud_sync_full_e2e_flow_with_mock_s3_and_dedup() {
        let (endpoint, s3_state, server_handle) = start_mock_s3().await;

        let src_dir = tempdir().unwrap();
        let src_paths = AppPaths::from_user_data(src_dir.path());
        src_paths.ensure_all_dirs().unwrap();
        let (src_db, _) = Database::open(&src_paths.database_file).unwrap();
        let src_repos = Arc::new(
            Repositories::new(src_db, Arc::new(TestSecretBox), None, None).unwrap(),
        );

        let mut src_deps =
            CloudSyncDeps::with_defaults(src_paths.clone(), src_repos.clone(), Logger::silent());
        src_deps.kdf_override = Some((1024, 8, 1));
        let src_cloud = CloudSyncService::new(src_deps);

        // Disabled config makes ZERO network requests and returns CloudNotConfigured
        let disabled_err = src_cloud.test_connection().await.unwrap_err();
        assert_eq!(disabled_err.code, ErrorCode::CloudNotConfigured);
        assert_eq!(s3_state.requests.load(Ordering::SeqCst), 0);

        let cloud_cfg = CloudSyncConfig {
            enabled: true,
            endpoint: endpoint.clone(),
            bucket: "facet-sync".to_string(),
            region: "auto".to_string(),
            prefix: "team-a".to_string(),
            access_key_id: "test-ak".to_string(),
            auto_sync: false,
            sync_browser_data: true,
            encrypt: true,
        };
        let status = src_cloud
            .configure(CloudConfigureInput {
                config: cloud_cfg.clone(),
                secret_access_key: PasswordChange::Set {
                    value: "test-sk".to_string(),
                },
                encryption_password: PasswordChange::Set {
                    value: "e2e-passphrase".to_string(),
                },
            })
            .unwrap();
        assert!(status.has_secret_key);
        assert!(status.has_encryption_password);

        // test_connection validates SigV4
        let test_res = src_cloud.test_connection().await.unwrap();
        assert!(test_res.ok);
        assert!(s3_state.validated_sigv4.load(Ordering::SeqCst) >= 1);

        // Create a Windows profile on source machine with DPAPI os_crypt + caches + cookies
        let pid = Uuid::new_v4().to_string();
        src_repos
            .profiles
            .insert_many(&[NewProfile {
                id: pid.clone(),
                name: "Win->Linux Profile".to_string(),
                group_id: None,
                proxy_id: None,
                tag_ids: vec![],
                extension_ids: vec![],
                color: None,
                notes: "synced".to_string(),
                browser: BrowserKind::Ungoogled,
                os: OsName::Windows,
                user_agent: "Mozilla/5.0".to_string(),
                fingerprint: sample_fp(OsName::Windows),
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
        fs::create_dir_all(pdir.join("Default/Cache")).unwrap();
        fs::create_dir_all(pdir.join("Default/Network")).unwrap();
        fs::write(
            pdir.join("Local State"),
            r#"{"os_crypt":{"encrypted_key":"dpapi"},"profile":{"name":"P1"}}"#,
        )
        .unwrap();
        fs::write(pdir.join("Default/Network/Cookies"), b"dpapi-cookies").unwrap();
        fs::write(pdir.join("Default/Cache/big.bin"), b"cache-junk").unwrap();
        fs::write(pdir.join("Default/Preferences"), br#"{"lang":"en"}"#).unwrap();

        src_repos
            .pending_cookies
            .add(
                &pid,
                &[BrowserCookie {
                    name: "auth".to_string(),
                    value: "tok".to_string(),
                    domain: ".example.org".to_string(),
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

        // 1st push -> uploads encrypted bundle
        let push1 = src_cloud.push_profiles(None, None).await.unwrap();
        assert_eq!(push1.uploaded, 1);
        assert_eq!(push1.skipped, 0);
        assert_eq!(push1.failed, 0);

        let bundle_raw = s3_state
            .objects
            .read()
            .await
            .get(&format!("team-a/profiles/{pid}/bundle.facet"))
            .unwrap()
            .clone();
        assert_eq!(&bundle_raw[..4], BUNDLE_MAGIC);

        // 2nd push without changes -> deduplicated (skipped) with 0 new uploads
        let reqs_before = s3_state.requests.load(Ordering::SeqCst);
        let push2 = src_cloud.push_profiles(None, None).await.unwrap();
        assert_eq!(push2.uploaded, 0);
        assert_eq!(push2.skipped, 1);
        assert_eq!(s3_state.requests.load(Ordering::SeqCst), reqs_before);

        // Modify profile -> 3rd push re-uploads
        src_repos
            .profiles
            .update(
                &pid,
                &ProfileDbPatch {
                    notes: Some("updated notes".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        let push3 = src_cloud.push_profiles(None, None).await.unwrap();
        assert_eq!(push3.uploaded, 1);

        // Pull into a brand-new database (simulating Linux target machine!)
        let dst_dir = tempdir().unwrap();
        let dst_paths = AppPaths::from_user_data(dst_dir.path());
        dst_paths.ensure_all_dirs().unwrap();
        let (dst_db, _) = Database::open(&dst_paths.database_file).unwrap();
        let dst_repos = Arc::new(
            Repositories::new(dst_db, Arc::new(TestSecretBox), None, None).unwrap(),
        );
        let dst_cloud = CloudSyncService::new(CloudSyncDeps::with_defaults(
            dst_paths.clone(),
            dst_repos.clone(),
            Logger::silent(),
        ));

        // Wrong passphrase -> CloudDecryptFailed
        dst_cloud
            .configure(CloudConfigureInput {
                config: cloud_cfg.clone(),
                secret_access_key: PasswordChange::Set {
                    value: "test-sk".to_string(),
                },
                encryption_password: PasswordChange::Set {
                    value: "wrong-pass".to_string(),
                },
            })
            .unwrap();
        let remotes = dst_cloud.list_remote().await.unwrap();
        assert_eq!(remotes.len(), 1);
        assert!(!remotes[0].exists_locally);
        assert_eq!(remotes[0].os, OsName::Windows);
        assert!(remotes[0].encrypted);

        let decrypt_err = dst_cloud.pull_profiles(None).await.unwrap_err();
        assert_eq!(decrypt_err.code, ErrorCode::CloudDecryptFailed);

        // Correct passphrase -> restores profile + sanitized files + cookies
        dst_cloud
            .configure(CloudConfigureInput {
                config: cloud_cfg,
                secret_access_key: PasswordChange::Keep,
                encryption_password: PasswordChange::Set {
                    value: "e2e-passphrase".to_string(),
                },
            })
            .unwrap();
        let pull_res = dst_cloud.pull_profiles(None).await.unwrap();
        assert_eq!(pull_res.downloaded, 1);
        assert_eq!(pull_res.failed, 0);

        let restored = dst_repos.profiles.get(&pid).unwrap().unwrap();
        assert_eq!(restored.name, "Win->Linux Profile");
        assert_eq!(restored.notes, "updated notes");
        assert_eq!(restored.os, OsName::Windows);

        let dst_pdir = dst_paths.profiles_dir.join(&pid);
        assert!(dst_pdir.join("Default/Preferences").exists());
        assert!(!dst_pdir.join("Default/Cache").exists());
        assert!(!dst_pdir.join("Default/Network/Cookies").exists());
        let ls: serde_json::Value =
            serde_json::from_slice(&fs::read(dst_pdir.join("Local State")).unwrap()).unwrap();
        assert!(ls.get("os_crypt").is_none());

        let pending = dst_repos.pending_cookies.get(&pid).unwrap().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].name, "auth");

        // Second pull skips already synced profile
        let pull2 = dst_cloud.pull_profiles(None).await.unwrap();
        assert_eq!(pull2.downloaded, 0);
        assert_eq!(pull2.skipped, 1);

        // Delete remote removes objects and local tracking
        dst_cloud.delete_remote(&pid).await.unwrap();
        assert!(dst_cloud.list_remote().await.unwrap().is_empty());
        assert!(dst_repos.cloud_profiles.get(&pid).unwrap().is_none());

        server_handle.abort();
    }
}
