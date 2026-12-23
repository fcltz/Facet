use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionSource {
    Webstore,
    Crx,
    Zip,
    Folder,
    Builtin,
}

impl ExtensionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Webstore => "webstore",
            Self::Crx => "crx",
            Self::Zip => "zip",
            Self::Folder => "folder",
            Self::Builtin => "builtin",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "webstore" => Some(Self::Webstore),
            "crx" => Some(Self::Crx),
            "zip" => Some(Self::Zip),
            "folder" => Some(Self::Folder),
            "builtin" => Some(Self::Builtin),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionFileKind {
    Archive,
    Folder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionStorageArea {
    Local,
    Sync,
}

impl ExtensionStorageArea {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Sync => "sync",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "local" => Some(Self::Local),
            "sync" => Some(Self::Sync),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionConfigMode {
    Once,
    #[default]
    Always,
}

impl ExtensionConfigMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Always => "always",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "once" => Some(Self::Once),
            "always" => Some(Self::Always),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExtensionWarning {
    Proxy,
    Privacy,
    AllSites,
    Debugger,
    NativeMessaging,
    Cookies,
    Management,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionConfigInfo {
    pub area: ExtensionStorageArea,
    pub mode: ExtensionConfigMode,
    pub revision: i64,
    pub keys: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionSummary {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub manifest_version: i64,
    pub source: ExtensionSource,
    pub icon: Option<String>,
    pub permissions: Vec<String>,
    pub has_storage: bool,
    pub is_default: bool,
    pub apply_mode: ExtensionConfigMode,
    pub config: Option<ExtensionConfigInfo>,
    pub profile_count: usize,
    pub size_bytes: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionImportFileInput {
    pub kind: ExtensionFileKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionImportWebStoreInput {
    pub input: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionIdInput {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionReplaceInput {
    pub id: String,
    pub kind: ExtensionFileKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtensionImportStatus {
    Added,
    Updated,
    Reinstalled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionImportResult {
    pub extension: ExtensionSummary,
    pub status: ExtensionImportStatus,
    pub previous_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionSetDefaultInput {
    pub ids: Vec<String>,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionPreferencesInput {
    pub id: String,
    pub mode: ExtensionConfigMode,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ExtensionAssignTarget {
    AllActive(String),
    Ids(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionAssignInput {
    pub extension_id: String,
    pub profile_ids: ExtensionAssignTarget,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionAssignResult {
    pub changed: usize,
    pub running_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionDeleteInput {
    pub ids: Vec<String>,
    pub confirm_in_use: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionDeleteResult {
    pub count: usize,
    pub detached_profiles: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionConfigInput {
    pub area: ExtensionStorageArea,
    pub mode: ExtensionConfigMode,
    pub json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionSetConfigInput {
    pub id: String,
    pub config: Option<ExtensionConfigInput>,
    pub reapply: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionConfigData {
    pub area: ExtensionStorageArea,
    pub mode: ExtensionConfigMode,
    pub json: String,
    pub revision: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionCaptureInput {
    pub id: String,
    pub profile_id: String,
    pub area: ExtensionStorageArea,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionCaptureResult {
    pub json: String,
    pub keys: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionProfileStateInput {
    pub profile_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileExtensionState {
    pub extension_id: String,
    pub added_at: i64,
    pub first_loaded_at: Option<i64>,
    pub config_revision: Option<i64>,
    pub config_applied_at: Option<i64>,
    pub config_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionReapplyInput {
    pub profile_id: String,
    pub extension_ids: Vec<String>,
}
