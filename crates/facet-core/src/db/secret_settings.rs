use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use std::sync::Arc;

use crate::db::Database;
use crate::error::AppResult;
use crate::secrets::SecretBox;

const SECRET_PREFIX: &str = "secret.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretSettingKey {
    GeoIpToken,
    CloudSecretKey,
    CloudPassphrase,
}

impl SecretSettingKey {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GeoIpToken => "geoIpToken",
            Self::CloudSecretKey => "cloudSecretKey",
            Self::CloudPassphrase => "cloudPassphrase",
        }
    }
}

pub struct SecretSettingsRepository {
    db: Arc<Database>,
    secrets: Arc<dyn SecretBox>,
}

impl SecretSettingsRepository {
    pub fn new(db: Arc<Database>, secrets: Arc<dyn SecretBox>) -> Self {
        Self { db, secrets }
    }

    fn full_key(key: SecretSettingKey) -> String {
        format!("{SECRET_PREFIX}{}", key.as_str())
    }

    fn raw_value(&self, key: SecretSettingKey) -> AppResult<Option<String>> {
        let id = Self::full_key(key);
        self.db.with_conn(|conn| {
            let row: Option<String> = conn
                .query_row(
                    "SELECT value FROM settings WHERE key = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?;
            match row {
                Some(json_str) => match serde_json::from_str::<serde_json::Value>(&json_str) {
                    Ok(serde_json::Value::String(s)) => Ok(Some(s)),
                    _ => Ok(None),
                },
                None => Ok(None),
            }
        })
    }

    pub fn has(&self, key: SecretSettingKey) -> AppResult<bool> {
        Ok(self.raw_value(key)?.is_some())
    }

    pub fn get(&self, key: SecretSettingKey) -> AppResult<Option<String>> {
        let Some(encoded) = self.raw_value(key)? else {
            return Ok(None);
        };
        let bytes = BASE64
            .decode(encoded.trim())
            .map_err(|_| crate::error::AppError::secret_unavailable("Segredo base64 inválido"))?;
        let aad = match key {
            SecretSettingKey::GeoIpToken => b"geo-ip-token".as_slice(),
            _ => b"".as_slice(),
        };
        let plain = self.secrets.decrypt_with_aad(&bytes, aad)?;
        Ok(Some(plain))
    }

    pub fn set(&self, key: SecretSettingKey, value: Option<&str>) -> AppResult<()> {
        let id = Self::full_key(key);
        match value {
            None => {
                self.db.with_conn(|conn| {
                    conn.execute("DELETE FROM settings WHERE key = ?1", params![id])?;
                    Ok(())
                })
            }
            Some(plain) => {
                let encrypted = self.secrets.encrypt(plain)?;
                let encoded = BASE64.encode(encrypted);
                let json_val = serde_json::to_string(&encoded)?;
                let now = Utc::now().timestamp_millis();
                self.db.with_conn(|conn| {
                    conn.execute(
                        r#"
                        INSERT INTO settings (key, value, updated_at) VALUES (?1, ?2, ?3)
                        ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                        "#,
                        params![id, json_val, now],
                    )?;
                    Ok(())
                })
            }
        }
    }
}
