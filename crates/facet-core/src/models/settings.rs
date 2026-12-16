use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use super::backup::{BackupConfig, BackupState};
use super::cloud::CloudSyncConfig;
use super::common::{BrowserKind, GeoIpProvider, Language, Theme};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OptionalProfileColumn {
    Serial,
    Group,
    Tags,
    Proxy,
    System,
    LastOpened,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResizableProfileColumn {
    Serial,
    Name,
    Status,
    Group,
    Tags,
    Proxy,
    System,
    LastOpened,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ProfileTablePreferences {
    pub hidden: Vec<OptionalProfileColumn>,
    pub widths: HashMap<ResizableProfileColumn, u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct BrowserPaths {
    pub ungoogled: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProfileIdentitySettings {
    pub in_browser: bool,
    pub taskbar: bool,
}

impl Default for ProfileIdentitySettings {
    fn default() -> Self {
        Self {
            in_browser: true,
            taskbar: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_start_page() -> String {
    "https://browserscan.net/".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppSettings {
    pub theme: Theme,
    pub language: Language,
    pub sidebar_collapsed: bool,
    pub profile_table: ProfileTablePreferences,
    pub default_browser: BrowserKind,
    pub browser_paths: BrowserPaths,
    pub geo_ip_provider: GeoIpProvider,
    pub close_extension_startup_tabs: bool,
    pub start_page: String,
    pub profiles_root: String,
    pub profile_identity: ProfileIdentitySettings,
    pub backup: BackupConfig,
    pub backup_state: BackupState,
    pub onboarding_completed: bool,
    #[serde(default = "default_true")]
    pub browser_auto_update: bool,
    #[serde(default)]
    pub cloud: CloudSyncConfig,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: Theme::System,
            language: Language::PtBr,
            sidebar_collapsed: false,
            profile_table: ProfileTablePreferences::default(),
            default_browser: BrowserKind::Ungoogled,
            browser_paths: BrowserPaths::default(),
            geo_ip_provider: GeoIpProvider::Auto,
            close_extension_startup_tabs: true,
            start_page: default_start_page(),
            profiles_root: String::new(),
            profile_identity: ProfileIdentitySettings::default(),
            backup: BackupConfig::default(),
            backup_state: BackupState::default(),
            onboarding_completed: false,
            browser_auto_update: true,
            cloud: CloudSyncConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SettingsPatch {
    #[serde(default)]
    pub theme: Option<Theme>,
    #[serde(default)]
    pub language: Option<Language>,
    #[serde(default)]
    pub sidebar_collapsed: Option<bool>,
    #[serde(default)]
    pub profile_table: Option<ProfileTablePreferences>,
    #[serde(default)]
    pub default_browser: Option<BrowserKind>,
    #[serde(default)]
    pub browser_paths: Option<BrowserPaths>,
    #[serde(default)]
    pub geo_ip_provider: Option<GeoIpProvider>,
    #[serde(default)]
    pub close_extension_startup_tabs: Option<bool>,
    #[serde(default)]
    pub start_page: Option<String>,
    #[serde(default)]
    pub profile_identity: Option<ProfileIdentitySettings>,
    #[serde(default)]
    pub backup: Option<BackupConfig>,
    #[serde(default)]
    pub onboarding_completed: Option<bool>,
    #[serde(default)]
    pub browser_auto_update: Option<bool>,
    #[serde(default)]
    pub cloud: Option<CloudSyncConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProfilesRootPickTarget {
    Choose,
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfilesRootPickInput {
    pub target: ProfilesRootPickTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProfilesRootProblem {
    Same,
    NotEmpty,
    InsideData,
    Link,
    TooLong,
    NotWritable,
    NoSpace,
    Running,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfilesRootCandidate {
    pub token: String,
    pub path: String,
    pub is_default: bool,
    pub profiles: usize,
    pub bytes: u64,
    pub free_bytes: Option<u64>,
    pub same_volume: bool,
    pub problem: Option<ProfilesRootProblem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfilesRootMoveInput {
    pub job_id: String,
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfilesRootMoveResult {
    pub root: String,
    pub moved: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeoIpTokenInput {
    pub token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeoIpTokenStatus {
    pub configured: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppVersions {
    pub electron: String,
    pub chrome: String,
    pub node: String,
    pub v8: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub name: String,
    pub version: String,
    pub stage: u32,
    pub platform: String,
    pub arch: String,
    pub versions: AppVersions,
    pub user_data_dir: String,
    pub is_packaged: bool,
    pub host_timezone: String,
    pub preview_engine_major: u32,
}
