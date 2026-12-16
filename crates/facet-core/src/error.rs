use serde::de::{self, MapAccess, Visitor};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    FingerprintUnsupported,
    FingerprintFailed,
    FingerprintGeoRequired,
    ValidationError,
    NotFound,
    Conflict,
    ProfileRunning,
    UnknownChannel,
    ForbiddenSender,
    Internal,
    BrowserNotFound,
    BrowserStartFailed,
    BrowserStopFailed,
    BrowserDisconnected,
    ProfileInUse,
    ProxyUnavailable,
    ProxyAuthFailed,
    ProxyUnreachable,
    ProxyTimeout,
    ProxyInUse,
    ProxyRotateFailed,
    ProxyRealIp,
    #[serde(rename = "GEOIP_FAILED")]
    GeoipFailed,
    ExtensionInvalid,
    ExtensionDownloadFailed,
    ExtensionUnavailable,
    ExtensionNotLoaded,
    ExtensionConfigFailed,
    ExtensionInUse,
    SecretUnavailable,
    #[serde(rename = "IO_ERROR")]
    IoError,
    Cancelled,
    JobBusy,
    TransferInvalid,
    TransferPassword,
    BackupInvalid,
    ProfilesRootInvalid,
    CloudNotConfigured,
    CloudAuthFailed,
    CloudSyncFailed,
    CloudDecryptFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidationIssue {
    pub path: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppErrorPayload {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct AppError {
    pub code: ErrorCode,
    pub message: String,
    pub details: Option<serde_json::Value>,
}

impl AppError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(
        code: ErrorCode,
        message: impl Into<String>,
        details: serde_json::Value,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            details: Some(details),
        }
    }

    pub fn validation(message: impl Into<String>, issues: Vec<ValidationIssue>) -> Self {
        Self::with_details(
            ErrorCode::ValidationError,
            message,
            serde_json::to_value(issues).unwrap_or(serde_json::Value::Null),
        )
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    pub fn io(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::IoError, message)
    }

    pub fn secret_unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::SecretUnavailable, message)
    }

    pub fn to_payload(&self) -> AppErrorPayload {
        AppErrorPayload {
            code: self.code,
            message: self.message.clone(),
            details: self.details.clone(),
        }
    }

    pub fn from_payload(payload: AppErrorPayload) -> Self {
        Self {
            code: payload.code,
            message: payload.message,
            details: payload.details,
        }
    }
}

impl From<std::io::Error> for AppError {
    fn from(err: std::io::Error) -> Self {
        Self::io(err.to_string())
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(err: rusqlite::Error) -> Self {
        Self::internal(format!("SQLite error: {err}"))
    }
}

impl From<serde_json::Error> for AppError {
    fn from(err: serde_json::Error) -> Self {
        Self::internal(format!("JSON error: {err}"))
    }
}

pub type AppResult<T> = Result<T, AppError>;

/// IPC response envelope compatible with `{ ok: true, data }` | `{ ok: false, error }`.
#[derive(Debug, Clone, PartialEq)]
pub enum IpcResult<T> {
    Ok(T),
    Err(AppErrorPayload),
}

impl<T> IpcResult<T> {
    pub fn ok(data: T) -> Self {
        Self::Ok(data)
    }

    pub fn err(error: AppErrorPayload) -> Self {
        Self::Err(error)
    }

    pub fn from_result(result: AppResult<T>) -> Self {
        match result {
            Ok(data) => Self::Ok(data),
            Err(err) => Self::Err(err.to_payload()),
        }
    }

    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok(_))
    }
}

impl<T> From<AppResult<T>> for IpcResult<T> {
    fn from(result: AppResult<T>) -> Self {
        Self::from_result(result)
    }
}

impl<T: Serialize> Serialize for IpcResult<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Ok(data) => {
                let mut st = serializer.serialize_struct("IpcResult", 2)?;
                st.serialize_field("ok", &true)?;
                st.serialize_field("data", data)?;
                st.end()
            }
            Self::Err(error) => {
                let mut st = serializer.serialize_struct("IpcResult", 2)?;
                st.serialize_field("ok", &false)?;
                st.serialize_field("error", error)?;
                st.end()
            }
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for IpcResult<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct IpcResultVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for IpcResultVisitor<T> {
            type Value = IpcResult<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an IPC result object with `ok` and `data` or `error`")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut ok: Option<bool> = None;
                let mut data: Option<serde_json::Value> = None;
                let mut error: Option<AppErrorPayload> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "ok" => ok = Some(map.next_value()?),
                        "data" => data = Some(map.next_value()?),
                        "error" => error = Some(map.next_value()?),
                        _ => {
                            let _: serde_json::Value = map.next_value()?;
                        }
                    }
                }

                match ok {
                    Some(true) => {
                        let raw = data.unwrap_or(serde_json::Value::Null);
                        let parsed = T::deserialize(raw).map_err(de::Error::custom)?;
                        Ok(IpcResult::Ok(parsed))
                    }
                    Some(false) => {
                        let err = error.ok_or_else(|| de::Error::missing_field("error"))?;
                        Ok(IpcResult::Err(err))
                    }
                    None => Err(de::Error::missing_field("ok")),
                }
            }
        }

        deserializer.deserialize_map(IpcResultVisitor(std::marker::PhantomData))
    }
}
