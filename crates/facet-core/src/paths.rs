use std::path::{Path, PathBuf};

use crate::constants::APP_DATA_DIRECTORY;
use crate::error::{AppError, AppResult};

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub user_data: PathBuf,
    pub data_dir: PathBuf,
    pub database_file: PathBuf,
    pub settings_file: PathBuf,
    pub profiles_dir: PathBuf,
    pub extensions_dir: PathBuf,
    pub identity_dir: PathBuf,
    pub backups_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub temp_dir: PathBuf,
    pub browsers_dir: PathBuf,
}

impl AppPaths {
    /// Resolves userData directory from `FACET_USER_DATA_DIR`, or platform default:
    /// `%APPDATA%\Facet` on Windows, `$XDG_CONFIG_HOME/Facet` or `~/.config/Facet` on Linux/macOS.
    pub fn resolve_default() -> AppResult<Self> {
        if let Ok(override_dir) = std::env::var("FACET_USER_DATA_DIR") {
            let trimmed = override_dir.trim();
            if !trimmed.is_empty() {
                return Ok(Self::from_user_data(PathBuf::from(trimmed)));
            }
        }
        let user_data = default_user_data_dir()?;
        Ok(Self::from_user_data(user_data))
    }

    pub fn from_user_data(user_data: impl AsRef<Path>) -> Self {
        let user_data = user_data.as_ref().to_path_buf();
        let data_dir = user_data.join("data");
        Self {
            database_file: data_dir.join("facet.sqlite"),
            settings_file: data_dir.join("settings.json"),
            profiles_dir: user_data.join("profiles"),
            extensions_dir: user_data.join("extensions"),
            identity_dir: user_data.join("identity"),
            backups_dir: user_data.join("backups"),
            logs_dir: user_data.join("logs"),
            temp_dir: user_data.join("tmp"),
            browsers_dir: user_data.join("browsers"),
            data_dir,
            user_data,
        }
    }

    pub fn ensure_base_dirs(&self) -> AppResult<()> {
        for dir in [&self.data_dir, &self.logs_dir] {
            std::fs::create_dir_all(dir)?;
        }
        Ok(())
    }

    pub fn ensure_all_dirs(&self) -> AppResult<()> {
        for dir in [
            &self.data_dir,
            &self.profiles_dir,
            &self.extensions_dir,
            &self.identity_dir,
            &self.backups_dir,
            &self.logs_dir,
            &self.temp_dir,
            &self.browsers_dir,
        ] {
            std::fs::create_dir_all(dir)?;
        }
        Ok(())
    }
}

#[cfg(windows)]
fn default_user_data_dir() -> AppResult<PathBuf> {
    if let Ok(appdata) = std::env::var("APPDATA") {
        let trimmed = appdata.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join(APP_DATA_DIRECTORY));
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let trimmed = profile.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed)
                .join("AppData")
                .join("Roaming")
                .join(APP_DATA_DIRECTORY));
        }
    }
    Err(AppError::io(
        "Não foi possível resolver %APPDATA% para a pasta de dados do Facet",
    ))
}

#[cfg(not(windows))]
fn default_user_data_dir() -> AppResult<PathBuf> {
    let xdg_config = std::env::var("XDG_CONFIG_HOME").ok();
    let xdg_data = std::env::var("XDG_DATA_HOME").ok();
    let home = std::env::var("HOME").ok();
    resolve_linux_user_data_dir(
        xdg_config.as_deref(),
        xdg_data.as_deref(),
        home.as_deref(),
    )
}

#[cfg(not(windows))]
fn non_empty_env(val: Option<&str>) -> Option<&str> {
    val.map(str::trim).filter(|s| !s.is_empty())
}

#[cfg(not(windows))]
fn has_existing_facet_data(dir: &Path) -> bool {
    let data = dir.join("data");
    data.join("facet.sqlite").is_file() || data.join("secret.key").is_file()
}

#[cfg(not(windows))]
fn resolve_linux_user_data_dir(
    xdg_config_home: Option<&str>,
    xdg_data_home: Option<&str>,
    home: Option<&str>,
) -> AppResult<PathBuf> {
    let primary = if let Some(xdg) = non_empty_env(xdg_config_home) {
        Some(PathBuf::from(xdg).join(APP_DATA_DIRECTORY))
    } else {
        non_empty_env(home).map(|h| PathBuf::from(h).join(".config").join(APP_DATA_DIRECTORY))
    };

    if let Some(ref primary_dir) = primary {
        if primary_dir.join("data").join("facet.sqlite").is_file() {
            return Ok(primary_dir.clone());
        }
    }

    let mut legacy_candidates = Vec::new();
    if let Some(xdg_data) = non_empty_env(xdg_data_home) {
        legacy_candidates.push(PathBuf::from(xdg_data).join("facet"));
    }
    if let Some(h) = non_empty_env(home) {
        legacy_candidates.push(PathBuf::from(h).join(".local").join("share").join("facet"));
    }
    if let Some(xdg_data) = non_empty_env(xdg_data_home) {
        legacy_candidates.push(PathBuf::from(xdg_data).join(APP_DATA_DIRECTORY));
    }
    if let Some(h) = non_empty_env(home) {
        legacy_candidates.push(
            PathBuf::from(h)
                .join(".local")
                .join("share")
                .join(APP_DATA_DIRECTORY),
        );
        legacy_candidates.push(PathBuf::from(h).join(".config").join("facet"));
    }

    for candidate in legacy_candidates {
        if has_existing_facet_data(&candidate) {
            return Ok(candidate);
        }
    }

    primary.ok_or_else(|| {
        AppError::io(
            "Não foi possível resolver $XDG_CONFIG_HOME ou $HOME para a pasta de dados do Facet",
        )
    })
}

#[cfg(all(test, not(windows)))]
mod linux_path_tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn linux_paths_prefer_new_if_populated_else_existing_legacy() {
        let tmp = TempDir::new().unwrap();
        let xdg_cfg = tmp.path().join("cfg");
        let home = tmp.path().join("home");
        let legacy = home.join(".local").join("share").join("facet");
        let new_dir = xdg_cfg.join(APP_DATA_DIRECTORY);

        // Clean install -> new default
        let resolved = resolve_linux_user_data_dir(
            Some(xdg_cfg.to_str().unwrap()),
            None,
            Some(home.to_str().unwrap()),
        )
        .unwrap();
        assert_eq!(resolved, new_dir);

        // Existing legacy data (sqlite or secret.key) -> legacy dir
        std::fs::create_dir_all(legacy.join("data")).unwrap();
        std::fs::write(legacy.join("data").join("secret.key"), [1u8; 32]).unwrap();
        let resolved_legacy = resolve_linux_user_data_dir(
            Some(xdg_cfg.to_str().unwrap()),
            None,
            Some(home.to_str().unwrap()),
        )
        .unwrap();
        assert_eq!(resolved_legacy, legacy);

        // Once new dir has facet.sqlite -> new dir wins
        std::fs::create_dir_all(new_dir.join("data")).unwrap();
        std::fs::write(new_dir.join("data").join("facet.sqlite"), b"").unwrap();
        let resolved_new = resolve_linux_user_data_dir(
            Some(xdg_cfg.to_str().unwrap()),
            None,
            Some(home.to_str().unwrap()),
        )
        .unwrap();
        assert_eq!(resolved_new, new_dir);
    }
}
