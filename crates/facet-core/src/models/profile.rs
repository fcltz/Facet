use serde::{Deserialize, Serialize};

use crate::error::AppErrorPayload;

use super::common::{BrowserKind, OsName};
use super::fingerprint::{FingerprintConfig, FingerprintSnapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeStatus {
    #[default]
    Stopped,
    Starting,
    Running,
    Stopping,
    Disconnected,
    Error,
}

impl RuntimeStatus {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Running | Self::Stopping | Self::Disconnected
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowSize {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LaunchOptions {
    pub startup_urls: Vec<String>,
    pub window: Option<WindowSize>,
    pub restore_tabs: bool,
    pub extra_args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub id: String,
    pub serial: i64,
    pub name: String,
    pub group_id: Option<String>,
    pub proxy_id: Option<String>,
    pub tag_ids: Vec<String>,
    pub extension_ids: Vec<String>,
    pub color: Option<String>,
    pub notes: String,
    pub browser: BrowserKind,
    pub os: OsName,
    pub user_agent: String,
    pub fingerprint: FingerprintConfig,
    pub launch_options: LaunchOptions,
    pub last_opened_at: Option<i64>,
    pub last_closed_at: Option<i64>,
    pub open_count: i64,
    pub deleted_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewProfile {
    pub id: String,
    pub name: String,
    pub group_id: Option<String>,
    pub proxy_id: Option<String>,
    pub tag_ids: Vec<String>,
    pub extension_ids: Vec<String>,
    pub color: Option<String>,
    pub notes: String,
    pub browser: BrowserKind,
    pub os: OsName,
    pub user_agent: String,
    pub fingerprint: FingerprintConfig,
    pub launch_options: LaunchOptions,
    pub last_opened_at: Option<i64>,
    pub last_closed_at: Option<i64>,
    pub open_count: i64,
    pub deleted_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileListItem {
    pub id: String,
    pub serial: i64,
    pub name: String,
    pub group_id: Option<String>,
    pub proxy_id: Option<String>,
    pub tag_ids: Vec<String>,
    pub extension_ids: Vec<String>,
    pub color: Option<String>,
    pub notes: String,
    pub browser: BrowserKind,
    pub os: OsName,
    pub user_agent: String,
    pub last_opened_at: Option<i64>,
    pub last_closed_at: Option<i64>,
    pub open_count: i64,
    pub deleted_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Profile {
    pub fn to_list_item(&self) -> ProfileListItem {
        ProfileListItem {
            id: self.id.clone(),
            serial: self.serial,
            name: self.name.clone(),
            group_id: self.group_id.clone(),
            proxy_id: self.proxy_id.clone(),
            tag_ids: self.tag_ids.clone(),
            extension_ids: self.extension_ids.clone(),
            color: self.color.clone(),
            notes: self.notes.clone(),
            browser: self.browser,
            os: self.os,
            user_agent: self.user_agent.clone(),
            last_opened_at: self.last_opened_at,
            last_closed_at: self.last_closed_at,
            open_count: self.open_count,
            deleted_at: self.deleted_at,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

pub fn format_serial(serial: i64) -> String {
    format!("{serial:02}")
}

pub fn profile_label(serial: i64, name: &str) -> String {
    format!("{} · {name}", format_serial(serial))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileCreateInput {
    pub name: String,
    #[serde(default)]
    pub browser: Option<BrowserKind>,
    pub os: OsName,
    pub group_id: Option<String>,
    pub proxy_id: Option<String>,
    pub tag_ids: Vec<String>,
    pub color: Option<String>,
    pub notes: String,
    pub launch_options: LaunchOptions,
    #[serde(default)]
    pub extension_ids: Option<Vec<String>>,
    #[serde(default)]
    pub fingerprint: Option<FingerprintConfig>,
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProfilePatchInput {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub browser: Option<BrowserKind>,
    #[serde(default)]
    pub os: Option<OsName>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub group_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub proxy_id: Option<Option<String>>,
    #[serde(default)]
    pub tag_ids: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub color: Option<Option<String>>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub launch_options: Option<LaunchOptions>,
    #[serde(default)]
    pub extension_ids: Option<Vec<String>>,
    #[serde(default)]
    pub fingerprint: Option<FingerprintConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileUpdateInput {
    pub id: String,
    pub patch: ProfilePatchInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProfileScope {
    Active,
    Trash,
    All,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileListInput {
    pub scope: ProfileScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkCreateInput {
    pub count: usize,
    pub name_prefix: String,
    #[serde(default)]
    pub browser: Option<BrowserKind>,
    pub os: OsName,
    pub group_id: Option<String>,
    pub proxy_id: Option<String>,
    pub tag_ids: Vec<String>,
    #[serde(default)]
    pub startup_urls: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveToGroupInput {
    pub ids: Vec<String>,
    pub group_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignProxyInput {
    pub ids: Vec<String>,
    pub proxy_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignProxyResult {
    pub updated: Vec<ProfileListItem>,
    pub running_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeActionFailure {
    pub id: String,
    pub error: AppErrorPayload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeActionResult {
    pub done: Vec<String>,
    pub failed: Vec<RuntimeActionFailure>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionPhase {
    Starting,
    Running,
    Disconnected,
}

impl SessionPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Disconnected => "disconnected",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "starting" => Some(Self::Starting),
            "running" => Some(Self::Running),
            "disconnected" => Some(Self::Disconnected),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileSession {
    pub profile_id: String,
    pub phase: SessionPhase,
    pub pid: Option<i64>,
    pub process_started_at: Option<String>,
    pub executable_path: String,
    pub user_data_dir: String,
    pub cdp_port: Option<i64>,
    pub ws_endpoint: Option<String>,
    pub engine_version: Option<String>,
    pub proxy_id: Option<String>,
    pub local_proxy_port: Option<i64>,
    pub extension_dirs: Option<Vec<String>>,
    pub fingerprint_snapshot: Option<FingerprintSnapshot>,
    pub started_at: i64,
}
