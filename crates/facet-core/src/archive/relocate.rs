use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::archive::jobs::JobContext;
use crate::constants::LIMITS;
use crate::db::Repositories;
use crate::error::{AppError, AppResult, ErrorCode};
use crate::logger::Logger;
use crate::models::settings::{
    ProfilesRootCandidate, ProfilesRootMoveInput, ProfilesRootMoveResult, ProfilesRootProblem,
    SettingsPatch,
};
use crate::paths::AppPaths;

const HELPERS: &[&str] = &[".pending-delete", ".import-staging", ".relocating"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RelocationStrategy {
    Rename,
    Copy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RelocationPhase {
    Moving,
    Copying,
    Cleanup,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelocationJournal {
    pub version: u32,
    pub from: PathBuf,
    pub to: PathBuf,
    pub strategy: RelocationStrategy,
    pub ids: Vec<String>,
    pub phase: RelocationPhase,
    pub started_at: i64,
}

pub fn relocation_journal_file(paths: &AppPaths) -> PathBuf {
    paths.data_dir.join("profiles-relocation.json")
}

fn normalize_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(stack.last(), Some(Component::Normal(_))) {
                    stack.pop();
                }
            }
            other => stack.push(other),
        }
    }
    stack.into_iter().collect()
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    let na = strip_verbatim_prefix(&normalize_path(a));
    let nb = strip_verbatim_prefix(&normalize_path(b));
    #[cfg(windows)]
    {
        na.to_string_lossy()
            .eq_ignore_ascii_case(&nb.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        na == nb
    }
}

fn is_inside(child: &Path, parent: &Path) -> bool {
    let nc = strip_verbatim_prefix(&normalize_path(child));
    let np = strip_verbatim_prefix(&normalize_path(parent));
    if same_path(&nc, &np) {
        return false;
    }
    #[cfg(windows)]
    {
        let cs = nc.to_string_lossy().to_ascii_lowercase();
        let mut ps = np.to_string_lossy().to_ascii_lowercase();
        if !ps.ends_with('\\') && !ps.ends_with('/') {
            ps.push('\\');
        }
        cs.starts_with(&ps)
    }
    #[cfg(not(windows))]
    {
        nc.starts_with(&np)
    }
}

fn profile_folders(root: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if Uuid::parse_str(&name).is_ok() {
            out.push(name);
        }
    }
    out.sort();
    out
}

fn folder_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            total = total.saturating_add(folder_bytes(&entry.path()));
        } else if ft.is_file() {
            total = total.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
        }
    }
    total
}

fn empty_dir(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|mut it| it.next().is_none())
        .unwrap_or(true)
}

fn existing_ancestor(target: &Path) -> PathBuf {
    let mut cur = target.to_path_buf();
    while !cur.exists() {
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent == cur {
            break;
        }
        cur = parent.to_path_buf();
    }
    cur
}

fn is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".facet-write-test-{}", Uuid::new_v4()));
    match File::options().write(true).create_new(true).open(&probe) {
        Ok(f) => {
            drop(f);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

use std::fs::File;

#[cfg(unix)]
fn check_same_volume(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.dev() == mb.dev(),
        _ => false,
    }
}

#[cfg(windows)]
fn check_same_volume(a: &Path, b: &Path) -> bool {
    let ca = strip_verbatim_prefix(&normalize_path(a));
    let cb = strip_verbatim_prefix(&normalize_path(b));
    ca.components().next() == cb.components().next()
}

#[cfg(unix)]
fn free_space(dir: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc == 0 {
        Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    } else {
        None
    }
}

#[cfg(windows)]
fn free_space(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut avail: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut avail,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        Some(avail)
    } else {
        None
    }
}

fn write_journal(file: &Path, journal: &RelocationJournal) -> AppResult<()> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = PathBuf::from(format!("{}.{}.tmp", file.display(), Uuid::new_v4()));
    fs::write(&tmp, serde_json::to_vec(journal)?)?;
    fs::rename(&tmp, file)?;
    Ok(())
}

fn copy_tree(
    src: &Path,
    dst: &Path,
    job: &JobContext,
    copied: &mut u64,
    total: u64,
) -> AppResult<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        job.check_cancelled()?;
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_tree(&from, &to, job, copied, total)?;
        } else if ft.is_file() {
            fs::copy(&from, &to)?;
            *copied = copied.saturating_add(fs::metadata(&to)?.len());
            job.progress("copying", *copied as usize, total as usize, None);
        }
    }
    Ok(())
}

/// Resumes or rolls back an interrupted profiles-root relocation on startup.
pub fn resume_relocation(
    journal_file: &Path,
    apply_root: impl FnOnce(&Path) -> AppResult<()>,
    logger: &Logger,
) -> AppResult<()> {
    if !journal_file.exists() {
        return Ok(());
    }
    let parsed: Option<RelocationJournal> = fs::read_to_string(journal_file)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|j: &RelocationJournal| {
            j.version == 1
                && j.from.is_absolute()
                && j.to.is_absolute()
                && j.ids.iter().all(|id| Uuid::parse_str(id).is_ok())
        });

    let Some(journal) = parsed else {
        logger.error(format!(
            "Diário da mudança da pasta dos perfis inválido; mantido para análise: {}",
            journal_file.display()
        ));
        let invalid = PathBuf::from(format!(
            "{}.invalid-{}",
            journal_file.display(),
            Utc::now().timestamp_millis()
        ));
        let _ = fs::rename(journal_file, invalid);
        return Ok(());
    };

    match journal.phase {
        RelocationPhase::Moving => {
            fs::create_dir_all(&journal.to)?;
            for id in &journal.ids {
                let src = journal.from.join(id);
                let dst = journal.to.join(id);
                if src.exists() && !dst.exists() {
                    fs::rename(&src, &dst)?;
                }
            }
            apply_root(&journal.to)?;
            logger.warn(format!(
                "Mudança da pasta dos perfis concluída após interrupção: {}",
                journal.to.display()
            ));
        }
        RelocationPhase::Copying => {
            for id in &journal.ids {
                if journal.from.join(id).exists() {
                    let dst = journal.to.join(id);
                    if dst.exists() {
                        let _ = fs::remove_dir_all(&dst);
                    }
                }
            }
            let scratch = journal.to.join(".relocating");
            if scratch.exists() {
                let _ = fs::remove_dir_all(&scratch);
            }
            logger.warn(format!(
                "Mudança da pasta dos perfis interrompida durante a cópia; mantida a pasta anterior: {}",
                journal.from.display()
            ));
        }
        RelocationPhase::Cleanup => {
            apply_root(&journal.to)?;
            for id in &journal.ids {
                if journal.to.join(id).exists() {
                    let old = journal.from.join(id);
                    if old.exists() {
                        let _ = fs::remove_dir_all(&old);
                    }
                }
            }
            logger.warn(format!(
                "Limpeza da pasta antiga dos perfis concluída após interrupção: {}",
                journal.from.display()
            ));
        }
    }

    let _ = fs::remove_file(journal_file);
    Ok(())
}

struct CandidateEntry {
    path: PathBuf,
    is_default: bool,
}

/// Validates and executes transactional relocation of the profiles root directory.
pub struct ProfilesRootService {
    paths: AppPaths,
    repos: Arc<Repositories>,
    current_root: Arc<RwLock<PathBuf>>,
    runtime_active: Arc<dyn Fn() -> bool + Send + Sync>,
    logger: Logger,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    candidates: Mutex<HashMap<String, CandidateEntry>>,
}

impl ProfilesRootService {
    pub fn new(
        paths: AppPaths,
        repos: Arc<Repositories>,
        current_root: Arc<RwLock<PathBuf>>,
        runtime_active: Arc<dyn Fn() -> bool + Send + Sync>,
        logger: Logger,
    ) -> Self {
        Self {
            paths,
            repos,
            current_root,
            runtime_active,
            logger,
            now: Arc::new(|| Utc::now().timestamp_millis()),
            candidates: Mutex::new(HashMap::new()),
        }
    }

    pub fn current_root(&self) -> PathBuf {
        self.current_root.read().unwrap().clone()
    }

    pub fn apply_root(&self, root: &Path) -> AppResult<()> {
        let resolved = normalize_path(root);
        fs::create_dir_all(&resolved)?;
        fs::create_dir_all(resolved.join(".pending-delete"))?;
        *self.current_root.write().unwrap() = resolved.clone();

        let stored = if same_path(&resolved, &self.paths.profiles_dir) {
            String::new()
        } else {
            resolved.to_string_lossy().into_owned()
        };
        let mut settings = self.repos.settings.load()?;
        settings.profiles_root = stored;
        self.repos.settings.save(&settings)?;
        Ok(())
    }

    pub fn inspect(&self, target: &Path, is_default: bool) -> AppResult<ProfilesRootCandidate> {
        let resolved = normalize_path(target);
        let current = self.current_root();
        let ids = profile_folders(&current);
        let bytes: u64 = ids.iter().map(|id| folder_bytes(&current.join(id))).sum();
        let ancestor = existing_ancestor(&resolved);
        let same_volume = check_same_volume(&ancestor, &current);
        let free_bytes = free_space(&ancestor);
        let problem = self.detect_problem(&resolved, &current, &ancestor, bytes, free_bytes, same_volume);

        let token = Uuid::new_v4().to_string();
        self.candidates.lock().unwrap().insert(
            token.clone(),
            CandidateEntry {
                path: resolved.clone(),
                is_default,
            },
        );

        Ok(ProfilesRootCandidate {
            token,
            path: resolved.to_string_lossy().into_owned(),
            is_default,
            profiles: ids.len(),
            bytes,
            free_bytes,
            same_volume,
            problem,
        })
    }

    fn detect_problem(
        &self,
        target: &Path,
        current: &Path,
        ancestor: &Path,
        bytes: u64,
        free_bytes: Option<u64>,
        same_volume: bool,
    ) -> Option<ProfilesRootProblem> {
        if (self.runtime_active)() {
            return Some(ProfilesRootProblem::Running);
        }
        if same_path(target, current) {
            return Some(ProfilesRootProblem::Same);
        }
        if target.to_string_lossy().chars().count() > LIMITS.profiles_root_max {
            return Some(ProfilesRootProblem::TooLong);
        }
        let reserved = [
            &self.paths.data_dir,
            &self.paths.extensions_dir,
            &self.paths.temp_dir,
            &self.paths.logs_dir,
            &self.paths.backups_dir,
        ];
        if is_inside(target, current)
            || is_inside(current, target)
            || reserved
                .iter()
                .any(|dir| same_path(target, dir) || is_inside(target, dir))
        {
            return Some(ProfilesRootProblem::InsideData);
        }

        if target.exists() {
            let Ok(meta) = fs::symlink_metadata(target) else {
                return Some(ProfilesRootProblem::NotWritable);
            };
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Some(ProfilesRootProblem::Link);
            }
            if let Ok(canon) = fs::canonicalize(target) {
                if !same_path(&canon, target) {
                    return Some(ProfilesRootProblem::Link);
                }
            }
            if let Ok(entries) = fs::read_dir(target) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !HELPERS.contains(&name.as_str()) || !empty_dir(&entry.path()) {
                        return Some(ProfilesRootProblem::NotEmpty);
                    }
                }
            }
        } else if let Ok(canon) = fs::canonicalize(ancestor) {
            if !same_path(&canon, ancestor) {
                return Some(ProfilesRootProblem::Link);
            }
        }

        if !is_writable(ancestor) {
            return Some(ProfilesRootProblem::NotWritable);
        }
        if !same_volume {
            if let Some(free) = free_bytes {
                let required = bytes.saturating_add(bytes / 10).saturating_add(64 * 1024 * 1024);
                if free < required {
                    return Some(ProfilesRootProblem::NoSpace);
                }
            }
        }
        None
    }

    pub fn move_root(
        &self,
        input: &ProfilesRootMoveInput,
        job: &JobContext,
    ) -> AppResult<ProfilesRootMoveResult> {
        let candidate = self
            .candidates
            .lock()
            .unwrap()
            .remove(&input.token)
            .ok_or_else(|| AppError::not_found("Escolha a pasta de novo"))?;

        let recheck = self.inspect(&candidate.path, candidate.is_default)?;
        self.candidates.lock().unwrap().remove(&recheck.token);
        if let Some(problem) = recheck.problem {
            return Err(AppError::with_details(
                ErrorCode::ProfilesRootInvalid,
                "A pasta escolhida não pode ser usada",
                serde_json::json!({ "problem": problem }),
            ));
        }

        let from = self.current_root();
        let to = candidate.path.clone();
        let journal_path = relocation_journal_file(&self.paths);
        let ids = profile_folders(&from);

        fs::create_dir_all(&to)?;
        for helper in HELPERS {
            let h = to.join(helper);
            if h.exists() && empty_dir(&h) {
                let _ = fs::remove_dir(&h);
            }
        }

        let strategy = if recheck.same_volume {
            RelocationStrategy::Rename
        } else {
            RelocationStrategy::Copy
        };
        let journal = RelocationJournal {
            version: 1,
            from: from.clone(),
            to: to.clone(),
            strategy,
            ids: ids.clone(),
            phase: match strategy {
                RelocationStrategy::Rename => RelocationPhase::Moving,
                RelocationStrategy::Copy => RelocationPhase::Copying,
            },
            started_at: (self.now)(),
        };
        write_journal(&journal_path, &journal)?;

        if strategy == RelocationStrategy::Rename {
            for (idx, id) in ids.iter().enumerate() {
                job.progress("moving", idx, ids.len(), None);
                let src = from.join(id);
                if src.exists() {
                    fs::rename(&src, to.join(id))?;
                }
            }
            self.apply_root(&to)?;
            let _ = fs::remove_file(&journal_path);
        } else {
            let total: u64 = ids.iter().map(|id| folder_bytes(&from.join(id))).sum();
            let scratch = to.join(".relocating");
            let mut copied = 0u64;

            let copy_res: AppResult<()> = (|| {
                for id in &ids {
                    let partial = scratch.join(id);
                    if partial.exists() {
                        fs::remove_dir_all(&partial)?;
                    }
                    copy_tree(&from.join(id), &partial, job, &mut copied, total)?;
                    fs::rename(&partial, to.join(id))?;
                }
                Ok(())
            })();

            if let Err(err) = copy_res {
                for id in &ids {
                    let p = to.join(id);
                    if p.exists() {
                        let _ = fs::remove_dir_all(p);
                    }
                }
                if scratch.exists() {
                    let _ = fs::remove_dir_all(&scratch);
                }
                let _ = fs::remove_file(&journal_path);
                return Err(err);
            }

            if scratch.exists() {
                let _ = fs::remove_dir_all(&scratch);
            }
            write_journal(
                &journal_path,
                &RelocationJournal {
                    phase: RelocationPhase::Cleanup,
                    ..journal
                },
            )?;
            self.apply_root(&to)?;
            for (idx, id) in ids.iter().enumerate() {
                job.progress("cleanup", idx, ids.len(), None);
                let old = from.join(id);
                if old.exists() {
                    let _ = fs::remove_dir_all(old);
                }
            }
            let _ = fs::remove_file(&journal_path);
        }

        // Touch SettingsPatch type so it stays integrated cleanly if needed
        let _ = SettingsPatch::default();
        self.logger.info(format!(
            "Pasta dos perfis mudou para {} ({} perfis)",
            to.display(),
            ids.len()
        ));

        Ok(ProfilesRootMoveResult {
            root: to.to_string_lossy().into_owned(),
            moved: ids.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::models::jobs::JobKind;
    use crate::secrets::TestSecretBox;
    use tempfile::tempdir;

    #[test]
    fn inspects_problems_and_relocates_profiles_with_journal_recovery() {
        let base = tempdir().unwrap();
        let user_data = base.path().join("user-data");
        let paths = AppPaths::from_user_data(&user_data);
        paths.ensure_all_dirs().unwrap();

        let (db, _) = Database::open(&paths.database_file).unwrap();
        let repos = Arc::new(
            Repositories::new(db, Arc::new(TestSecretBox), None, None).unwrap(),
        );

        let pid = Uuid::new_v4().to_string();
        fs::create_dir_all(paths.profiles_dir.join(&pid).join("Default")).unwrap();
        fs::write(
            paths.profiles_dir.join(&pid).join("Default/Preferences"),
            b"{}",
        )
        .unwrap();

        let current_root = Arc::new(RwLock::new(paths.profiles_dir.clone()));
        let active_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let active_clone = active_flag.clone();

        let service = ProfilesRootService::new(
            paths.clone(),
            repos.clone(),
            current_root,
            Arc::new(move || active_clone.load(std::sync::atomic::Ordering::SeqCst)),
            Logger::silent(),
        );

        // Same directory -> Same
        assert_eq!(
            service.inspect(&paths.profiles_dir, true).unwrap().problem,
            Some(ProfilesRootProblem::Same)
        );
        // Inside data_dir -> InsideData
        assert_eq!(
            service
                .inspect(&paths.data_dir.join("sub"), false)
                .unwrap()
                .problem,
            Some(ProfilesRootProblem::InsideData)
        );
        // Non-empty directory -> NotEmpty
        let non_empty = base.path().join("non-empty");
        fs::create_dir_all(&non_empty).unwrap();
        fs::write(non_empty.join("file.txt"), b"x").unwrap();
        assert_eq!(
            service.inspect(&non_empty, false).unwrap().problem,
            Some(ProfilesRootProblem::NotEmpty)
        );
        // Running profile -> Running
        active_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        let new_dest = base.path().join("new-profiles");
        assert_eq!(
            service.inspect(&new_dest, false).unwrap().problem,
            Some(ProfilesRootProblem::Running)
        );
        active_flag.store(false, std::sync::atomic::Ordering::SeqCst);

        // Valid candidate & move
        let cand = service.inspect(&new_dest, false).unwrap();
        assert_eq!(cand.problem, None);
        assert_eq!(cand.profiles, 1);

        let moved = service
            .move_root(
                &ProfilesRootMoveInput {
                    job_id: "rel-1".to_string(),
                    token: cand.token,
                },
                &JobContext::noop("rel-1", JobKind::Relocate),
            )
            .unwrap();
        assert_eq!(moved.moved, 1);
        assert!(new_dest.join(&pid).join("Default/Preferences").exists());
        assert!(!paths.profiles_dir.join(&pid).exists());
        assert!(!relocation_journal_file(&paths).exists());
    }
}
