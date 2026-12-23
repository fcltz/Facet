use rusqlite::{params, OptionalExtension};
use std::sync::Arc;

use crate::db::Database;
use crate::error::AppResult;
use crate::models::cookies::{merge_cookies, BrowserCookie};
use crate::secrets::SecretBox;

pub struct PendingCookieRepository {
    db: Arc<Database>,
    secrets: Arc<dyn SecretBox>,
}

impl PendingCookieRepository {
    pub fn new(db: Arc<Database>, secrets: Arc<dyn SecretBox>) -> Self {
        Self { db, secrets }
    }

    pub fn status(&self, profile_id: &str) -> AppResult<Option<(usize, i64)>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT count, created_at FROM pending_cookies WHERE profile_id = ?1",
                params![profile_id],
                |row| {
                    let count: i64 = row.get(0)?;
                    let created_at: i64 = row.get(1)?;
                    Ok((count.max(0) as usize, created_at))
                },
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn get(&self, profile_id: &str) -> AppResult<Option<Vec<BrowserCookie>>> {
        let encrypted: Option<Vec<u8>> = self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT cookies_enc FROM pending_cookies WHERE profile_id = ?1",
                params![profile_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
        })?;

        let Some(blob) = encrypted else {
            return Ok(None);
        };
        let aad = format!("pending-cookies:{profile_id}");
        let plain = self.secrets.decrypt_with_aad(&blob, aad.as_bytes())?;
        let cookies: Vec<BrowserCookie> = serde_json::from_str(&plain)?;
        Ok(Some(cookies))
    }

    pub fn add(
        &self,
        profile_id: &str,
        cookies: &[BrowserCookie],
        now: i64,
    ) -> AppResult<usize> {
        let current = self.get(profile_id)?.unwrap_or_default();
        let merged = merge_cookies(&current, cookies);
        let json = serde_json::to_string(&merged)?;
        let encrypted = self.secrets.encrypt(&json)?;
        let count = merged.len() as i64;

        self.db.with_conn(|conn| {
            conn.execute(
                r#"
                INSERT INTO pending_cookies (profile_id, cookies_enc, count, created_at)
                VALUES (?1, ?2, ?3, ?4)
                ON CONFLICT(profile_id) DO UPDATE SET
                    cookies_enc = excluded.cookies_enc,
                    count = excluded.count,
                    created_at = excluded.created_at
                "#,
                params![profile_id, encrypted, count, now],
            )?;
            Ok(())
        })?;

        Ok(merged.len())
    }

    pub fn clear(&self, profile_id: &str) -> AppResult<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "DELETE FROM pending_cookies WHERE profile_id = ?1",
                params![profile_id],
            )?;
            Ok(())
        })
    }
}
