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
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join(APP_DATA_DIRECTORY));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed)
                .join(".config")
                .join(APP_DATA_DIRECTORY));
        }
    }
    Err(AppError::io(
        "Não foi possível resolver $XDG_CONFIG_HOME ou $HOME para a pasta de dados do Facet",
    ))
}
