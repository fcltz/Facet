use rusqlite::{params, OptionalExtension};
use std::sync::Arc;

use crate::db::Database;
use crate::error::AppResult;
use crate::models::cloud::CloudProfileRecord;

pub struct CloudProfilesRepository {
    db: Arc<Database>,
}

impl CloudProfilesRepository {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    fn decode_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CloudProfileRecord> {
        let encrypted_int: i64 = row.get(4)?;
        Ok(CloudProfileRecord {
            profile_id: row.get(0)?,
            remote_key: row.get(1)?,
            content_sha256: row.get(2)?,
            size_bytes: row.get(3)?,
            encrypted: encrypted_int != 0,
            last_synced_at: row.get(5)?,
            remote_updated_at: row.get(6)?,
        })
    }

    pub fn list(&self) -> AppResult<Vec<CloudProfileRecord>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT profile_id, remote_key, content_sha256, size_bytes, encrypted, last_synced_at, remote_updated_at FROM cloud_profiles ORDER BY last_synced_at DESC",
            )?;
            let rows = stmt.query_map([], Self::decode_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn get(&self, profile_id: &str) -> AppResult<Option<CloudProfileRecord>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT profile_id, remote_key, content_sha256, size_bytes, encrypted, last_synced_at, remote_updated_at FROM cloud_profiles WHERE profile_id = ?1",
                params![profile_id],
                Self::decode_row,
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn upsert(&self, record: &CloudProfileRecord) -> AppResult<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                r#"
                INSERT INTO cloud_profiles (profile_id, remote_key, content_sha256, size_bytes, encrypted, last_synced_at, remote_updated_at)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                ON CONFLICT(profile_id) DO UPDATE SET
                    remote_key = excluded.remote_key,
                    content_sha256 = excluded.content_sha256,
                    size_bytes = excluded.size_bytes,
                    encrypted = excluded.encrypted,
                    last_synced_at = excluded.last_synced_at,
                    remote_updated_at = excluded.remote_updated_at
                "#,
                params![
                    record.profile_id,
                    record.remote_key,
                    record.content_sha256,
                    record.size_bytes,
                    if record.encrypted { 1i64 } else { 0i64 },
                    record.last_synced_at,
                    record.remote_updated_at
                ],
            )?;
            Ok(())
        })
    }

    pub fn delete(&self, profile_id: &str) -> AppResult<bool> {
        self.db.with_conn(|conn| {
            let changes = conn.execute(
                "DELETE FROM cloud_profiles WHERE profile_id = ?1",
                params![profile_id],
            )?;
            Ok(changes > 0)
        })
    }
}
