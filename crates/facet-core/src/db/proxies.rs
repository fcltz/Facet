use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, OptionalExtension};
use std::collections::HashSet;
use std::sync::Arc;
use url::Url;

use crate::db::{is_unique_constraint, Database};
use crate::error::{AppError, AppResult, ErrorCode};
use crate::models::proxy::{ProxyCheckOutcome, ProxyCheckStatus, ProxySummary, ProxyType};
use crate::secrets::SecretBox;

const CHUNK_SIZE: usize = 500;

#[derive(Debug, Clone)]
pub struct NewProxy {
    pub id: String,
    pub name: Option<String>,
    pub proxy_type: ProxyType,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Option<String>,
    pub change_ip_url: Option<String>,
    pub notes: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct ProxyRepoPatch {
    pub name: Option<Option<String>>,
    pub proxy_type: Option<ProxyType>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub username: Option<String>,
    pub notes: Option<String>,
    pub password: Option<Option<String>>,
    pub change_ip_url: Option<Option<String>>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxySecrets {
    pub password: Option<String>,
    pub change_ip_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyEndpoint {
    pub proxy_type: ProxyType,
    pub host: String,
    pub port: u16,
    pub username: String,
}

pub fn change_ip_host_of(raw_url: Option<&str>) -> Option<String> {
    let u = raw_url?.trim();
    if u.is_empty() {
        return None;
    }
    Url::parse(u)
        .ok()
        .and_then(|parsed| parsed.host_str().map(|h| match parsed.port() {
            Some(port) => format!("{h}:{port}"),
            None => h.to_string(),
        }))
}

fn duplicate_endpoint_error() -> AppError {
    AppError::with_details(
        ErrorCode::Conflict,
        "Já existe um proxy com este tipo, endereço, porta e usuário",
        serde_json::json!({
            "reason": "duplicateEndpoint",
            "entity": "proxy"
        }),
    )
}

const SELECT_SUMMARY_COLS: &str = "id, name, type, host, port, username, password_enc IS NOT NULL, change_ip_url_enc IS NOT NULL, change_ip_host, notes, check_status, checked_at, latency_ms, exit_ip, country_code, country_name, region, city, timezone, latitude, longitude, last_error, last_error_code, created_at, updated_at";

pub struct ProxyRepository {
    db: Arc<Database>,
    secrets: Arc<dyn SecretBox>,
}

impl ProxyRepository {
    pub fn new(db: Arc<Database>, secrets: Arc<dyn SecretBox>) -> Self {
        Self { db, secrets }
    }

    fn decode_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProxySummary> {
        let type_str: String = row.get(2)?;
        let proxy_type = ProxyType::from_db(&type_str).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                format!("Tipo de proxy inválido: {type_str}").into(),
            )
        })?;
        let status_str: String = row.get(10)?;
        let check_status = ProxyCheckStatus::from_db(&status_str).unwrap_or_default();
        let port_i64: i64 = row.get(4)?;

        Ok(ProxySummary {
            id: row.get(0)?,
            name: row.get(1)?,
            proxy_type,
            host: row.get(3)?,
            port: port_i64 as u16,
            username: row.get(5)?,
            has_password: row.get::<_, i64>(6)? != 0,
            rotating: row.get::<_, i64>(7)? != 0,
            change_ip_host: row.get(8)?,
            notes: row.get(9)?,
            check_status,
            checked_at: row.get(11)?,
            latency_ms: row.get(12)?,
            exit_ip: row.get(13)?,
            country_code: row.get(14)?,
            country_name: row.get(15)?,
            region: row.get(16)?,
            city: row.get(17)?,
            timezone: row.get(18)?,
            latitude: row.get(19)?,
            longitude: row.get(20)?,
            last_error: row.get(21)?,
            last_error_code: row.get(22)?,
            created_at: row.get(23)?,
            updated_at: row.get(24)?,
        })
    }

    pub fn list(&self) -> AppResult<Vec<ProxySummary>> {
        self.db.with_conn(|conn| {
            let sql = format!("SELECT {SELECT_SUMMARY_COLS} FROM proxies ORDER BY created_at ASC");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], Self::decode_summary)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn get(&self, id: &str) -> AppResult<Option<ProxySummary>> {
        self.db.with_conn(|conn| {
            let sql = format!("SELECT {SELECT_SUMMARY_COLS} FROM proxies WHERE id = ?1");
            conn.query_row(&sql, params![id], Self::decode_summary)
                .optional()
                .map_err(Into::into)
        })
    }

    pub fn get_many(&self, ids: &[String]) -> AppResult<Vec<ProxySummary>> {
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
            let mut out = Vec::with_capacity(unique.len());
            for chunk in unique.chunks(CHUNK_SIZE) {
                let placeholders = (1..=chunk.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT {SELECT_SUMMARY_COLS} FROM proxies WHERE id IN ({placeholders})"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(
                    params_from_iter(chunk.iter().map(|s| s.as_str())),
                    Self::decode_summary,
                )?;
                for row in rows {
                    out.push(row?);
                }
            }
            Ok(out)
        })
    }

    pub fn secrets(&self, id: &str) -> AppResult<Option<ProxySecrets>> {
        let row: Option<(Option<Vec<u8>>, Option<Vec<u8>>)> = self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT password_enc, change_ip_url_enc FROM proxies WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(Into::into)
        })?;

        let Some((password_enc, change_ip_url_enc)) = row else {
            return Ok(None);
        };
        let password_aad = format!("proxy-password:{id}");
        let change_ip_aad = format!("proxy-change-url:{id}");
        Ok(Some(ProxySecrets {
            password: password_enc
                .as_deref()
                .map(|b| self.secrets.decrypt_with_aad(b, password_aad.as_bytes()))
                .transpose()?,
            change_ip_url: change_ip_url_enc
                .as_deref()
                .map(|b| self.secrets.decrypt_with_aad(b, change_ip_aad.as_bytes()))
                .transpose()?,
        }))
    }

    pub fn find_by_endpoint(&self, endpoint: &ProxyEndpoint) -> AppResult<Option<ProxySummary>> {
        let host = endpoint.host.to_lowercase();
        self.db.with_conn(|conn| {
            let sql = format!(
                "SELECT {SELECT_SUMMARY_COLS} FROM proxies WHERE type = ?1 AND host = ?2 AND port = ?3 AND username = ?4"
            );
            conn.query_row(
                &sql,
                params![
                    endpoint.proxy_type.as_str(),
                    host,
                    i64::from(endpoint.port),
                    endpoint.username
                ],
                Self::decode_summary,
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn insert_many(&self, rows: &[NewProxy]) -> AppResult<Vec<ProxySummary>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        // Encrypt outside the transaction so vault errors abort before touching SQLite.
        let mut prepared = Vec::with_capacity(rows.len());
        for row in rows {
            let password_enc = row
                .password
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| self.secrets.encrypt(s))
                .transpose()?;
            let change_ip_url_clean = row.change_ip_url.as_deref().filter(|s| !s.is_empty());
            let change_ip_url_enc = change_ip_url_clean
                .map(|s| self.secrets.encrypt(s))
                .transpose()?;
            let change_ip_host = change_ip_host_of(change_ip_url_clean);
            prepared.push((row, password_enc, change_ip_url_enc, change_ip_host));
        }

        self.db.with_tx(|tx| {
            let mut stmt = tx.prepare(
                r#"
                INSERT INTO proxies (
                    id, name, type, host, port, username, password_enc,
                    change_ip_url_enc, change_ip_host, notes, created_at, updated_at
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                "#,
            )?;
            for (row, pass_enc, url_enc, url_host) in &prepared {
                stmt.execute(params![
                    row.id,
                    row.name,
                    row.proxy_type.as_str(),
                    row.host.to_lowercase(),
                    i64::from(row.port),
                    row.username,
                    pass_enc,
                    url_enc,
                    url_host,
                    row.notes,
                    row.created_at,
                    row.updated_at,
                ])
                .map_err(|e| {
                    if is_unique_constraint(&e) {
                        duplicate_endpoint_error()
                    } else {
                        AppError::from(e)
                    }
                })?;
            }
            Ok(())
        })?;

        let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        self.get_many(&ids)
    }

    pub fn update(&self, id: &str, patch: &ProxyRepoPatch) -> AppResult<ProxySummary> {
        let current = self
            .get(id)?
            .ok_or_else(|| AppError::not_found(format!("Proxy não encontrado: {id}")))?;

        let password_enc_update: Option<Option<Vec<u8>>> = match &patch.password {
            None => None,
            Some(None) => Some(None),
            Some(Some(p)) if p.is_empty() => Some(None),
            Some(Some(p)) => Some(Some(self.secrets.encrypt(p)?)),
        };

        let change_ip_update: Option<(Option<Vec<u8>>, Option<String>)> = match &patch.change_ip_url
        {
            None => None,
            Some(None) => Some((None, None)),
            Some(Some(u)) if u.trim().is_empty() => Some((None, None)),
            Some(Some(u)) => {
                let enc = self.secrets.encrypt(u)?;
                let host = change_ip_host_of(Some(u));
                Some((Some(enc), host))
            }
        };

        let next_type = patch.proxy_type.unwrap_or(current.proxy_type);
        let next_host = patch
            .host
            .as_ref()
            .map(|h| h.to_lowercase())
            .unwrap_or_else(|| current.host.clone());
        let next_port = patch.port.unwrap_or(current.port);
        let next_username = patch
            .username
            .as_ref()
            .cloned()
            .unwrap_or_else(|| current.username.clone());

        let endpoint_changed = next_type != current.proxy_type
            || next_host != current.host
            || next_port != current.port
            || next_username != current.username;

        let mut assignments: Vec<String> = vec!["updated_at = ?".to_string()];
        let mut values: Vec<SqlValue> = vec![SqlValue::Integer(patch.updated_at)];

        if let Some(name_opt) = &patch.name {
            assignments.push("name = ?".to_string());
            values.push(match name_opt {
                Some(n) => SqlValue::Text(n.clone()),
                None => SqlValue::Null,
            });
        }
        if patch.proxy_type.is_some() {
            assignments.push("type = ?".to_string());
            values.push(SqlValue::Text(next_type.as_str().to_string()));
        }
        if patch.host.is_some() {
            assignments.push("host = ?".to_string());
            values.push(SqlValue::Text(next_host));
        }
        if patch.port.is_some() {
            assignments.push("port = ?".to_string());
            values.push(SqlValue::Integer(i64::from(next_port)));
        }
        if patch.username.is_some() {
            assignments.push("username = ?".to_string());
            values.push(SqlValue::Text(next_username));
        }
        if let Some(notes) = &patch.notes {
            assignments.push("notes = ?".to_string());
            values.push(SqlValue::Text(notes.clone()));
        }
        if let Some(enc_opt) = password_enc_update {
            assignments.push("password_enc = ?".to_string());
            values.push(match enc_opt {
                Some(b) => SqlValue::Blob(b),
                None => SqlValue::Null,
            });
        }
        if let Some((url_enc_opt, host_opt)) = change_ip_update {
            assignments.push("change_ip_url_enc = ?".to_string());
            values.push(match url_enc_opt {
                Some(b) => SqlValue::Blob(b),
                None => SqlValue::Null,
            });
            assignments.push("change_ip_host = ?".to_string());
            values.push(match host_opt {
                Some(h) => SqlValue::Text(h),
                None => SqlValue::Null,
            });
        }

        if endpoint_changed || patch.password.is_some() {
            assignments.push("check_status = 'unknown'".to_string());
            assignments.push("checked_at = NULL".to_string());
            assignments.push("latency_ms = NULL".to_string());
            assignments.push("last_error = NULL".to_string());
            assignments.push("last_error_code = NULL".to_string());
            if endpoint_changed {
                assignments.push("exit_ip = NULL".to_string());
                assignments.push("country_code = NULL".to_string());
                assignments.push("country_name = NULL".to_string());
                assignments.push("region = NULL".to_string());
                assignments.push("city = NULL".to_string());
                assignments.push("timezone = NULL".to_string());
                assignments.push("latitude = NULL".to_string());
                assignments.push("longitude = NULL".to_string());
            }
        }

        values.push(SqlValue::Text(id.to_string()));
        let sql = format!("UPDATE proxies SET {} WHERE id = ?", assignments.join(", "));

        self.db.with_conn(|conn| {
            conn.execute(&sql, params_from_iter(values))
                .map_err(|e| {
                    if is_unique_constraint(&e) {
                        duplicate_endpoint_error()
                    } else {
                        AppError::from(e)
                    }
                })?;
            Ok(())
        })?;

        self.get(id)?
            .ok_or_else(|| AppError::not_found(format!("Proxy não encontrado: {id}")))
    }

    pub fn save_check(&self, id: &str, outcome: &ProxyCheckOutcome) -> AppResult<ProxySummary> {
        let error_msg = outcome.error.as_ref().map(|e| e.message.clone());
        let error_code = outcome
            .error
            .as_ref()
            .and_then(|e| serde_json::to_value(e.code).ok())
            .and_then(|v| v.as_str().map(|s| s.to_string()));

        let update_geo = outcome.status == ProxyCheckStatus::Online || outcome.exit_ip.is_some();
        let latency = if outcome.status == ProxyCheckStatus::Online {
            outcome.latency_ms
        } else {
            None
        };

        let changes = self.db.with_conn(|conn| {
            if update_geo {
                conn.execute(
                    r#"
                    UPDATE proxies SET
                        check_status = ?1,
                        checked_at = ?2,
                        latency_ms = ?3,
                        exit_ip = ?4,
                        country_code = ?5,
                        country_name = ?6,
                        region = ?7,
                        city = ?8,
                        timezone = ?9,
                        latitude = ?10,
                        longitude = ?11,
                        last_error = ?12,
                        last_error_code = ?13
                    WHERE id = ?14
                    "#,
                    params![
                        outcome.status.as_str(),
                        outcome.checked_at,
                        latency,
                        outcome.exit_ip,
                        outcome.country_code,
                        outcome.country_name,
                        outcome.region,
                        outcome.city,
                        outcome.timezone,
                        outcome.latitude,
                        outcome.longitude,
                        error_msg,
                        error_code,
                        id
                    ],
                )
            } else {
                conn.execute(
                    r#"
                    UPDATE proxies SET
                        check_status = ?1,
                        checked_at = ?2,
                        latency_ms = NULL,
                        last_error = ?3,
                        last_error_code = ?4
                    WHERE id = ?5
                    "#,
                    params![
                        outcome.status.as_str(),
                        outcome.checked_at,
                        error_msg,
                        error_code,
                        id
                    ],
                )
            }
            .map_err(AppError::from)
        })?;

        if changes == 0 {
            return Err(AppError::not_found(format!("Proxy não encontrado: {id}")));
        }

        self.get(id)?
            .ok_or_else(|| AppError::not_found(format!("Proxy não encontrado: {id}")))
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
                let sql = format!("DELETE FROM proxies WHERE id IN ({placeholders})");
                deleted += tx.execute(
                    &sql,
                    params_from_iter(chunk.iter().map(|s| s.as_str())),
                )?;
            }
            Ok(deleted)
        })
    }
}
