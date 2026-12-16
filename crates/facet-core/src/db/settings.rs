use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use crate::db::Database;
use crate::error::AppResult;
use crate::models::settings::{AppSettings, SettingsPatch};

pub struct SettingsRepository {
    db: Arc<Database>,
}

impl SettingsRepository {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    /// Initializes the `settings` table, importing legacy `settings.json` once if present.
    pub fn init(
        &self,
        legacy_file: Option<&Path>,
        initial: Option<&SettingsPatch>,
    ) -> AppResult<()> {
        let now = Utc::now().timestamp_millis();
        self.db.with_tx(|tx| {
            let has_key = |k: &str| -> rusqlite::Result<bool> {
                tx.query_row("SELECT 1 FROM settings WHERE key = ?1", params![k], |_| Ok(()))
                    .optional()
                    .map(|opt| opt.is_some())
            };

            if !has_key("_legacyImported")? {
                let mut settings = if let Some(path) = legacy_file.filter(|p| p.exists()) {
                    let mut loaded = load_legacy_json(path);
                    loaded.onboarding_completed = true;
                    loaded
                } else {
                    let mut base = AppSettings::default();
                    if let Some(patch) = initial {
                        apply_patch(&mut base, patch);
                    }
                    base
                };
                // Normalize legacy values if needed
                let _ = &mut settings;
                let map = serde_json::to_value(&settings)?
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                for (k, v) in map {
                    let json_str = serde_json::to_string(&v)?;
                    tx.execute(
                        "INSERT OR IGNORE INTO settings (key, value, updated_at) VALUES (?1, ?2, ?3)",
                        params![k, json_str, now],
                    )?;
                }
                tx.execute(
                    "INSERT OR IGNORE INTO settings (key, value, updated_at) VALUES ('_legacyImported', 'true', ?1)",
                    params![now],
                )?;
            } else if !has_key("onboardingCompleted")? {
                tx.execute(
                    "INSERT OR IGNORE INTO settings (key, value, updated_at) VALUES ('onboardingCompleted', 'true', ?1)",
                    params![now],
                )?;
            }

            Ok(())
        })
    }

    pub fn load(&self) -> AppResult<AppSettings> {
        let rows: HashMap<String, Value> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT key, value FROM settings")?;
            let mapped = stmt.query_map([], |row| {
                let key: String = row.get(0)?;
                let val_str: String = row.get(1)?;
                Ok((key, val_str))
            })?;
            let mut out = HashMap::new();
            for item in mapped {
                let (key, val_str) = item?;
                if key.starts_with("secret.") || key.starts_with('_') {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<Value>(&val_str) {
                    out.insert(key, val);
                }
            }
            Ok(out)
        })?;

        Ok(settings_from_map(&rows))
    }

    pub fn save(&self, settings: &AppSettings) -> AppResult<()> {
        let now = Utc::now().timestamp_millis();
        let map = serde_json::to_value(settings)?
            .as_object()
            .cloned()
            .unwrap_or_default();

        self.db.with_tx(|tx| {
            let mut stmt = tx.prepare(
                r#"
                INSERT INTO settings (key, value, updated_at) VALUES (?1, ?2, ?3)
                ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                "#,
            )?;
            for (k, v) in map {
                let json_str = serde_json::to_string(&v)?;
                stmt.execute(params![k, json_str, now])?;
            }
            Ok(())
        })
    }

    pub fn patch(&self, patch: &SettingsPatch) -> AppResult<AppSettings> {
        let mut current = self.load()?;
        apply_patch(&mut current, patch);
        self.save(&current)?;
        Ok(current)
    }
}

fn load_legacy_json(path: &Path) -> AppSettings {
    let Ok(raw_text) = std::fs::read_to_string(path) else {
        return AppSettings::default();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw_text) else {
        return AppSettings::default();
    };
    let rows: HashMap<String, Value> = map.into_iter().collect();
    settings_from_map(&rows)
}

fn settings_from_map(rows: &HashMap<String, Value>) -> AppSettings {
    let mut result = AppSettings::default();
    if let Some(v) = rows.get("theme").and_then(|v| serde_json::from_value(v.clone()).ok()) {
        result.theme = v;
    }
    if let Some(v) = rows.get("language").and_then(|v| serde_json::from_value(v.clone()).ok()) {
        result.language = v;
    }
    if let Some(v) = rows
        .get("sidebarCollapsed")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        result.sidebar_collapsed = v;
    }
    if let Some(v) = rows
        .get("profileTable")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        result.profile_table = v;
    }
    if let Some(v) = rows
        .get("defaultBrowser")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        result.default_browser = v;
    }
    if let Some(v) = rows
        .get("browserPaths")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        result.browser_paths = v;
    }
    if let Some(v) = rows
        .get("geoIpProvider")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        result.geo_ip_provider = v;
    }
    if let Some(v) = rows
        .get("closeExtensionStartupTabs")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        result.close_extension_startup_tabs = v;
    }
    if let Some(v) = rows
        .get("startPage")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        result.start_page = v;
    }
    if let Some(v) = rows
        .get("profilesRoot")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        result.profiles_root = v;
    }
    if let Some(v) = rows
        .get("profileIdentity")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        result.profile_identity = v;
    }
    if let Some(v) = rows
        .get("backup")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        result.backup = v;
    }
    if let Some(v) = rows
        .get("backupState")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        result.backup_state = v;
    }
    if let Some(v) = rows
        .get("onboardingCompleted")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        result.onboarding_completed = v;
    }
    if let Some(v) = rows
        .get("browserAutoUpdate")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        result.browser_auto_update = v;
    }
    if let Some(v) = rows
        .get("cloud")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
    {
        result.cloud = v;
    }
    result
}

pub fn apply_patch(target: &mut AppSettings, patch: &SettingsPatch) {
    if let Some(v) = patch.theme {
        target.theme = v;
    }
    if let Some(v) = patch.language {
        target.language = v;
    }
    if let Some(v) = patch.sidebar_collapsed {
        target.sidebar_collapsed = v;
    }
    if let Some(v) = &patch.profile_table {
        target.profile_table = v.clone();
    }
    if let Some(v) = patch.default_browser {
        target.default_browser = v;
    }
    if let Some(v) = &patch.browser_paths {
        target.browser_paths = v.clone();
    }
    if let Some(v) = patch.geo_ip_provider {
        target.geo_ip_provider = v;
    }
    if let Some(v) = patch.close_extension_startup_tabs {
        target.close_extension_startup_tabs = v;
    }
    if let Some(v) = &patch.start_page {
        target.start_page = v.clone();
    }
    if let Some(v) = &patch.profile_identity {
        target.profile_identity = v.clone();
    }
    if let Some(v) = &patch.backup {
        target.backup = v.clone();
    }
    if let Some(v) = patch.onboarding_completed {
        target.onboarding_completed = v;
    }
    if let Some(v) = patch.browser_auto_update {
        target.browser_auto_update = v;
    }
    if let Some(v) = &patch.cloud {
        target.cloud = v.clone();
    }
}
