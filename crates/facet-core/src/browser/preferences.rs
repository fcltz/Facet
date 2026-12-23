use std::collections::HashSet;
use std::fs;
use std::path::Path;

use serde_json::{Map, Value};
use uuid::Uuid;

use crate::constants::FACET_EXTENSION_ID;
use crate::error::{AppError, AppResult};
use crate::logger::Logger;

const LEGACY_SESSION_FILES: &[&str] = &[
    "Current Session",
    "Current Tabs",
    "Last Session",
    "Last Tabs",
];

const PDF_MARK: &str = "facet_pdf_download";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebrtcPolicy {
    Default,
    DisableNonProxiedUdp,
}

impl WebrtcPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::DisableNonProxiedUdp => "disable_non_proxied_udp",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PreferenceOptions {
    pub webrtc_policy: Option<WebrtcPolicy>,
    pub block_geolocation: Option<bool>,
    pub identity_extension_id: Option<String>,
    pub facet_extension: bool,
    pub pdf_viewer: Option<bool>,
}

fn same_canonical_path(a: &Path, b: &Path) -> bool {
    let Ok(ca) = fs::canonicalize(a) else {
        return false;
    };
    let Ok(cb) = fs::canonicalize(b) else {
        return false;
    };
    ca == cb
}

fn merge_maps(target: &mut Map<String, Value>, patch: &Map<String, Value>) {
    for (key, value) in patch {
        if let Value::Object(patch_obj) = value {
            if !matches!(target.get(key), Some(Value::Object(_))) {
                target.insert(key.clone(), Value::Object(Map::new()));
            }
            if let Some(Value::Object(target_obj)) = target.get_mut(key) {
                merge_maps(target_obj, patch_obj);
            }
        } else {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn ensure_not_symlink_file(path: &Path) -> AppResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(AppError::io(format!(
                    "Arquivo de preferências inválido ou link: {}",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Merges `patch` into a Chromium JSON preferences file (preserving `.facet-backup`),
/// applies an optional `edit` closure, and writes atomically via temp + rename.
pub fn patch_preferences<F>(
    file: &Path,
    patch: &Map<String, Value>,
    logger: &Logger,
    edit: Option<F>,
) -> AppResult<()>
where
    F: FnOnce(&mut Map<String, Value>),
{
    let parent = file
        .parent()
        .ok_or_else(|| AppError::io("Caminho de preferências sem diretório pai"))?;
    fs::create_dir_all(parent)?;
    if !same_canonical_path(parent, parent) {
        return Err(AppError::io(
            "A pasta de preferências não pode atravessar um link",
        ));
    }
    let parent_meta = fs::symlink_metadata(parent)?;
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
        return Err(AppError::io(
            "A pasta de preferências não pode ser um link simbólico",
        ));
    }

    let backup_path = Path::new(&format!("{}.facet-backup", file.display())).to_path_buf();
    ensure_not_symlink_file(file)?;
    ensure_not_symlink_file(&backup_path)?;

    let mut current = Map::new();
    if file.exists() {
        let raw = fs::read_to_string(file)?;
        fs::copy(file, &backup_path)?;
        match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(obj)) => {
                current = obj;
            }
            Ok(_) | Err(_) => {
                let ts = chrono::Utc::now().timestamp_millis();
                let corrupt_path = format!("{}.corrupt-{ts}", file.display());
                let _ = fs::copy(file, &corrupt_path);
                logger.warn(format!(
                    "Preferências inválidas preservadas antes de reconstruir: {}",
                    file.display()
                ));
            }
        }
    }

    merge_maps(&mut current, patch);
    if let Some(f) = edit {
        f(&mut current);
    }

    let tmp_path = parent.join(format!(
        "{}.{}.tmp",
        file.file_name().and_then(|n| n.to_str()).unwrap_or("prefs"),
        Uuid::new_v4()
    ));
    let serialized = serde_json::to_string(&Value::Object(current))?;
    fs::write(&tmp_path, serialized)?;
    fs::rename(&tmp_path, file)?;
    Ok(())
}

/// Removes Chromium's native session files so tabs do not duplicate when restored via CDP.
/// Only deletes regular files (never symlinks).
pub fn clear_native_session(directory: &Path) -> AppResult<()> {
    let profile_dir = directory.join("Default");
    if !profile_dir.exists() {
        return Ok(());
    }
    let dir_meta = fs::symlink_metadata(&profile_dir)?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(AppError::io(
            "A pasta do perfil não pode atravessar um link",
        ));
    }

    let remove_regular_file = |file: &Path| -> AppResult<()> {
        match fs::symlink_metadata(file) {
            Ok(meta) => {
                if meta.is_file() && !meta.file_type().is_symlink() {
                    fs::remove_file(file)?;
                }
                Ok(())
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    };

    let sessions_dir = profile_dir.join("Sessions");
    if let Ok(meta) = fs::symlink_metadata(&sessions_dir) {
        if meta.is_dir() && !meta.file_type().is_symlink() {
            for entry in fs::read_dir(&sessions_dir)? {
                let entry = entry?;
                remove_regular_file(&entry.path())?;
            }
        }
    }

    for name in LEGACY_SESSION_FILES {
        remove_regular_file(&profile_dir.join(name))?;
    }
    Ok(())
}

/// Prepares `Local State` and `Default/Preferences` for Ungoogled Chromium before launch.
pub fn prepare_preferences(
    directory: &Path,
    languages: &[String],
    logger: &Logger,
    options: &PreferenceOptions,
) -> AppResult<()> {
    let identity = options.identity_extension_id.as_deref();
    let mut pin: Vec<String> = Vec::new();
    if let Some(id) = identity {
        pin.push(id.to_string());
    }
    let mut unpin: Vec<String> = Vec::new();
    if options.facet_extension {
        pin.push(FACET_EXTENSION_ID.to_string());
    } else {
        unpin.push(FACET_EXTENSION_ID.to_string());
    }

    let mut local_state = Map::new();
    let mut background_mode = Map::new();
    background_mode.insert("enabled".to_string(), Value::Bool(false));
    local_state.insert("background_mode".to_string(), Value::Object(background_mode));
    patch_preferences::<fn(&mut Map<String, Value>)>(
        &directory.join("Local State"),
        &local_state,
        logger,
        None,
    )?;

    let mut profile_patch = Map::new();

    let mut browser_map = Map::new();
    browser_map.insert("check_default_browser".to_string(), Value::Bool(false));
    profile_patch.insert("browser".to_string(), Value::Object(browser_map));

    if identity.is_some() {
        let mut bookmark_bar = Map::new();
        bookmark_bar.insert("show_tab_groups".to_string(), Value::Bool(false));
        profile_patch.insert("bookmark_bar".to_string(), Value::Object(bookmark_bar));
    }

    let mut intl = Map::new();
    intl.insert(
        "accept_languages".to_string(),
        Value::String(languages.join(",")),
    );
    profile_patch.insert("intl".to_string(), Value::Object(intl));

    if let Some(policy) = options.webrtc_policy {
        let mut webrtc = Map::new();
        webrtc.insert(
            "ip_handling_policy".to_string(),
            Value::String(policy.as_str().to_string()),
        );
        profile_patch.insert("webrtc".to_string(), Value::Object(webrtc));
    }

    let mut content_settings = Map::new();
    if let Some(block_geo) = options.block_geolocation {
        content_settings.insert(
            "geolocation".to_string(),
            Value::Number((if block_geo { 2 } else { 3 }).into()),
        );
    }
    let mut profile_map = Map::new();
    profile_map.insert(
        "default_content_setting_values".to_string(),
        Value::Object(content_settings),
    );
    profile_patch.insert("profile".to_string(), Value::Object(profile_map));

    patch_preferences(
        &directory.join("Default").join("Preferences"),
        &profile_patch,
        logger,
        Some(|current: &mut Map<String, Value>| {
            pin_extensions(current, &pin, &unpin);
            set_pdf_viewer(current, options.pdf_viewer);
            ungoogled_cookie_controls(current);
        }),
    )?;

    Ok(())
}

/// Ungoogled Chromium blocks third-party cookies by default; if not already set by the user,
/// default `cookie_controls_mode` to `2` (block third-party cookies in Incognito only).
pub fn ungoogled_cookie_controls(preferences: &mut Map<String, Value>) {
    if !matches!(preferences.get("profile"), Some(Value::Object(_))) {
        preferences.insert("profile".to_string(), Value::Object(Map::new()));
    }
    if let Some(Value::Object(profile)) = preferences.get_mut("profile") {
        if !profile.contains_key("cookie_controls_mode") {
            profile.insert("cookie_controls_mode".to_string(), Value::Number(2.into()));
        }
    }
}

pub fn set_pdf_viewer(preferences: &mut Map<String, Value>, viewer: Option<bool>) {
    let Some(enabled) = viewer else {
        return;
    };
    let mut plugins = match preferences.get("plugins") {
        Some(Value::Object(obj)) => obj.clone(),
        _ => Map::new(),
    };
    if !enabled {
        plugins.insert("always_open_pdf_externally".to_string(), Value::Bool(true));
        preferences.insert("plugins".to_string(), Value::Object(plugins));
        preferences.insert(PDF_MARK.to_string(), Value::Bool(true));
    } else if preferences.get(PDF_MARK) == Some(&Value::Bool(true)) {
        plugins.insert("always_open_pdf_externally".to_string(), Value::Bool(false));
        preferences.insert("plugins".to_string(), Value::Object(plugins));
        preferences.remove(PDF_MARK);
    }
}

/// Pins `pin` extensions in order at the start of `extensions.pinned_extensions`, removing
/// `unpin`, while preserving any user-pinned extensions afterwards.
pub fn pin_extensions(preferences: &mut Map<String, Value>, pin: &[String], unpin: &[String]) {
    let current: Vec<String> = preferences
        .get("extensions")
        .and_then(|e| e.get("pinned_extensions"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let managed: HashSet<&str> = pin
        .iter()
        .chain(unpin.iter())
        .map(String::as_str)
        .collect();
    if pin.is_empty() && !current.iter().any(|v| managed.contains(v.as_str())) {
        return;
    }

    if !matches!(preferences.get("extensions"), Some(Value::Object(_))) {
        preferences.insert("extensions".to_string(), Value::Object(Map::new()));
    }

    let mut next: Vec<Value> = pin.iter().map(|s| Value::String(s.clone())).collect();
    for item in current {
        if !managed.contains(item.as_str()) {
            next.push(Value::String(item));
        }
    }

    if let Some(Value::Object(ext)) = preferences.get_mut("extensions") {
        ext.insert("pinned_extensions".to_string(), Value::Array(next));
    }
}
