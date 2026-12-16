use rusqlite::{params, OptionalExtension};
use std::sync::Arc;

use crate::db::Database;
use crate::error::AppResult;
use crate::models::browser::BrowserCapabilitiesCacheEntry;

pub struct BrowserCacheRepository {
    db: Arc<Database>,
}

impl BrowserCacheRepository {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    pub fn get(&self, executable_path: &str) -> AppResult<Option<BrowserCapabilitiesCacheEntry>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT executable_path, file_size, mtime_ms, capabilities_json, updated_at FROM browser_capabilities_cache WHERE executable_path = ?1",
                params![executable_path],
                |row| {
                    Ok(BrowserCapabilitiesCacheEntry {
                        executable_path: row.get(0)?,
                        file_size: row.get(1)?,
                        mtime_ms: row.get(2)?,
                        capabilities_json: row.get(3)?,
                        updated_at: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn upsert(&self, entry: &BrowserCapabilitiesCacheEntry) -> AppResult<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                r#"
                INSERT INTO browser_capabilities_cache (executable_path, file_size, mtime_ms, capabilities_json, updated_at)
                VALUES (?1, ?2, ?3, ?4, ?5)
                ON CONFLICT(executable_path) DO UPDATE SET
                    file_size = excluded.file_size,
                    mtime_ms = excluded.mtime_ms,
                    capabilities_json = excluded.capabilities_json,
                    updated_at = excluded.updated_at
                "#,
                params![
                    entry.executable_path,
                    entry.file_size,
                    entry.mtime_ms,
                    entry.capabilities_json,
                    entry.updated_at
                ],
            )?;
            Ok(())
        })
    }

    pub fn delete(&self, executable_path: &str) -> AppResult<bool> {
        self.db.with_conn(|conn| {
            let changes = conn.execute(
                "DELETE FROM browser_capabilities_cache WHERE executable_path = ?1",
                params![executable_path],
            )?;
            Ok(changes > 0)
        })
    }

    pub fn clear(&self) -> AppResult<()> {
        self.db.with_conn(|conn| {
            conn.execute("DELETE FROM browser_capabilities_cache", [])?;
            Ok(())
        })
    }
}
