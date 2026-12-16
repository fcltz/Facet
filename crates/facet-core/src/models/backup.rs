use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum BackupInterval {
    #[default]
    Off,
    Daily,
    Weekly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BackupConfig {
    pub interval: BackupInterval,
    pub keep: u32,
    pub folder: String,
    pub include_profiles: bool,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            interval: BackupInterval::Off,
            keep: 7,
            folder: String::new(),
            include_profiles: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct BackupState {
    pub last_at: Option<i64>,
    pub last_file: Option<String>,
    pub last_error: Option<String>,
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupAppInfo {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupManifest {
    pub format: u32,
    pub kind: String,
    pub app: BackupAppInfo,
    pub created_at: i64,
    pub machine: String,
    pub includes_profiles: bool,
    pub profiles: Vec<String>,
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupRunInput {
    pub job_id: String,
    pub include_profiles: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupResult {
    pub file_name: String,
    pub bytes: u64,
    pub profiles: usize,
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreCandidate {
    pub token: String,
    pub file_name: String,
    pub created_at: i64,
    pub app_version: String,
    pub includes_profiles: bool,
    pub profiles: usize,
    pub other_machine: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreTokenInput {
    pub token: String,
}
