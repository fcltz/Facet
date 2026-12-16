use rusqlite::{params, params_from_iter, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::db::Database;
use crate::error::{AppError, AppResult};
use crate::models::extension::{
    ExtensionConfigInfo, ExtensionConfigMode, ExtensionSource, ExtensionStorageArea,
    ExtensionSummary, ProfileExtensionState,
};
use crate::secrets::SecretBox;

const CHUNK_SIZE: usize = 500;

#[derive(Debug, Clone)]
pub struct ExtensionPackage {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub manifest_version: i64,
    pub source: ExtensionSource,
    pub public_key: String,
    pub dir_name: String,
    pub icon: Option<String>,
    pub permissions: Vec<String>,
    pub size_bytes: i64,
}

#[derive(Debug, Clone)]
pub struct ExtensionRow {
    pub package: ExtensionPackage,
    pub is_default: bool,
    pub apply_mode: ExtensionConfigMode,
    pub config: Option<ExtensionConfigInfo>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct ExtensionConfigValue {
    pub area: ExtensionStorageArea,
    pub mode: ExtensionConfigMode,
    pub json: String,
    pub revision: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct ExtensionConfigWrite {
    pub area: ExtensionStorageArea,
    pub mode: ExtensionConfigMode,
    pub json: String,
    pub keys: i64,
}

#[derive(Debug, Clone)]
pub enum ExtensionConfigOutcome {
    Success { revision: i64, at: i64 },
    Error { error: String },
}

const SELECT_EXTENSION_COLS: &str = "id, name, version, description, manifest_version, source, public_key, dir_name, icon, permissions, is_default, config_enc IS NOT NULL, config_area, config_mode, config_keys, config_revision, config_updated_at, size_bytes, created_at, updated_at";

pub struct ExtensionRepository {
    db: Arc<Database>,
    secrets: Arc<dyn SecretBox>,
}

impl ExtensionRepository {
    pub fn new(db: Arc<Database>, secrets: Arc<dyn SecretBox>) -> Self {
        Self { db, secrets }
    }

    fn decode_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ExtensionRow> {
        let source_str: String = row.get(5)?;
        let source = ExtensionSource::from_db(&source_str).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                5,
                rusqlite::types::Type::Text,
                format!("Origem de extensão inválida: {source_str}").into(),
            )
        })?;
        let permissions_json: String = row.get(9)?;
        let permissions: Vec<String> = serde_json::from_str(&permissions_json).unwrap_or_default();
        let is_default = row.get::<_, i64>(10)? != 0;
        let has_config = row.get::<_, i64>(11)? != 0;
        let config_area_str: Option<String> = row.get(12)?;
        let config_mode_str: Option<String> = row.get(13)?;
        let config_keys: Option<i64> = row.get(14)?;
        let config_revision: i64 = row.get(15)?;
        let config_updated_at: Option<i64> = row.get(16)?;
        let updated_at: i64 = row.get(19)?;

        let apply_mode = config_mode_str
            .as_deref()
            .and_then(ExtensionConfigMode::from_db)
            .unwrap_or_default();

        let config = if has_config {
            match (
                config_area_str
                    .as_deref()
                    .and_then(ExtensionStorageArea::from_db),
                config_mode_str
                    .as_deref()
                    .and_then(ExtensionConfigMode::from_db),
            ) {
                (Some(area), Some(mode)) => Some(ExtensionConfigInfo {
                    area,
                    mode,
                    revision: config_revision,
                    keys: config_keys.unwrap_or(0),
                    updated_at: config_updated_at.unwrap_or(updated_at),
                }),
                _ => None,
            }
        } else {
            None
        };

        Ok(ExtensionRow {
            package: ExtensionPackage {
                id: row.get(0)?,
                name: row.get(1)?,
                version: row.get(2)?,
                description: row.get(3)?,
                manifest_version: row.get(4)?,
                source,
                public_key: row.get(6)?,
                dir_name: row.get(7)?,
                icon: row.get(8)?,
                permissions,
                size_bytes: row.get(17)?,
            },
            is_default,
            apply_mode,
            config,
            created_at: row.get(18)?,
            updated_at,
        })
    }

    fn to_summary(row: &ExtensionRow, profile_count: usize) -> ExtensionSummary {
        let has_storage = row.package.permissions.iter().any(|p| p == "storage");
        ExtensionSummary {
            id: row.package.id.clone(),
            name: row.package.name.clone(),
            version: row.package.version.clone(),
            description: row.package.description.clone(),
            manifest_version: row.package.manifest_version,
            source: row.package.source,
            icon: row.package.icon.clone(),
            permissions: row.package.permissions.clone(),
            has_storage,
            is_default: row.is_default,
            apply_mode: row.apply_mode,
            config: row.config.clone(),
            profile_count,
            size_bytes: row.package.size_bytes,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }

    fn sort_by_name(rows: &mut [ExtensionRow]) {
        rows.sort_by(|a, b| {
            a.package
                .name
                .to_lowercase()
                .cmp(&b.package.name.to_lowercase())
                .then_with(|| a.package.id.cmp(&b.package.id))
        });
    }

    fn counts_map(conn: &rusqlite::Connection) -> AppResult<HashMap<String, usize>> {
        let mut stmt = conn.prepare(
            "SELECT extension_id, COUNT(*) FROM profile_extensions GROUP BY extension_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut map = HashMap::new();
        for item in rows {
            let (id, count) = item?;
            map.insert(id, count.max(0) as usize);
        }
        Ok(map)
    }

    pub fn list(&self) -> AppResult<Vec<ExtensionSummary>> {
        self.db.with_conn(|conn| {
            let counts = Self::counts_map(conn)?;
            let sql = format!("SELECT {SELECT_EXTENSION_COLS} FROM extensions");
            let mut stmt = conn.prepare(&sql)?;
            let mut rows: Vec<ExtensionRow> = stmt
                .query_map([], Self::decode_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Self::sort_by_name(&mut rows);
            Ok(rows
                .iter()
                .map(|r| Self::to_summary(r, counts.get(&r.package.id).copied().unwrap_or(0)))
                .collect())
        })
    }

    pub fn get(&self, id: &str) -> AppResult<Option<ExtensionSummary>> {
        self.db.with_conn(|conn| {
            let sql = format!("SELECT {SELECT_EXTENSION_COLS} FROM extensions WHERE id = ?1");
            let Some(row) = conn
                .query_row(&sql, params![id], Self::decode_row)
                .optional()?
            else {
                return Ok(None);
            };
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM profile_extensions WHERE extension_id = ?1",
                params![id],
                |r| r.get(0),
            )?;
            Ok(Some(Self::to_summary(&row, count.max(0) as usize)))
        })
    }

    pub fn get_many(&self, ids: &[String]) -> AppResult<Vec<ExtensionSummary>> {
        let mut seen = HashSet::new();
        let unique: Vec<String> = ids
            .iter()
            .filter(|id| seen.insert((*id).clone()))
            .cloned()
            .collect();
        if unique.is_empty() {
            return Ok(Vec::new());
        }

        self.db.with_conn(|conn| {
            let mut rows = Vec::with_capacity(unique.len());
            let mut counts: HashMap<String, usize> = HashMap::new();

            for chunk in unique.chunks(CHUNK_SIZE) {
                let placeholders = (1..=chunk.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");

                let sql = format!(
                    "SELECT {SELECT_EXTENSION_COLS} FROM extensions WHERE id IN ({placeholders})"
                );
                let mut stmt = conn.prepare(&sql)?;
                let part = stmt
                    .query_map(
                        params_from_iter(chunk.iter().map(|s| s.as_str())),
                        Self::decode_row,
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows.extend(part);

                let count_sql = format!(
                    "SELECT extension_id, COUNT(*) FROM profile_extensions WHERE extension_id IN ({placeholders}) GROUP BY extension_id"
                );
                let mut count_stmt = conn.prepare(&count_sql)?;
                let count_rows = count_stmt.query_map(
                    params_from_iter(chunk.iter().map(|s| s.as_str())),
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )?;
                for cr in count_rows {
                    let (ext_id, cnt) = cr?;
                    counts.insert(ext_id, cnt.max(0) as usize);
                }
            }

            Ok(rows
                .iter()
                .map(|r| Self::to_summary(r, counts.get(&r.package.id).copied().unwrap_or(0)))
                .collect())
        })
    }

    pub fn row(&self, id: &str) -> AppResult<Option<ExtensionRow>> {
        self.db.with_conn(|conn| {
            let sql = format!("SELECT {SELECT_EXTENSION_COLS} FROM extensions WHERE id = ?1");
            conn.query_row(&sql, params![id], Self::decode_row)
                .optional()
                .map_err(Into::into)
        })
    }

    pub fn save_package(
        &self,
        pkg: &ExtensionPackage,
        now: i64,
    ) -> AppResult<(ExtensionSummary, Option<ExtensionRow>)> {
        let permissions_json = serde_json::to_string(&pkg.permissions)?;
        let previous = self.row(&pkg.id)?;

        self.db.with_tx(|tx| {
            if previous.is_some() {
                tx.execute(
                    r#"
                    UPDATE extensions SET
                        name = ?1, version = ?2, description = ?3, manifest_version = ?4,
                        source = ?5, public_key = ?6, dir_name = ?7, icon = ?8,
                        permissions = ?9, size_bytes = ?10, updated_at = ?11
                    WHERE id = ?12
                    "#,
                    params![
                        pkg.name,
                        pkg.version,
                        pkg.description,
                        pkg.manifest_version,
                        pkg.source.as_str(),
                        pkg.public_key,
                        pkg.dir_name,
                        pkg.icon,
                        permissions_json,
                        pkg.size_bytes,
                        now,
                        pkg.id
                    ],
                )?;
            } else {
                tx.execute(
                    r#"
                    INSERT INTO extensions (
                        id, name, version, description, manifest_version, source,
                        public_key, dir_name, icon, permissions, size_bytes, created_at, updated_at
                    )
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                    "#,
                    params![
                        pkg.id,
                        pkg.name,
                        pkg.version,
                        pkg.description,
                        pkg.manifest_version,
                        pkg.source.as_str(),
                        pkg.public_key,
                        pkg.dir_name,
                        pkg.icon,
                        permissions_json,
                        pkg.size_bytes,
                        now,
                        now
                    ],
                )?;
            }
            Ok(())
        })?;

        let summary = self
            .get(&pkg.id)?
            .ok_or_else(|| AppError::not_found(format!("Extensão não encontrada: {}", pkg.id)))?;
        Ok((summary, previous))
    }

    pub fn set_default(
        &self,
        ids: &[String],
        is_default: bool,
        now: i64,
    ) -> AppResult<Vec<ExtensionSummary>> {
        let mut seen = HashSet::new();
        let unique: Vec<String> = ids
            .iter()
            .filter(|id| seen.insert((*id).clone()))
            .cloned()
            .collect();
        if unique.is_empty() {
            return Ok(Vec::new());
        }

        let flag = if is_default { 1i64 } else { 0i64 };
        self.db.with_tx(|tx| {
            for chunk in unique.chunks(CHUNK_SIZE) {
                let placeholders = (3..=chunk.len() + 2)
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "UPDATE extensions SET is_default = ?1, updated_at = ?2 WHERE id IN ({placeholders})"
                );
                let mut args: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 2);
                args.push(rusqlite::types::Value::Integer(flag));
                args.push(rusqlite::types::Value::Integer(now));
                for id in chunk {
                    args.push(rusqlite::types::Value::Text(id.clone()));
                }
                tx.execute(&sql, params_from_iter(args))?;
            }
            Ok(())
        })?;

        self.get_many(&unique)
    }

    pub fn default_ids(&self) -> AppResult<Vec<String>> {
        self.db.with_conn(|conn| {
            let sql = format!(
                "SELECT {SELECT_EXTENSION_COLS} FROM extensions WHERE is_default = 1"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut rows: Vec<ExtensionRow> = stmt
                .query_map([], Self::decode_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Self::sort_by_name(&mut rows);
            Ok(rows.into_iter().map(|r| r.package.id).collect())
        })
    }

    pub fn set_preferences(
        &self,
        id: &str,
        mode: ExtensionConfigMode,
        is_default: bool,
        now: i64,
    ) -> AppResult<ExtensionSummary> {
        let changes = self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE extensions SET config_mode = ?1, is_default = ?2, updated_at = ?3 WHERE id = ?4",
                params![mode.as_str(), if is_default { 1i64 } else { 0i64 }, now, id],
            )
            .map_err(AppError::from)
        })?;
        if changes == 0 {
            return Err(AppError::not_found(format!(
                "Extensão não encontrada: {id}"
            )));
        }
        self.get(id)?
            .ok_or_else(|| AppError::not_found(format!("Extensão não encontrada: {id}")))
    }

    pub fn config(&self, id: &str) -> AppResult<Option<ExtensionConfigValue>> {
        let row: Option<(Option<Vec<u8>>, Option<String>, Option<String>, i64, Option<i64>, i64)> =
            self.db.with_conn(|conn| {
                conn.query_row(
                    "SELECT config_enc, config_area, config_mode, config_revision, config_updated_at, updated_at FROM extensions WHERE id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .optional()
                .map_err(Into::into)
            })?;

        let Some((Some(enc), Some(area_str), Some(mode_str), revision, config_updated_at, updated_at)) =
            row
        else {
            return Ok(None);
        };
        let (Some(area), Some(mode)) = (
            ExtensionStorageArea::from_db(&area_str),
            ExtensionConfigMode::from_db(&mode_str),
        ) else {
            return Ok(None);
        };
        let aad = format!("extension-config:{id}");
        let json = self.secrets.decrypt_with_aad(&enc, aad.as_bytes())?;
        Ok(Some(ExtensionConfigValue {
            area,
            mode,
            json,
            revision,
            updated_at: config_updated_at.unwrap_or(updated_at),
        }))
    }

    pub fn set_config(
        &self,
        id: &str,
        config: Option<&ExtensionConfigWrite>,
        reapply: bool,
        now: i64,
    ) -> AppResult<ExtensionSummary> {
        let current = self
            .row(id)?
            .ok_or_else(|| AppError::not_found(format!("Extensão não encontrada: {id}")))?;
        let current_revision = current.config.as_ref().map(|c| c.revision).unwrap_or(0);
        let encrypted = config
            .map(|c| self.secrets.encrypt(&c.json))
            .transpose()?;

        self.db.with_tx(|tx| {
            let next_mode = config
                .map(|c| c.mode)
                .unwrap_or(current.apply_mode);
            let next_area = config.map(|c| c.area.as_str());
            let next_keys = config.map(|c| c.keys);
            tx.execute(
                r#"
                UPDATE extensions SET
                    config_enc = ?1,
                    config_area = ?2,
                    config_mode = ?3,
                    config_keys = ?4,
                    config_revision = ?5,
                    config_updated_at = ?6,
                    updated_at = ?7
                WHERE id = ?8
                "#,
                params![
                    encrypted,
                    next_area,
                    next_mode.as_str(),
                    next_keys,
                    current_revision + 1,
                    now,
                    now,
                    id
                ],
            )?;
            if reapply {
                tx.execute(
                    "UPDATE profile_extensions SET config_revision = NULL, config_applied_at = NULL, config_error = NULL WHERE extension_id = ?1",
                    params![id],
                )?;
            }
            Ok(())
        })?;

        self.get(id)?
            .ok_or_else(|| AppError::not_found(format!("Extensão não encontrada: {id}")))
    }

    pub fn delete_many(&self, ids: &[String]) -> AppResult<usize> {
        let mut seen = HashSet::new();
        let unique: Vec<String> = ids
            .iter()
            .filter(|id| seen.insert((*id).clone()))
            .cloned()
            .collect();
        if unique.is_empty() {
            return Ok(0);
        }

        self.db.with_tx(|tx| {
            let mut count = 0usize;
            for chunk in unique.chunks(CHUNK_SIZE) {
                let placeholders = (1..=chunk.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!("DELETE FROM extensions WHERE id IN ({placeholders})");
                count += tx.execute(
                    &sql,
                    params_from_iter(chunk.iter().map(|s| s.as_str())),
                )?;
            }
            Ok(count)
        })
    }

    pub fn profile_ids_using(&self, ids: &[String]) -> AppResult<Vec<String>> {
        let mut seen = HashSet::new();
        let unique: Vec<String> = ids
            .iter()
            .filter(|id| seen.insert((*id).clone()))
            .cloned()
            .collect();
        if unique.is_empty() {
            return Ok(Vec::new());
        }

        self.db.with_conn(|conn| {
            let mut result_set = HashSet::new();
            let mut out = Vec::new();
            for chunk in unique.chunks(CHUNK_SIZE) {
                let placeholders = (1..=chunk.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT DISTINCT profile_id FROM profile_extensions WHERE extension_id IN ({placeholders})"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(
                    params_from_iter(chunk.iter().map(|s| s.as_str())),
                    |r| r.get::<_, String>(0),
                )?;
                for row in rows {
                    let pid = row?;
                    if result_set.insert(pid.clone()) {
                        out.push(pid);
                    }
                }
            }
            Ok(out)
        })
    }

    pub fn profile_state(&self, profile_id: &str) -> AppResult<Vec<ProfileExtensionState>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT extension_id, added_at, first_loaded_at, config_revision, config_applied_at, config_error FROM profile_extensions WHERE profile_id = ?1 ORDER BY added_at ASC, extension_id ASC",
            )?;
            let rows = stmt.query_map(params![profile_id], |r| {
                Ok(ProfileExtensionState {
                    extension_id: r.get(0)?,
                    added_at: r.get(1)?,
                    first_loaded_at: r.get(2)?,
                    config_revision: r.get(3)?,
                    config_applied_at: r.get(4)?,
                    config_error: r.get(5)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn mark_loaded(
        &self,
        profile_id: &str,
        extension_ids: &[String],
        at: i64,
    ) -> AppResult<()> {
        let mut seen = HashSet::new();
        let unique: Vec<String> = extension_ids
            .iter()
            .filter(|id| seen.insert((*id).clone()))
            .cloned()
            .collect();
        if unique.is_empty() {
            return Ok(());
        }

        self.db.with_tx(|tx| {
            for chunk in unique.chunks(CHUNK_SIZE) {
                let placeholders = (3..=chunk.len() + 2)
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "UPDATE profile_extensions SET first_loaded_at = ?1 WHERE profile_id = ?2 AND first_loaded_at IS NULL AND extension_id IN ({placeholders})"
                );
                let mut args: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 2);
                args.push(rusqlite::types::Value::Integer(at));
                args.push(rusqlite::types::Value::Text(profile_id.to_string()));
                for ext_id in chunk {
                    args.push(rusqlite::types::Value::Text(ext_id.clone()));
                }
                tx.execute(&sql, params_from_iter(args))?;
            }
            Ok(())
        })
    }

    pub fn mark_config_result(
        &self,
        profile_id: &str,
        extension_id: &str,
        outcome: &ExtensionConfigOutcome,
    ) -> AppResult<()> {
        self.db.with_conn(|conn| {
            match outcome {
                ExtensionConfigOutcome::Success { revision, at } => {
                    conn.execute(
                        "UPDATE profile_extensions SET config_revision = ?1, config_applied_at = ?2, config_error = NULL WHERE profile_id = ?3 AND extension_id = ?4",
                        params![revision, at, profile_id, extension_id],
                    )?;
                }
                ExtensionConfigOutcome::Error { error } => {
                    conn.execute(
                        "UPDATE profile_extensions SET config_error = ?1 WHERE profile_id = ?2 AND extension_id = ?3",
                        params![error, profile_id, extension_id],
                    )?;
                }
            }
            Ok(())
        })
    }

    pub fn reset_config(
        &self,
        profile_id: &str,
        extension_ids: &[String],
    ) -> AppResult<Vec<ProfileExtensionState>> {
        let mut seen = HashSet::new();
        let unique: Vec<String> = extension_ids
            .iter()
            .filter(|id| seen.insert((*id).clone()))
            .cloned()
            .collect();
        if !unique.is_empty() {
            self.db.with_tx(|tx| {
                for chunk in unique.chunks(CHUNK_SIZE) {
                    let placeholders = (2..=chunk.len() + 1)
                        .map(|i| format!("?{i}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let sql = format!(
                        "UPDATE profile_extensions SET config_revision = NULL, config_applied_at = NULL, config_error = NULL WHERE profile_id = ?1 AND extension_id IN ({placeholders})"
                    );
                    let mut args: Vec<rusqlite::types::Value> =
                        Vec::with_capacity(chunk.len() + 1);
                    args.push(rusqlite::types::Value::Text(profile_id.to_string()));
                    for ext_id in chunk {
                        args.push(rusqlite::types::Value::Text(ext_id.clone()));
                    }
                    tx.execute(&sql, params_from_iter(args))?;
                }
                Ok(())
            })?;
        }
        self.profile_state(profile_id)
    }

    pub fn directories(&self) -> AppResult<Vec<String>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT id, dir_name FROM extensions")?;
            let rows = stmt.query_map([], |r| {
                let id: String = r.get(0)?;
                let dir: String = r.get(1)?;
                Ok(format!("{id}/{dir}"))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }
}
