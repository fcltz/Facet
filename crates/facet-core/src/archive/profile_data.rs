use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::error::AppResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileDataMode {
    Portable,
    Backup,
}

const CACHE_DIRS: &[&str] = &[
    "cache",
    "code cache",
    "gpucache",
    "dawngraphitecache",
    "dawnwebgpucache",
    "graphitedawncache",
    "grshadercache",
    "shadercache",
    "blob_storage",
    "download service",
    "sessions",
    "sessions_encrypted",
];

const SERVICE_WORKER_CACHES: &[&str] = &["cachestorage", "scriptcache"];
const WORK_FILES: &[&str] = &["lock", "log", "log.old", "lockfile"];
const PORTABLE_EXCLUDED: &[&str] = &[
    "network/cookies",
    "login data",
    "login data for account",
];

/// Filters profile data directory entries according to `ProfileDataMode`.
///
/// - Root allows only `Local State` (file) and `Default/` (directory).
/// - Excludes Chromium caches, lock/log files, and `*-journal` files.
/// - In `Portable` mode, also excludes DPAPI-encrypted `Network/Cookies`,
///   `Login Data`, and `Login Data For Account`.
pub fn should_include_profile_entry(
    segments: &[String],
    is_dir: bool,
    mode: ProfileDataMode,
) -> bool {
    let Some((top, rest)) = segments.split_first() else {
        return false;
    };
    if rest.is_empty() {
        return if is_dir {
            top.eq_ignore_ascii_case("Default")
        } else {
            top.eq_ignore_ascii_case("Local State")
        };
    }
    if !top.eq_ignore_ascii_case("Default") {
        return false;
    }

    let name_lower = segments.last().map(|s| s.to_ascii_lowercase()).unwrap_or_default();
    if !is_dir && (WORK_FILES.contains(&name_lower.as_str()) || name_lower.ends_with("-journal")) {
        return false;
    }
    if is_dir && rest.len() == 1 && CACHE_DIRS.contains(&name_lower.as_str()) {
        return false;
    }
    if is_dir
        && rest.len() == 2
        && rest[0].eq_ignore_ascii_case("Service Worker")
        && SERVICE_WORKER_CACHES.contains(&name_lower.as_str())
    {
        return false;
    }
    if mode == ProfileDataMode::Portable && !is_dir {
        let rel_lower = rest
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join("/");
        if PORTABLE_EXCLUDED.contains(&rel_lower.as_str()) {
            return false;
        }
    }
    true
}

/// Removes `os_crypt` from Chromium's `Local State` JSON so profiles remain portable
/// across Windows <-> Linux <-> macOS without DPAPI/keychain decryption errors.
pub fn sanitize_local_state(raw: &[u8]) -> Option<Vec<u8>> {
    let mut parsed: Value = serde_json::from_slice(raw).ok()?;
    let map = parsed.as_object_mut()?;
    map.remove("os_crypt");
    serde_json::to_vec(&parsed).ok()
}

/// Sanitizes an imported/pulled profile directory in place:
/// strips `os_crypt` from `Local State` (or removes it if invalid JSON) and deletes
/// DPAPI-bound cookie/password databases.
pub fn sanitize_imported_profile(directory: &Path) -> AppResult<()> {
    let local_state = directory.join("Local State");
    if local_state.exists() {
        let raw = fs::read(&local_state)?;
        if let Some(clean) = sanitize_local_state(&raw) {
            fs::write(&local_state, clean)?;
        } else {
            let _ = fs::remove_file(&local_state);
        }
    }

    let default_dir = directory.join("Default");
    let to_remove = [
        default_dir.join("Network").join("Cookies"),
        default_dir.join("Network").join("Cookies-journal"),
        default_dir.join("Login Data"),
        default_dir.join("Login Data-journal"),
        default_dir.join("Login Data For Account"),
        default_dir.join("Login Data For Account-journal"),
    ];
    for path in to_remove {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn segs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn filters_root_caches_locks_and_portable_secrets() {
        assert!(should_include_profile_entry(&segs(&["Local State"]), false, ProfileDataMode::Portable));
        assert!(should_include_profile_entry(&segs(&["Default"]), true, ProfileDataMode::Portable));
        assert!(!should_include_profile_entry(&segs(&["Crashpad"]), true, ProfileDataMode::Backup));
        assert!(!should_include_profile_entry(&segs(&["First Run"]), false, ProfileDataMode::Backup));

        // Caches excluded in both modes
        for dir in ["Cache", "Code Cache", "GPUCache", "Sessions", "Sessions_encrypted", "GrShaderCache"] {
            assert!(!should_include_profile_entry(&segs(&["Default", dir]), true, ProfileDataMode::Backup));
            assert!(!should_include_profile_entry(&segs(&["Default", dir]), true, ProfileDataMode::Portable));
        }
        assert!(!should_include_profile_entry(
            &segs(&["Default", "Service Worker", "CacheStorage"]),
            true,
            ProfileDataMode::Backup
        ));
        assert!(!should_include_profile_entry(
            &segs(&["Default", "Service Worker", "ScriptCache"]),
            true,
            ProfileDataMode::Portable
        ));
        assert!(should_include_profile_entry(
            &segs(&["Default", "Service Worker", "Database"]),
            true,
            ProfileDataMode::Portable
        ));

        // Lock and journal files excluded
        for f in ["LOCK", "LOG", "LOG.old", "lockfile", "History-journal"] {
            assert!(!should_include_profile_entry(&segs(&["Default", f]), false, ProfileDataMode::Backup));
        }

        // Cookies / Login Data kept in Backup, excluded in Portable
        assert!(should_include_profile_entry(
            &segs(&["Default", "Network", "Cookies"]),
            false,
            ProfileDataMode::Backup
        ));
        assert!(!should_include_profile_entry(
            &segs(&["Default", "Network", "Cookies"]),
            false,
            ProfileDataMode::Portable
        ));
        assert!(!should_include_profile_entry(
            &segs(&["Default", "Login Data"]),
            false,
            ProfileDataMode::Portable
        ));
        assert!(!should_include_profile_entry(
            &segs(&["Default", "Login Data For Account"]),
            false,
            ProfileDataMode::Portable
        ));
        assert!(should_include_profile_entry(
            &segs(&["Default", "Preferences"]),
            false,
            ProfileDataMode::Portable
        ));
    }

    #[test]
    fn sanitizes_local_state_and_imported_directory() {
        let dir = tempdir().unwrap();
        let default_dir = dir.path().join("Default");
        fs::create_dir_all(default_dir.join("Network")).unwrap();
        fs::write(
            dir.path().join("Local State"),
            r#"{"os_crypt":{"encrypted_key":"dpapi-secret"},"profile":{"info_cache":{}}}"#,
        )
        .unwrap();
        fs::write(default_dir.join("Network").join("Cookies"), b"sqlite").unwrap();
        fs::write(default_dir.join("Login Data"), b"logins").unwrap();
        fs::write(default_dir.join("Preferences"), b"{}").unwrap();

        sanitize_imported_profile(dir.path()).unwrap();

        let ls: Value = serde_json::from_slice(&fs::read(dir.path().join("Local State")).unwrap()).unwrap();
        assert!(ls.get("os_crypt").is_none());
        assert!(ls.get("profile").is_some());
        assert!(!default_dir.join("Network").join("Cookies").exists());
        assert!(!default_dir.join("Login Data").exists());
        assert!(default_dir.join("Preferences").exists());
    }
}
