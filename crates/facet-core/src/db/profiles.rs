use chrono::Utc;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::db::Database;
use crate::error::{AppError, AppResult};
use crate::models::common::{BrowserKind, OsName};
use crate::models::fingerprint::{
    fingerprint_key, FingerprintConfig, FingerprintUsage,
};
use crate::models::profile::{LaunchOptions, NewProfile, Profile, ProfileScope};

const PROFILE_SERIAL: &str = "profile_serial";
const CHUNK_SIZE: usize = 500;

const SELECT_PROFILE_COLS: &str = "id, serial, name, group_id, proxy_id, color, notes, browser, os, user_agent, fingerprint, launch_options, last_opened_at, last_closed_at, open_count, deleted_at, created_at, updated_at";

#[derive(Debug, Clone, Default)]
pub struct ProfileDbPatch {
    pub name: Option<String>,
    pub group_id: Option<Option<String>>,
    pub proxy_id: Option<Option<String>>,
    pub tag_ids: Option<Vec<String>>,
    pub extension_ids: Option<Vec<String>>,
    pub color: Option<Option<String>>,
    pub notes: Option<String>,
    pub browser: Option<BrowserKind>,
    pub os: Option<OsName>,
    pub user_agent: Option<String>,
    pub fingerprint: Option<FingerprintConfig>,
    pub launch_options: Option<LaunchOptions>,
    pub last_opened_at: Option<Option<i64>>,
    pub last_closed_at: Option<Option<i64>>,
    pub open_count: Option<i64>,
    pub deleted_at: Option<Option<i64>>,
    pub updated_at: Option<i64>,
}

struct RawProfileRow {
    id: String,
    serial: i64,
    name: String,
    group_id: Option<String>,
    proxy_id: Option<String>,
    color: Option<String>,
    notes: String,
    browser: BrowserKind,
    os: OsName,
    user_agent: String,
    fingerprint: FingerprintConfig,
    launch_options: LaunchOptions,
    last_opened_at: Option<i64>,
    last_closed_at: Option<i64>,
    open_count: i64,
    deleted_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

impl RawProfileRow {
    fn into_profile(self, tag_ids: Vec<String>, extension_ids: Vec<String>) -> Profile {
        Profile {
            id: self.id,
            serial: self.serial,
            name: self.name,
            group_id: self.group_id,
            proxy_id: self.proxy_id,
            tag_ids,
            extension_ids,
            color: self.color,
            notes: self.notes,
            browser: self.browser,
            os: self.os,
            user_agent: self.user_agent,
            fingerprint: self.fingerprint,
            launch_options: self.launch_options,
            last_opened_at: self.last_opened_at,
            last_closed_at: self.last_closed_at,
            open_count: self.open_count,
            deleted_at: self.deleted_at,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

pub struct ProfileRepository {
    db: Arc<Database>,
}

impl ProfileRepository {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    fn decode_raw_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawProfileRow> {
        let browser_str: String = row.get(7)?;
        let browser: BrowserKind =
            serde_json::from_value(serde_json::Value::String(browser_str)).unwrap_or_default();
        let os_str: String = row.get(8)?;
        let os = OsName::from_db(&os_str).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                8,
                rusqlite::types::Type::Text,
                format!("OS inválido no banco: {os_str}").into(),
            )
        })?;
        let fp_json: String = row.get(10)?;
        let fingerprint: FingerprintConfig = serde_json::from_str(&fp_json).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                10,
                rusqlite::types::Type::Text,
                format!("Fingerprint JSON inválido: {e}").into(),
            )
        })?;
        let launch_json: String = row.get(11)?;
        let launch_options: LaunchOptions = serde_json::from_str(&launch_json).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                11,
                rusqlite::types::Type::Text,
                format!("LaunchOptions JSON inválido: {e}").into(),
            )
        })?;

        Ok(RawProfileRow {
            id: row.get(0)?,
            serial: row.get(1)?,
            name: row.get(2)?,
            group_id: row.get(3)?,
            proxy_id: row.get(4)?,
            color: row.get(5)?,
            notes: row.get(6)?,
            browser,
            os,
            user_agent: row.get(9)?,
            fingerprint,
            launch_options,
            last_opened_at: row.get(12)?,
            last_closed_at: row.get(13)?,
            open_count: row.get(14)?,
            deleted_at: row.get(15)?,
            created_at: row.get(16)?,
            updated_at: row.get(17)?,
        })
    }

    pub fn list(&self, scope: ProfileScope) -> AppResult<Vec<Profile>> {
        self.db.with_conn(|conn| {
            let mut tags_map: HashMap<String, Vec<String>> = HashMap::new();
            {
                let mut stmt = conn.prepare("SELECT profile_id, tag_id FROM profile_tags")?;
                let rows = stmt.query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?;
                for row in rows {
                    let (pid, tid) = row?;
                    tags_map.entry(pid).or_default().push(tid);
                }
            }

            let mut exts_map: HashMap<String, Vec<String>> = HashMap::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT profile_id, extension_id FROM profile_extensions ORDER BY added_at ASC, extension_id ASC",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?;
                for row in rows {
                    let (pid, eid) = row?;
                    exts_map.entry(pid).or_default().push(eid);
                }
            }

            let where_clause = match scope {
                ProfileScope::All => "",
                ProfileScope::Trash => "WHERE deleted_at IS NOT NULL",
                ProfileScope::Active => "WHERE deleted_at IS NULL",
            };
            let sql = format!(
                "SELECT {SELECT_PROFILE_COLS} FROM profiles {where_clause} ORDER BY serial ASC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], Self::decode_raw_row)?;
            let mut out = Vec::new();
            for row in rows {
                let raw = row?;
                let tags = tags_map.remove(&raw.id).unwrap_or_default();
                let exts = exts_map.remove(&raw.id).unwrap_or_default();
                out.push(raw.into_profile(tags, exts));
            }
            Ok(out)
        })
    }

    pub fn get(&self, id: &str) -> AppResult<Option<Profile>> {
        self.db.with_conn(|conn| Self::get_conn(conn, id))
    }

    fn get_conn(conn: &Connection, id: &str) -> AppResult<Option<Profile>> {
        let sql = format!("SELECT {SELECT_PROFILE_COLS} FROM profiles WHERE id = ?1");
        let Some(raw) = conn
            .query_row(&sql, params![id], Self::decode_raw_row)
            .optional()?
        else {
            return Ok(None);
        };
        let tags = Self::tag_ids_conn(conn, id)?;
        let exts = Self::extension_ids_conn(conn, id)?;
        Ok(Some(raw.into_profile(tags, exts)))
    }

    pub fn get_many(&self, ids: &[String]) -> AppResult<Vec<Profile>> {
        self.db.with_conn(|conn| Self::get_many_conn(conn, ids))
    }

    fn get_many_conn(conn: &Connection, ids: &[String]) -> AppResult<Vec<Profile>> {
        let mut seen = HashSet::new();
        let unique: Vec<String> = ids
            .iter()
            .filter(|id| seen.insert((*id).clone()))
            .cloned()
            .collect();
        if unique.is_empty() {
            return Ok(Vec::new());
        }

        let mut raw_rows = Vec::with_capacity(unique.len());
        let mut tags_map: HashMap<String, Vec<String>> = HashMap::new();
        let mut exts_map: HashMap<String, Vec<String>> = HashMap::new();

        for chunk in unique.chunks(CHUNK_SIZE) {
            let placeholders = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");

            let sql =
                format!("SELECT {SELECT_PROFILE_COLS} FROM profiles WHERE id IN ({placeholders})");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params_from_iter(chunk.iter().map(|s| s.as_str())),
                Self::decode_raw_row,
            )?;
            for row in rows {
                raw_rows.push(row?);
            }

            let tag_sql =
                format!("SELECT profile_id, tag_id FROM profile_tags WHERE profile_id IN ({placeholders})");
            let mut tag_stmt = conn.prepare(&tag_sql)?;
            let tag_rows = tag_stmt.query_map(
                params_from_iter(chunk.iter().map(|s| s.as_str())),
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?;
            for tr in tag_rows {
                let (pid, tid) = tr?;
                tags_map.entry(pid).or_default().push(tid);
            }

            let ext_sql = format!(
                "SELECT profile_id, extension_id FROM profile_extensions WHERE profile_id IN ({placeholders}) ORDER BY added_at ASC, extension_id ASC"
            );
            let mut ext_stmt = conn.prepare(&ext_sql)?;
            let ext_rows = ext_stmt.query_map(
                params_from_iter(chunk.iter().map(|s| s.as_str())),
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?;
            for er in ext_rows {
                let (pid, eid) = er?;
                exts_map.entry(pid).or_default().push(eid);
            }
        }

        let mut by_id: HashMap<String, Profile> = raw_rows
            .into_iter()
            .map(|raw| {
                let tags = tags_map.remove(&raw.id).unwrap_or_default();
                let exts = exts_map.remove(&raw.id).unwrap_or_default();
                let profile = raw.into_profile(tags, exts);
                (profile.id.clone(), profile)
            })
            .collect();

        Ok(unique.iter().filter_map(|id| by_id.remove(id)).collect())
    }

    pub fn insert_many(&self, items: &[NewProfile]) -> AppResult<Vec<Profile>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }

        self.db.with_tx(|tx| {
            let first_serial = Self::reserve_serials(tx, items.len() as i64)?;
            let mut insert_profile_stmt = tx.prepare(
                r#"
                INSERT INTO profiles (
                    id, serial, name, group_id, proxy_id, color, notes, browser, os,
                    user_agent, fingerprint, launch_options, last_urls,
                    last_opened_at, last_closed_at, open_count, deleted_at, created_at, updated_at
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, '[]', ?13, ?14, ?15, ?16, ?17, ?18)
                "#,
            )?;

            let mut out = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                let serial = first_serial + idx as i64;
                let fp_json = serde_json::to_string(&item.fingerprint)?;
                let launch_json = serde_json::to_string(&item.launch_options)?;

                insert_profile_stmt.execute(params![
                    item.id,
                    serial,
                    item.name,
                    item.group_id,
                    item.proxy_id,
                    item.color,
                    item.notes,
                    item.browser.as_str(),
                    item.os.as_str(),
                    item.user_agent,
                    fp_json,
                    launch_json,
                    item.last_opened_at,
                    item.last_closed_at,
                    item.open_count,
                    item.deleted_at,
                    item.created_at,
                    item.updated_at,
                ])?;

                Self::record_fingerprint_conn(tx, &item.fingerprint, item.created_at)?;
                Self::set_tags_conn(tx, &item.id, &item.tag_ids)?;
                Self::set_extensions_conn(tx, &item.id, &item.extension_ids, item.created_at)?;

                out.push(Profile {
                    id: item.id.clone(),
                    serial,
                    name: item.name.clone(),
                    group_id: item.group_id.clone(),
                    proxy_id: item.proxy_id.clone(),
                    tag_ids: item.tag_ids.clone(),
                    extension_ids: item.extension_ids.clone(),
                    color: item.color.clone(),
                    notes: item.notes.clone(),
                    browser: item.browser,
                    os: item.os,
                    user_agent: item.user_agent.clone(),
                    fingerprint: item.fingerprint.clone(),
                    launch_options: item.launch_options.clone(),
                    last_opened_at: item.last_opened_at,
                    last_closed_at: item.last_closed_at,
                    open_count: item.open_count,
                    deleted_at: item.deleted_at,
                    created_at: item.created_at,
                    updated_at: item.updated_at,
                });
            }
            Ok(out)
        })
    }

    pub fn update(&self, id: &str, patch: &ProfileDbPatch) -> AppResult<Profile> {
        self.db.with_tx(|tx| Self::update_conn(tx, id, patch))
    }

    pub fn update_many(&self, ids: &[String], patch: &ProfileDbPatch) -> AppResult<Vec<Profile>> {
        let mut seen = HashSet::new();
        let unique: Vec<String> = ids
            .iter()
            .filter(|id| seen.insert((*id).clone()))
            .cloned()
            .collect();
        if unique.is_empty() {
            return Ok(Vec::new());
        }

        self.db.with_tx(|tx| {
            let existing = Self::get_many_conn(tx, &unique)?;
            let mut out = Vec::with_capacity(existing.len());
            for profile in existing {
                out.push(Self::update_conn(tx, &profile.id, patch)?);
            }
            Ok(out)
        })
    }

    fn update_conn(conn: &Connection, id: &str, patch: &ProfileDbPatch) -> AppResult<Profile> {
        let exists: bool = conn
            .query_row("SELECT 1 FROM profiles WHERE id = ?1", params![id], |_| Ok(()))
            .optional()?
            .is_some();
        if !exists {
            return Err(AppError::not_found(format!("Perfil não encontrado: {id}")));
        }

        let mut assignments: Vec<String> = Vec::new();
        let mut values: Vec<SqlValue> = Vec::new();

        if let Some(name) = &patch.name {
            assignments.push("name = ?".to_string());
            values.push(SqlValue::Text(name.clone()));
        }
        if let Some(group_opt) = &patch.group_id {
            assignments.push("group_id = ?".to_string());
            values.push(match group_opt {
                Some(g) => SqlValue::Text(g.clone()),
                None => SqlValue::Null,
            });
        }
        if let Some(proxy_opt) = &patch.proxy_id {
            assignments.push("proxy_id = ?".to_string());
            values.push(match proxy_opt {
                Some(p) => SqlValue::Text(p.clone()),
                None => SqlValue::Null,
            });
        }
        if let Some(color_opt) = &patch.color {
            assignments.push("color = ?".to_string());
            values.push(match color_opt {
                Some(c) => SqlValue::Text(c.clone()),
                None => SqlValue::Null,
            });
        }
        if let Some(notes) = &patch.notes {
            assignments.push("notes = ?".to_string());
            values.push(SqlValue::Text(notes.clone()));
        }
        if let Some(browser) = patch.browser {
            assignments.push("browser = ?".to_string());
            values.push(SqlValue::Text(browser.as_str().to_string()));
        }
        if let Some(os) = patch.os {
            assignments.push("os = ?".to_string());
            values.push(SqlValue::Text(os.as_str().to_string()));
        }
        if let Some(ua) = &patch.user_agent {
            assignments.push("user_agent = ?".to_string());
            values.push(SqlValue::Text(ua.clone()));
        }
        if let Some(fp) = &patch.fingerprint {
            assignments.push("fingerprint = ?".to_string());
            values.push(SqlValue::Text(serde_json::to_string(fp)?));
        }
        if let Some(lo) = &patch.launch_options {
            assignments.push("launch_options = ?".to_string());
            values.push(SqlValue::Text(serde_json::to_string(lo)?));
        }
        if let Some(opened_opt) = patch.last_opened_at {
            assignments.push("last_opened_at = ?".to_string());
            values.push(match opened_opt {
                Some(ts) => SqlValue::Integer(ts),
                None => SqlValue::Null,
            });
        }
        if let Some(closed_opt) = patch.last_closed_at {
            assignments.push("last_closed_at = ?".to_string());
            values.push(match closed_opt {
                Some(ts) => SqlValue::Integer(ts),
                None => SqlValue::Null,
            });
        }
        if let Some(count) = patch.open_count {
            assignments.push("open_count = ?".to_string());
            values.push(SqlValue::Integer(count));
        }
        if let Some(deleted_opt) = patch.deleted_at {
            assignments.push("deleted_at = ?".to_string());
            values.push(match deleted_opt {
                Some(ts) => SqlValue::Integer(ts),
                None => SqlValue::Null,
            });
        }
        if let Some(updated_at) = patch.updated_at {
            assignments.push("updated_at = ?".to_string());
            values.push(SqlValue::Integer(updated_at));
        }

        if !assignments.is_empty() {
            values.push(SqlValue::Text(id.to_string()));
            let sql = format!(
                "UPDATE profiles SET {} WHERE id = ?",
                assignments.join(", ")
            );
            conn.execute(&sql, params_from_iter(values))?;
        }

        let now = patch
            .updated_at
            .unwrap_or_else(|| Utc::now().timestamp_millis());
        if let Some(fp) = &patch.fingerprint {
            Self::record_fingerprint_conn(conn, fp, now)?;
        }
        if let Some(tag_ids) = &patch.tag_ids {
            Self::set_tags_conn(conn, id, tag_ids)?;
        }
        if let Some(ext_ids) = &patch.extension_ids {
            Self::set_extensions_conn(conn, id, ext_ids, now)?;
        }

        Self::get_conn(conn, id)?
            .ok_or_else(|| AppError::not_found(format!("Perfil não encontrado: {id}")))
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
            let mut deleted = 0usize;
            for chunk in unique.chunks(CHUNK_SIZE) {
                let placeholders = (1..=chunk.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!("DELETE FROM profiles WHERE id IN ({placeholders})");
                deleted += tx.execute(
                    &sql,
                    params_from_iter(chunk.iter().map(|s| s.as_str())),
                )?;
            }
            Ok(deleted)
        })
    }

    pub fn clear_group(&self, group_id: &str, updated_at: i64) -> AppResult<Vec<Profile>> {
        self.db.with_tx(|tx| {
            let affected_ids: Vec<String> = {
                let mut stmt = tx.prepare("SELECT id FROM profiles WHERE group_id = ?1")?;
                let rows = stmt.query_map(params![group_id], |r| r.get(0))?;
                let res = rows.collect::<rusqlite::Result<Vec<_>>>()?;
                res
            };
            if affected_ids.is_empty() {
                return Ok(Vec::new());
            }
            tx.execute(
                "UPDATE profiles SET group_id = NULL, updated_at = ?1 WHERE group_id = ?2",
                params![updated_at, group_id],
            )?;
            Self::get_many_conn(tx, &affected_ids)
        })
    }

    pub fn clear_tag(&self, tag_id: &str, updated_at: i64) -> AppResult<Vec<Profile>> {
        self.db.with_tx(|tx| {
            let affected_ids: Vec<String> = {
                let mut stmt =
                    tx.prepare("SELECT profile_id FROM profile_tags WHERE tag_id = ?1")?;
                let rows = stmt.query_map(params![tag_id], |r| r.get(0))?;
                let res = rows.collect::<rusqlite::Result<Vec<_>>>()?;
                res
            };
            if affected_ids.is_empty() {
                return Ok(Vec::new());
            }
            tx.execute(
                "DELETE FROM profile_tags WHERE tag_id = ?1",
                params![tag_id],
            )?;
            for chunk in affected_ids.chunks(CHUNK_SIZE) {
                let placeholders = (2..=chunk.len() + 1)
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "UPDATE profiles SET updated_at = ?1 WHERE id IN ({placeholders})"
                );
                let mut args: Vec<SqlValue> = Vec::with_capacity(chunk.len() + 1);
                args.push(SqlValue::Integer(updated_at));
                for pid in chunk {
                    args.push(SqlValue::Text(pid.clone()));
                }
                tx.execute(&sql, params_from_iter(args))?;
            }
            Self::get_many_conn(tx, &affected_ids)
        })
    }

    pub fn fingerprint_usage(&self) -> AppResult<FingerprintUsage> {
        self.db.with_conn(|conn| {
            let mut in_use: HashMap<String, usize> = HashMap::new();
            let mut stmt = conn.prepare("SELECT fingerprint FROM profiles")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for row in rows {
                let raw = row?;
                if let Ok(fp) = serde_json::from_str::<FingerprintConfig>(&raw) {
                    if let Some(key) = fingerprint_key(&fp) {
                        *in_use.entry(key).or_insert(0) += 1;
                    }
                }
            }

            let mut used: HashSet<String> = in_use.keys().cloned().collect();
            let mut hist_stmt = conn.prepare("SELECT key FROM fingerprint_history")?;
            let hist_rows = hist_stmt.query_map([], |r| r.get::<_, String>(0))?;
            for row in hist_rows {
                used.insert(row?);
            }

            Ok(FingerprintUsage { in_use, used })
        })
    }

    fn reserve_serials(conn: &Connection, count: i64) -> AppResult<i64> {
        let current_opt: Option<i64> = conn
            .query_row(
                "SELECT value FROM counters WHERE name = ?1",
                params![PROFILE_SERIAL],
                |r| r.get(0),
            )
            .optional()?;
        let current = match current_opt {
            Some(v) => v,
            None => conn
                .query_row("SELECT COALESCE(MAX(serial), 0) FROM profiles", [], |r| {
                    r.get(0)
                })?,
        };
        let last = current + count;
        conn.execute(
            r#"
            INSERT INTO counters (name, value) VALUES (?1, ?2)
            ON CONFLICT(name) DO UPDATE SET value = excluded.value
            "#,
            params![PROFILE_SERIAL, last],
        )?;
        Ok(current + 1)
    }

    fn record_fingerprint_conn(
        conn: &Connection,
        fingerprint: &FingerprintConfig,
        at: i64,
    ) -> AppResult<()> {
        if let Some(key) = fingerprint_key(fingerprint) {
            conn.execute(
                "INSERT OR IGNORE INTO fingerprint_history (key, first_used_at) VALUES (?1, ?2)",
                params![key, at],
            )?;
        }
        Ok(())
    }

    fn tag_ids_conn(conn: &Connection, profile_id: &str) -> AppResult<Vec<String>> {
        let mut stmt = conn.prepare("SELECT tag_id FROM profile_tags WHERE profile_id = ?1")?;
        let rows = stmt.query_map(params![profile_id], |r| r.get(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn extension_ids_conn(conn: &Connection, profile_id: &str) -> AppResult<Vec<String>> {
        let mut stmt = conn.prepare(
            "SELECT extension_id FROM profile_extensions WHERE profile_id = ?1 ORDER BY added_at ASC, extension_id ASC",
        )?;
        let rows = stmt.query_map(params![profile_id], |r| r.get(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn set_tags_conn(conn: &Connection, profile_id: &str, tag_ids: &[String]) -> AppResult<()> {
        conn.execute(
            "DELETE FROM profile_tags WHERE profile_id = ?1",
            params![profile_id],
        )?;
        let mut seen = HashSet::new();
        let mut stmt =
            conn.prepare("INSERT INTO profile_tags (profile_id, tag_id) VALUES (?1, ?2)")?;
        for tid in tag_ids {
            if seen.insert(tid) {
                stmt.execute(params![profile_id, tid])?;
            }
        }
        Ok(())
    }

    fn set_extensions_conn(
        conn: &Connection,
        profile_id: &str,
        extension_ids: &[String],
        added_at: i64,
    ) -> AppResult<()> {
        let current: HashSet<String> = Self::extension_ids_conn(conn, profile_id)?
            .into_iter()
            .collect();
        let mut next_ordered = Vec::new();
        let mut next_set = HashSet::new();
        for eid in extension_ids {
            if next_set.insert(eid.clone()) {
                next_ordered.push(eid.clone());
            }
        }

        let removed: Vec<String> = current
            .iter()
            .filter(|eid| !next_set.contains(*eid))
            .cloned()
            .collect();

        for chunk in removed.chunks(CHUNK_SIZE) {
            let placeholders = (2..=chunk.len() + 1)
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "DELETE FROM profile_extensions WHERE profile_id = ?1 AND extension_id IN ({placeholders})"
            );
            let mut args: Vec<SqlValue> = Vec::with_capacity(chunk.len() + 1);
            args.push(SqlValue::Text(profile_id.to_string()));
            for eid in chunk {
                args.push(SqlValue::Text(eid.clone()));
            }
            conn.execute(&sql, params_from_iter(args))?;
        }

        let mut stmt = conn.prepare(
            "INSERT INTO profile_extensions (profile_id, extension_id, added_at) VALUES (?1, ?2, ?3)",
        )?;
        for eid in next_ordered {
            if !current.contains(&eid) {
                stmt.execute(params![profile_id, eid, added_at])?;
            }
        }
        Ok(())
    }
}
