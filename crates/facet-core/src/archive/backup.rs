use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Local, TimeZone, Utc};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::archive::jobs::JobContext;
use crate::archive::profile_data::{should_include_profile_entry, ProfileDataMode};
use crate::archive::zip_parallel::{
    collect_directory_entries, read_zip_entry_bytes, read_zip_safe, unpack_zip_safe,
    write_zip_parallel, ZipEntrySource, ZipLimits,
};
use crate::constants::{APP_NAME, APP_VERSION};
use crate::db::Repositories;
use crate::error::{AppError, AppResult, ErrorCode};
use crate::logger::Logger;
use crate::models::backup::{
    BackupAppInfo, BackupInterval, BackupManifest, BackupResult, BackupRunInput, RestoreCandidate,
};
use crate::models::profile::ProfileScope;
use crate::paths::AppPaths;

pub const BACKUP_FORMAT: u32 = 1;
pub const PENDING_RESTORE_MARKER: &str = ".pending-restore.json";
const TOKEN_TTL_MS: i64 = 30 * 60 * 1000;

/// Abstract runtime hook so backup skips active profiles and locks idle ones during copy
/// without depending on the `browser/` module.
pub trait BackupRuntimeHook: Send + Sync {
    fn is_active(&self, profile_id: &str) -> bool;

    fn run_idle<'a>(
        &'a self,
        profile_id: &'a str,
        action: Box<dyn FnOnce() -> AppResult<()> + Send + 'a>,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'a>> {
        Box::pin(async move {
            if self.is_active(profile_id) {
                return Err(AppError::new(
                    ErrorCode::ProfileRunning,
                    "Perfil em execução",
                ));
            }
            action()
        })
    }
}

#[derive(Debug, Default)]
pub struct NoopBackupRuntimeHook;

impl BackupRuntimeHook for NoopBackupRuntimeHook {
    fn is_active(&self, _profile_id: &str) -> bool {
        false
    }
}

pub fn machine_tag() -> String {
    let host = hostname_str();
    let user = username_str();
    let mut hasher = Sha256::new();
    hasher.update(format!("{host}|{user}").as_bytes());
    let hex_str = hex::encode(hasher.finalize());
    hex_str[..32].to_string()
}

fn hostname_str() -> String {
    if let Ok(v) = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")) {
        if !v.trim().is_empty() {
            return v;
        }
    }
    if let Ok(content) = fs::read_to_string("/etc/hostname") {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "unknown-host".to_string()
}

fn username_str() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default()
}

fn format_stamp(at_ms: i64) -> String {
    let dt = Local
        .timestamp_millis_opt(at_ms)
        .single()
        .unwrap_or_else(Local::now);
    dt.format("%Y%m%d-%H%M%S").to_string()
}

fn parse_backup_filename(name: &str) -> Option<(String, u64)> {
    let stem = name.strip_prefix("facet-backup-")?.strip_suffix(".zip")?;
    // Expected: YYYYMMDD-HHMMSS or YYYYMMDD-HHMMSS-N
    if stem.len() < 15 {
        return None;
    }
    let (stamp, rest) = stem.split_at(15);
    let bytes = stamp.as_bytes();
    if bytes[8] != b'-'
        || !bytes[..8].iter().all(u8::is_ascii_digit)
        || !bytes[9..].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    if rest.is_empty() {
        return Some((stamp.to_string(), 1));
    }
    let idx_str = rest.strip_prefix('-')?;
    if idx_str.is_empty() || !idx_str.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let idx = idx_str.parse::<u64>().ok()?;
    Some((stamp.to_string(), idx))
}

/// Removes backup files beyond the `keep` most recent ones matching Facet's naming convention.
pub fn prune_backups(folder: &Path, keep: usize) -> AppResult<usize> {
    if !folder.exists() {
        return Ok(0);
    }
    let mut items: Vec<(String, u64, String)> = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some((stamp, idx)) = parse_backup_filename(&name) {
            items.push((stamp, idx, name));
        }
    }
    // Sort newest first
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let mut removed = 0usize;
    for (_, _, name) in items.into_iter().skip(keep) {
        let path = folder.join(name);
        if fs::remove_file(path).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

#[derive(Clone)]
pub struct BackupDeps {
    pub paths: AppPaths,
    pub repos: Arc<Repositories>,
    pub profiles_root: Arc<dyn Fn() -> PathBuf + Send + Sync>,
    pub runtime: Arc<dyn BackupRuntimeHook>,
    pub app_version: String,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl BackupDeps {
    pub fn with_defaults(paths: AppPaths, repos: Arc<Repositories>) -> Self {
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
            runtime: Arc::new(NoopBackupRuntimeHook),
            app_version: APP_VERSION.to_string(),
            now: Arc::new(|| Utc::now().timestamp_millis()),
        }
    }
}

struct TempFileCleanup(PathBuf);

impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Creates a consistent online backup using `rusqlite::backup::Backup`, including `extensions/`
/// (without `.staging`) and idle profile folders when `include_profiles` is true.
pub async fn create_backup(
    deps: &BackupDeps,
    folder: &Path,
    keep: u32,
    input: &BackupRunInput,
    job: &JobContext,
) -> AppResult<BackupResult> {
    fs::create_dir_all(folder)?;
    fs::create_dir_all(&deps.paths.temp_dir)?;

    let now = (deps.now)();
    let stamp = format_stamp(now);
    let mut file_name = format!("facet-backup-{stamp}.zip");
    let mut suffix = 2u32;
    while folder.join(&file_name).exists() {
        file_name = format!("facet-backup-{stamp}-{suffix}.zip");
        suffix += 1;
    }

    let snapshot_path = deps
        .paths
        .temp_dir
        .join(format!("backup-{}.sqlite", Uuid::new_v4()));
    let _snapshot_cleanup = TempFileCleanup(snapshot_path.clone());

    job.check_cancelled()?;
    job.progress("database", 0, 1, None);

    deps.repos.db.with_conn(|src_conn| {
        if snapshot_path.exists() {
            let _ = fs::remove_file(&snapshot_path);
        }
        let target_str = snapshot_path.to_string_lossy().into_owned();
        src_conn.execute("VACUUM INTO ?1", params![target_str])?;
        Ok(())
    })?;

    let mut entries: Vec<ZipEntrySource> = vec![ZipEntrySource::File {
        zip_path: "data/facet.sqlite".to_string(),
        disk_path: snapshot_path.clone(),
        size: fs::metadata(&snapshot_path)?.len(),
        compress: true,
    }];

    if deps.paths.extensions_dir.exists() {
        let (ext_entries, _) =
            collect_directory_entries(&deps.paths.extensions_dir, "extensions", |segs, _| {
                segs.first().map(|s| s.as_str()) != Some(".staging")
            })?;
        entries.extend(ext_entries);
    }

    let mut included = Vec::new();
    let mut skipped = Vec::new();
    let mut skipped_names = Vec::new();

    if input.include_profiles {
        let profiles_root = (deps.profiles_root)();
        let profiles = deps.repos.profiles.list(ProfileScope::All)?;
        let total = profiles.len();

        for (idx, profile) in profiles.into_iter().enumerate() {
            job.check_cancelled()?;
            job.progress("profiles", idx, total, Some(&profile.name));

            let profile_dir = profiles_root.join(&profile.id);
            if !profile_dir.exists() {
                continue;
            }
            if deps.runtime.is_active(&profile.id) {
                skipped.push(profile.id);
                skipped_names.push(profile.name);
                continue;
            }

            let collected = Arc::new(Mutex::new(Vec::new()));
            let collected_clone = collected.clone();
            let prefix = format!("profiles/{}", profile.id);
            let dir_clone = profile_dir.clone();

            let idle_res = deps
                .runtime
                .run_idle(
                    &profile.id,
                    Box::new(move || {
                        let (p_entries, _) =
                            collect_directory_entries(&dir_clone, &prefix, |segs, is_dir| {
                                should_include_profile_entry(segs, is_dir, ProfileDataMode::Backup)
                            })?;
                        *collected_clone.lock().unwrap() = p_entries;
                        Ok(())
                    }),
                )
                .await;

            match idle_res {
                Ok(()) => {
                    let mut p_entries = collected.lock().unwrap();
                    entries.append(&mut *p_entries);
                    included.push(profile.id);
                }
                Err(err) if err.code == ErrorCode::ProfileRunning => {
                    skipped.push(profile.id);
                    skipped_names.push(profile.name);
                }
                Err(err) => return Err(err),
            }
        }
    }

    let manifest = BackupManifest {
        format: BACKUP_FORMAT,
        kind: "facet-backup".to_string(),
        app: BackupAppInfo {
            name: APP_NAME.to_string(),
            version: deps.app_version.clone(),
        },
        created_at: now,
        machine: machine_tag(),
        includes_profiles: input.include_profiles,
        profiles: included.clone(),
        skipped,
    };
    entries.push(ZipEntrySource::Bytes {
        zip_path: "facet-backup.json".to_string(),
        data: serde_json::to_vec_pretty(&manifest)?,
        compress: true,
    });

    job.progress("finishing", 1, 1, None);
    let dest_zip = folder.join(&file_name);
    let bytes = write_zip_parallel(&dest_zip, &entries, || job.check_cancelled())?;
    let _ = prune_backups(folder, keep.max(1) as usize);

    Ok(BackupResult {
        file_name,
        bytes,
        profiles: included.len(),
        skipped: skipped_names,
    })
}

fn backup_invalid(msg: impl Into<String>, reason: &str) -> AppError {
    AppError::with_details(
        ErrorCode::BackupInvalid,
        msg,
        serde_json::json!({ "reason": reason }),
    )
}

pub fn inspect_backup(file: &Path) -> AppResult<BackupManifest> {
    let reader = fs::File::open(file)
        .map_err(|e| backup_invalid(format!("Não foi possível abrir o backup: {e}"), "backup"))?;
    let (mut archive, entries) = read_zip_safe(
        std::io::BufReader::new(reader),
        ZipLimits::default(),
        ErrorCode::BackupInvalid,
    )?;

    let mut has_database = false;
    let mut manifest: Option<BackupManifest> = None;

    for meta in &entries {
        if meta.is_dir {
            continue;
        }
        let joined = meta.segments.join("/");
        if joined == "data/facet.sqlite" {
            has_database = true;
        } else if joined == "facet-backup.json" {
            let bytes = read_zip_entry_bytes(
                &mut archive,
                meta,
                1024 * 1024,
                ErrorCode::BackupInvalid,
            )?;
            let parsed: BackupManifest = serde_json::from_slice(&bytes)
                .map_err(|_| backup_invalid("Manifesto do backup inválido", "backup"))?;
            if parsed.format != BACKUP_FORMAT || parsed.kind != "facet-backup" {
                return Err(backup_invalid("Este ZIP não é um backup do Facet", "notBackup"));
            }
            manifest = Some(parsed);
        }
    }

    let manifest = manifest
        .ok_or_else(|| backup_invalid("Este ZIP não é um backup do Facet", "notBackup"))?;
    if !has_database {
        return Err(backup_invalid("Backup sem o banco de dados", "backup"));
    }
    Ok(manifest)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum RestorePhase {
    Staged,
    Prepared,
    Database,
    Extensions,
    Profiles,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestoreMarker {
    version: u32,
    created_at: i64,
    phase: RestorePhase,
    profiles_root: Option<String>,
}

fn staging_dir(paths: &AppPaths) -> PathBuf {
    paths.user_data.join("restore-staging")
}

pub fn pre_restore_dir(paths: &AppPaths) -> PathBuf {
    paths.user_data.join("pre-restore")
}

pub fn pending_restore_marker_file(paths: &AppPaths) -> PathBuf {
    paths.user_data.join(PENDING_RESTORE_MARKER)
}

fn write_marker(paths: &AppPaths, marker: &RestoreMarker) -> AppResult<()> {
    let target = pending_restore_marker_file(paths);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = PathBuf::from(format!("{}.{}.tmp", target.display(), Uuid::new_v4()));
    fs::write(&tmp, serde_json::to_vec(marker)?)?;
    fs::rename(&tmp, &target)?;
    Ok(())
}

/// Extracts and validates a backup into `restore-staging/`, then writes `.pending-restore.json`
/// so `apply_pending_restore` swaps it atomically before SQLite is opened on next boot.
pub fn stage_restore(file: &Path, paths: &AppPaths, now_ms: i64) -> AppResult<()> {
    let _ = inspect_backup(file)?;
    let staging = staging_dir(paths);
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    fs::create_dir_all(&staging)?;

    if let Err(err) = unpack_zip_safe(
        file,
        &staging,
        ZipLimits::default(),
        ErrorCode::BackupInvalid,
        || Ok(()),
    ) {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }

    let staged_db = staging.join("data").join("facet.sqlite");
    if !staged_db.exists() {
        let _ = fs::remove_dir_all(&staging);
        return Err(backup_invalid("Backup sem o banco de dados", "backup"));
    }

    let verify_res: AppResult<()> = (|| {
        let conn = Connection::open_with_flags(&staged_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| backup_invalid("O banco do backup é inválido ou está corrompido", "backup"))?;
        let check: String = conn
            .query_row("PRAGMA quick_check", [], |r| r.get(0))
            .map_err(|_| backup_invalid("O banco do backup é inválido ou está corrompido", "backup"))?;
        if check != "ok" {
            return Err(backup_invalid(
                "O banco do backup é inválido ou está corrompido",
                "backup",
            ));
        }
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .map_err(|_| backup_invalid("O banco do backup é inválido ou está corrompido", "backup"))?;
        let tables: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .map_err(|_| backup_invalid("O banco do backup é inválido ou está corrompido", "backup"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| backup_invalid("O banco do backup é inválido ou está corrompido", "backup"))?;
        for required in ["profiles", "settings", "profile_sessions"] {
            if !tables.iter().any(|t| t == required) {
                return Err(backup_invalid(
                    "O banco do backup é inválido ou está corrompido",
                    "backup",
                ));
            }
        }
        Ok(())
    })();

    if let Err(err) = verify_res {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }

    write_marker(
        paths,
        &RestoreMarker {
            version: 1,
            created_at: now_ms,
            phase: RestorePhase::Staged,
            profiles_root: None,
        },
    )
}

fn read_profiles_root_from_db(db_file: &Path) -> String {
    if !db_file.exists() {
        return String::new();
    }
    let Ok(conn) = Connection::open_with_flags(db_file, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return String::new();
    };
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'profilesRoot'",
            [],
            |r| r.get(0),
        )
        .ok();
    raw.and_then(|s| serde_json::from_str::<String>(&s).ok())
        .unwrap_or_default()
}

fn adjust_restored_database(db_file: &Path, profiles_root: &str) -> AppResult<()> {
    let conn = Connection::open(db_file)?;
    let root_json = serde_json::to_string(profiles_root)?;
    let now = Utc::now().timestamp_millis();
    conn.execute(
        "INSERT INTO settings (key, value, updated_at) VALUES ('profilesRoot', ?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![root_json, now],
    )?;
    conn.execute("DELETE FROM profile_sessions", [])?;
    Ok(())
}

fn copy_dir_recursive(from: &Path, to: &Path) -> AppResult<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let dest = to.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_recursive(&entry.path(), &dest)?;
        } else if ft.is_file() {
            fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

fn move_dir_atomic(from: &Path, to: &Path) -> AppResult<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    if to.exists() {
        fs::remove_dir_all(from)?;
        return Ok(());
    }
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) => {
            let tmp = PathBuf::from(format!("{}.restore-copy", to.display()));
            if tmp.exists() {
                fs::remove_dir_all(&tmp)?;
            }
            copy_dir_recursive(from, &tmp)?;
            fs::rename(&tmp, to)?;
            fs::remove_dir_all(from)?;
            Ok(())
        }
    }
}

/// Applies any `.pending-restore.json` before opening the SQLite database.
/// Preserves previous data in `pre-restore/` and resumes safely if interrupted mid-way.
pub fn apply_pending_restore(paths: &AppPaths, logger: &Logger) -> AppResult<bool> {
    let marker_file = pending_restore_marker_file(paths);
    if !marker_file.exists() {
        return Ok(false);
    }

    let staging = staging_dir(paths);
    let marker: Option<RestoreMarker> = fs::read_to_string(&marker_file)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|m: &RestoreMarker| m.version == 1);

    let Some(mut marker) = marker.filter(|_| staging.exists()) else {
        logger.error(format!(
            "Restauração pendente inválida; descartada: {}",
            marker_file.display()
        ));
        let invalid_path = PathBuf::from(format!(
            "{}.invalid-{}",
            marker_file.display(),
            Utc::now().timestamp_millis()
        ));
        let _ = fs::rename(&marker_file, invalid_path);
        return Ok(false);
    };

    let aside = pre_restore_dir(paths);
    if marker.phase == RestorePhase::Staged {
        if aside.exists() {
            fs::remove_dir_all(&aside)?;
        }
        fs::create_dir_all(aside.join("data"))?;
        marker.profiles_root = Some(read_profiles_root_from_db(&paths.database_file));
        marker.phase = RestorePhase::Prepared;
        write_marker(paths, &marker)?;
    }

    if marker.phase == RestorePhase::Prepared {
        let restored_db = staging.join("data").join("facet.sqlite");
        if restored_db.exists() {
            for suffix in ["", "-wal", "-shm"] {
                let current_file = PathBuf::from(format!("{}{suffix}", paths.database_file.display()));
                if let Some(base_name) = current_file.file_name() {
                    let saved = aside.join("data").join(base_name);
                    if current_file.exists() && !saved.exists() {
                        fs::rename(&current_file, &saved)?;
                    }
                }
            }
            if let Some(parent) = paths.database_file.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(&restored_db, &paths.database_file)?;
        }
        adjust_restored_database(
            &paths.database_file,
            marker.profiles_root.as_deref().unwrap_or(""),
        )?;
        marker.phase = RestorePhase::Database;
        write_marker(paths, &marker)?;
    }

    if marker.phase == RestorePhase::Database {
        let restored_exts = staging.join("extensions");
        if restored_exts.exists() {
            if paths.extensions_dir.exists() {
                let target = aside.join("extensions");
                if target.exists() {
                    fs::remove_dir_all(&paths.extensions_dir)?;
                } else {
                    move_dir_atomic(&paths.extensions_dir, &target)?;
                }
            }
            move_dir_atomic(&restored_exts, &paths.extensions_dir)?;
        }
        marker.phase = RestorePhase::Extensions;
        write_marker(paths, &marker)?;
    }

    if marker.phase == RestorePhase::Extensions {
        let root = marker
            .profiles_root
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| paths.profiles_dir.clone());
        let restored_profiles = staging.join("profiles");
        if restored_profiles.exists() {
            fs::create_dir_all(&root)?;
            for entry in fs::read_dir(&restored_profiles)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if Uuid::parse_str(&name).is_err() {
                    continue;
                }
                let target = root.join(&name);
                if target.exists() {
                    move_dir_atomic(&target, &aside.join("profiles").join(&name))?;
                }
                move_dir_atomic(&entry.path(), &target)?;
            }
        }
        marker.phase = RestorePhase::Profiles;
        write_marker(paths, &marker)?;
    }

    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    let _ = fs::remove_file(&marker_file);
    logger.info(format!(
        "Backup restaurado; os dados anteriores estão em {}",
        aside.display()
    ));
    Ok(true)
}

struct PendingCandidate {
    file: PathBuf,
    created_at: i64,
}

/// Coordinates backup inspection (`pick_restore`) and staging (`prepare_restore`) with token tracking.
pub struct BackupService {
    deps: BackupDeps,
    candidates: Mutex<HashMap<String, PendingCandidate>>,
}

impl BackupService {
    pub fn new(deps: BackupDeps) -> Self {
        Self {
            deps,
            candidates: Mutex::new(HashMap::new()),
        }
    }

    pub fn resolved_folder(&self, configured: &str) -> PathBuf {
        let trimmed = configured.trim();
        if trimmed.is_empty() {
            self.deps.paths.backups_dir.clone()
        } else {
            PathBuf::from(trimmed)
        }
    }

    pub async fn run_backup(
        &self,
        input: &BackupRunInput,
        job: &JobContext,
    ) -> AppResult<BackupResult> {
        let settings = self.deps.repos.settings.load()?;
        let folder = self.resolved_folder(&settings.backup.folder);
        create_backup(&self.deps, &folder, settings.backup.keep, input, job).await
    }

    pub fn pick_restore(&self, file: &Path) -> AppResult<RestoreCandidate> {
        self.expire_candidates();
        let manifest = inspect_backup(file)?;
        let token = Uuid::new_v4().to_string();
        let file_name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "backup.zip".to_string());
        let now = (self.deps.now)();
        self.candidates.lock().unwrap().insert(
            token.clone(),
            PendingCandidate {
                file: file.to_path_buf(),
                created_at: now,
            },
        );
        Ok(RestoreCandidate {
            token,
            file_name,
            created_at: manifest.created_at,
            app_version: manifest.app.version,
            includes_profiles: manifest.includes_profiles,
            profiles: manifest.profiles.len(),
            other_machine: manifest.machine != machine_tag(),
        })
    }

    pub fn prepare_restore(&self, token: &str) -> AppResult<()> {
        let candidate = self
            .candidates
            .lock()
            .unwrap()
            .remove(token)
            .ok_or_else(|| {
                AppError::not_found("O backup não está mais aberto; escolha o arquivo de novo")
            })?;
        stage_restore(&candidate.file, &self.deps.paths, (self.deps.now)())
    }

    pub fn discard_restore(&self, token: &str) {
        self.candidates.lock().unwrap().remove(token);
    }

    fn expire_candidates(&self) {
        let now = (self.deps.now)();
        self.candidates
            .lock()
            .unwrap()
            .retain(|_, c| now - c.created_at <= TOKEN_TTL_MS);
    }
}

pub type ScheduledBackupRunFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = AppResult<()>> + Send>> + Send + Sync>;

/// Automatic backup scheduler loop checking `BackupInterval` (`off` / `daily` / `weekly`).
pub struct BackupScheduler {
    repos: Arc<Repositories>,
    run: ScheduledBackupRunFn,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    logger: Logger,
    check_every: Duration,
    first_check: Duration,
    running: Arc<tokio::sync::Mutex<()>>,
    stop_notify: Arc<Notify>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl BackupScheduler {
    pub fn new(
        repos: Arc<Repositories>,
        run: ScheduledBackupRunFn,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
        logger: Logger,
    ) -> Self {
        Self {
            repos,
            run,
            now,
            logger,
            check_every: Duration::from_secs(30 * 60),
            first_check: Duration::from_secs(2 * 60),
            running: Arc::new(tokio::sync::Mutex::new(())),
            stop_notify: Arc::new(Notify::new()),
            handle: Mutex::new(None),
        }
    }

    pub fn with_intervals(mut self, first_check: Duration, check_every: Duration) -> Self {
        self.first_check = first_check;
        self.check_every = check_every;
        self
    }

    pub fn start(self: &Arc<Self>) {
        self.stop();
        let this = self.clone();
        let handle = tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(this.first_check) => {}
                _ = this.stop_notify.notified() => return,
            }
            loop {
                let _ = this.tick().await;
                tokio::select! {
                    _ = tokio::time::sleep(this.check_every) => {}
                    _ = this.stop_notify.notified() => break,
                }
            }
        });
        *self.handle.lock().unwrap() = Some(handle);
    }

    pub fn stop(&self) {
        self.stop_notify.notify_waiters();
        if let Some(handle) = self.handle.lock().unwrap().take() {
            handle.abort();
        }
    }

    /// Evaluates whether a backup is due; returns `true` if a backup ran and succeeded.
    pub async fn tick(&self) -> bool {
        let Ok(_guard) = self.running.try_lock() else {
            return false;
        };
        let Ok(settings) = self.repos.settings.load() else {
            return false;
        };
        let interval_ms: i64 = match settings.backup.interval {
            BackupInterval::Off => return false,
            BackupInterval::Daily => 24 * 60 * 60 * 1000,
            BackupInterval::Weekly => 7 * 24 * 60 * 60 * 1000,
        };
        let last_at = settings.backup_state.last_at.unwrap_or(0);
        if last_at.saturating_add(interval_ms) > (self.now)() {
            return false;
        }
        match (self.run)().await {
            Ok(()) => true,
            Err(err) => {
                if err.code != ErrorCode::JobBusy {
                    self.logger
                        .warn(format!("Backup automático falhou: {}", err.message));
                }
                false
            }
        }
    }
}

impl Drop for BackupScheduler {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::models::common::{BrowserKind, OsName};
    use crate::models::fingerprint::{
        FingerprintConfig, FingerprintMode, GeoMode, GeolocationConfig, LanguagesConfig,
        NavigatorConfig, NoiseConfig, NoiseMode, ScreenConfig, TimezoneConfig, UaBrand,
        UaDataConfig, ValueMode, WebrtcConfig, WebrtcMode,
    };
    use crate::models::profile::{LaunchOptions, NewProfile};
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
    async fn online_sqlite_backup_and_pending_restore_roundtrip() {
        let root = tempdir().unwrap();
        let paths = AppPaths::from_user_data(root.path());
        paths.ensure_all_dirs().unwrap();

        let (db, _) = Database::open(&paths.database_file).unwrap();
        let secrets = Arc::new(TestSecretBox);
        let repos = Arc::new(Repositories::new(db, secrets, None, None).unwrap());

        let profile_id = Uuid::new_v4().to_string();
        repos
            .profiles
            .insert_many(&[NewProfile {
                id: profile_id.clone(),
                name: "Backup Test".to_string(),
                group_id: None,
                proxy_id: None,
                tag_ids: vec![],
                extension_ids: vec![],
                color: None,
                notes: "important".to_string(),
                browser: BrowserKind::Ungoogled,
                os: OsName::Linux,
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

        // Create profile data & caches + extension (.staging should be excluded)
        let pdir = paths.profiles_dir.join(&profile_id);
        fs::create_dir_all(pdir.join("Default/Cache")).unwrap();
        fs::write(pdir.join("Default/Preferences"), br#"{"kept":true}"#).unwrap();
        fs::write(pdir.join("Default/Cache/junk.bin"), b"junk").unwrap();

        fs::create_dir_all(paths.extensions_dir.join("ext1/1.0")).unwrap();
        fs::create_dir_all(paths.extensions_dir.join(".staging/tmp")).unwrap();
        fs::write(paths.extensions_dir.join("ext1/1.0/manifest.json"), b"{}").unwrap();
        fs::write(paths.extensions_dir.join(".staging/tmp/x"), b"x").unwrap();

        let deps = BackupDeps::with_defaults(paths.clone(), repos.clone());
        let service = BackupService::new(deps);
        let job = JobContext::noop("b1", crate::models::jobs::JobKind::Backup);

        let result = service
            .run_backup(
                &BackupRunInput {
                    job_id: "b1".to_string(),
                    include_profiles: true,
                },
                &job,
            )
            .await
            .unwrap();
        assert_eq!(result.profiles, 1);
        assert!(result.skipped.is_empty());

        let backup_file = paths.backups_dir.join(&result.file_name);
        let candidate = service.pick_restore(&backup_file).unwrap();
        assert_eq!(candidate.profiles, 1);
        assert!(!candidate.other_machine);

        // Mutate DB and files, then prepare + apply pending restore
        repos.profiles.delete_many(&[profile_id.clone()]).unwrap();
        fs::remove_dir_all(&pdir).unwrap();
        assert!(repos.profiles.get(&profile_id).unwrap().is_none());

        service.prepare_restore(&candidate.token).unwrap();
        assert!(pending_restore_marker_file(&paths).exists());

        // Drop DB connection before restoring (simulates next boot before DB open)
        drop(service);
        drop(repos);

        let applied = apply_pending_restore(&paths, &Logger::silent()).unwrap();
        assert!(applied);
        assert!(!pending_restore_marker_file(&paths).exists());

        let (restored_db, _) = Database::open(&paths.database_file).unwrap();
        let restored_repos =
            Repositories::new(restored_db, Arc::new(TestSecretBox), None, None).unwrap();
        let restored_profile = restored_repos.profiles.get(&profile_id).unwrap().unwrap();
        assert_eq!(restored_profile.name, "Backup Test");
        assert!(pdir.join("Default/Preferences").exists());
        assert!(!pdir.join("Default/Cache/junk.bin").exists());
        assert!(paths.extensions_dir.join("ext1/1.0/manifest.json").exists());
        assert!(!paths.extensions_dir.join(".staging").exists());
    }
}
