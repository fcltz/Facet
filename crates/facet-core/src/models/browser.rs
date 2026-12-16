use serde::{Deserialize, Serialize};

use super::common::BrowserKind;
use super::fingerprint::FingerprintCapabilities;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserKindInput {
    pub kind: BrowserKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserPathInput {
    pub kind: BrowserKind,
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserSource {
    Bundled,
    Detected,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserInfo {
    pub kind: BrowserKind,
    pub name: String,
    pub available: bool,
    pub executable_path: Option<String>,
    pub source: Option<BrowserSource>,
    pub product: Option<String>,
    pub user_agent: Option<String>,
    pub profiles_dir: String,
    pub error: Option<String>,
    pub checking: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint_capabilities: Option<FingerprintCapabilities>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowsersInfo {
    pub default_browser: BrowserKind,
    pub browsers: Vec<BrowserInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserCapabilitiesCacheEntry {
    pub executable_path: String,
    pub file_size: i64,
    pub mtime_ms: i64,
    pub capabilities_json: String,
    pub updated_at: i64,
}
