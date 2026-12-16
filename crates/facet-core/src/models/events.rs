use serde::{Deserialize, Serialize};

use crate::error::AppErrorPayload;

use super::extension::ExtensionSummary;
use super::profile::{ProfileListItem, RuntimeStatus};
use super::proxy::ProxySummary;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FingerprintChangedEvent {
    pub profile_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeStatusEvent {
    pub profile_id: String,
    pub status: RuntimeStatus,
    pub error: Option<AppErrorPayload>,
    pub at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfilesChangedEvent {
    pub upserted: Vec<ProfileListItem>,
    pub removed_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CatalogEntity {
    Groups,
    Tags,
    Proxies,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogChangedEvent {
    pub entity: CatalogEntity,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxiesChangedEvent {
    pub upserted: Vec<ProxySummary>,
    pub removed_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyHealthEvent {
    pub profile_id: String,
    pub failures: usize,
    pub last_error: Option<String>,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeTrafficEvent {
    pub profile_id: String,
    pub bytes_per_second: u64,
    pub total: u64,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionsChangedEvent {
    pub upserted: Vec<ExtensionSummary>,
    pub removed_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionConfigResultEvent {
    pub profile_id: String,
    pub extension_id: String,
    pub ok: bool,
    pub error: Option<AppErrorPayload>,
    pub at: i64,
}
