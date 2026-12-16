use rusqlite::{params, OptionalExtension};
use std::sync::Arc;

use crate::db::Database;
use crate::error::{AppError, AppResult};
use crate::models::fingerprint::FingerprintSnapshot;
use crate::models::profile::{ProfileSession, SessionPhase};

pub struct SessionRepository {
    db: Arc<Database>,
}

impl SessionRepository {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    fn decode_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProfileSession> {
        let phase_str: String = row.get(1)?;
        let phase = SessionPhase::from_db(&phase_str).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                format!("Fase de sessão inválida: {phase_str}").into(),
            )
        })?;
        let ext_dirs_json: Option<String> = row.get(11)?;
        let extension_dirs = match ext_dirs_json {
            Some(s) => serde_json::from_str::<Vec<String>>(&s).ok(),
            None => None,
        };
        let snapshot_json: Option<String> = row.get(12)?;
        let fingerprint_snapshot = match snapshot_json {
            Some(s) => serde_json::from_str::<FingerprintSnapshot>(&s).ok(),
            None => None,
        };

        Ok(ProfileSession {
            profile_id: row.get(0)?,
            phase,
            pid: row.get(2)?,
            process_started_at: row.get(3)?,
            executable_path: row.get(4)?,
            user_data_dir: row.get(5)?,
            cdp_port: row.get(6)?,
            ws_endpoint: row.get(7)?,
            engine_version: row.get(8)?,
            proxy_id: row.get(9)?,
            local_proxy_port: row.get(10)?,
            extension_dirs,
            fingerprint_snapshot,
            started_at: row.get(13)?,
        })
    }

    pub fn list(&self) -> AppResult<Vec<ProfileSession>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT profile_id, phase, pid, process_started_at, executable_path, user_data_dir, cdp_port, ws_endpoint, engine_version, proxy_id, local_proxy_port, extension_dirs, fingerprint_snapshot, started_at FROM profile_sessions",
            )?;
            let rows = stmt.query_map([], Self::decode_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn get(&self, profile_id: &str) -> AppResult<Option<ProfileSession>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT profile_id, phase, pid, process_started_at, executable_path, user_data_dir, cdp_port, ws_endpoint, engine_version, proxy_id, local_proxy_port, extension_dirs, fingerprint_snapshot, started_at FROM profile_sessions WHERE profile_id = ?1",
                params![profile_id],
                Self::decode_row,
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn save(&self, session: &ProfileSession) -> AppResult<()> {
        let ext_dirs_json = session
            .extension_dirs
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let snapshot_json = session
            .fingerprint_snapshot
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;

        self.db.with_conn(|conn| {
            conn.execute(
                r#"
                INSERT INTO profile_sessions (
                    profile_id, phase, pid, process_started_at, executable_path, user_data_dir,
                    cdp_port, ws_endpoint, engine_version, proxy_id, local_proxy_port,
                    extension_dirs, fingerprint_snapshot, started_at
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                ON CONFLICT(profile_id) DO UPDATE SET
                    phase = excluded.phase,
                    pid = excluded.pid,
                    process_started_at = excluded.process_started_at,
                    executable_path = excluded.executable_path,
                    user_data_dir = excluded.user_data_dir,
                    cdp_port = excluded.cdp_port,
                    ws_endpoint = excluded.ws_endpoint,
                    engine_version = excluded.engine_version,
                    proxy_id = excluded.proxy_id,
                    local_proxy_port = excluded.local_proxy_port,
                    extension_dirs = excluded.extension_dirs,
                    fingerprint_snapshot = excluded.fingerprint_snapshot,
                    started_at = excluded.started_at
                "#,
                params![
                    session.profile_id,
                    session.phase.as_str(),
                    session.pid,
                    session.process_started_at,
                    session.executable_path,
                    session.user_data_dir,
                    session.cdp_port,
                    session.ws_endpoint,
                    session.engine_version,
                    session.proxy_id,
                    session.local_proxy_port,
                    ext_dirs_json,
                    snapshot_json,
                    session.started_at
                ],
            )?;
            Ok(())
        })
    }

    pub fn delete(&self, profile_id: &str) -> AppResult<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "DELETE FROM profile_sessions WHERE profile_id = ?1",
                params![profile_id],
            )?;
            Ok(())
        })
    }

    pub fn get_urls(&self, profile_id: &str) -> AppResult<Vec<String>> {
        self.db.with_conn(|conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT last_urls FROM profiles WHERE id = ?1",
                    params![profile_id],
                    |row| row.get(0),
                )
                .optional()?;
            match raw {
                Some(s) => serde_json::from_str::<Vec<String>>(&s).map_err(AppError::from),
                None => Ok(Vec::new()),
            }
        })
    }

    pub fn save_urls(&self, profile_id: &str, urls: &[String]) -> AppResult<()> {
        let json = serde_json::to_string(urls)?;
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE profiles SET last_urls = ?1 WHERE id = ?2",
                params![json, profile_id],
            )?;
            Ok(())
        })
    }
}
