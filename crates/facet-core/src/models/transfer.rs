use serde::{Deserialize, Serialize};

use crate::error::AppErrorPayload;

use super::common::{BrowserKind, OsName};
use super::fingerprint::FingerprintConfig;
use super::profile::LaunchOptions;
use super::proxy::ProxyType;

pub const PACKAGE_FORMAT: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportOptions {
    pub browser_data: bool,
    pub cookies: bool,
    pub extensions: bool,
    pub proxy: bool,
    pub proxy_secrets: bool,
    pub password: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferExportInput {
    pub job_id: String,
    pub ids: Vec<String>,
    pub options: ExportOptions,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferExportResult {
    pub file: Option<String>,
    pub profiles: usize,
    pub bytes: u64,
    pub cookies: usize,
    pub stopped: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageProxy {
    #[serde(rename = "type")]
    pub proxy_type: ProxyType,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub name: Option<String>,
    pub password: Option<String>,
    pub change_ip_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageProfile {
    pub name: String,
    pub notes: String,
    pub color: Option<String>,
    #[serde(default)]
    pub browser: Option<BrowserKind>,
    pub os: OsName,
    pub fingerprint: FingerprintConfig,
    pub launch_options: LaunchOptions,
    pub last_urls: Vec<String>,
    pub group: Option<String>,
    pub tags: Vec<String>,
    pub extension_ids: Vec<String>,
    pub proxy: Option<PackageProxy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageAppInfo {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageProfileEntry {
    pub key: String,
    pub name: String,
    pub os: OsName,
    pub data: bool,
    pub data_bytes: u64,
    pub cookies: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageExtensionEntry {
    pub id: String,
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageManifest {
    pub format: u32,
    pub kind: String,
    pub app: PackageAppInfo,
    pub created_at: i64,
    pub engine: Option<String>,
    pub profiles: Vec<PackageProfileEntry>,
    pub extensions: Vec<PackageExtensionEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KdfParams {
    pub name: String,
    #[serde(rename = "N")]
    pub n: u32,
    pub r: u32,
    pub p: u32,
    pub salt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncryptedManifest {
    pub format: u32,
    pub kind: String,
    pub app: PackageAppInfo,
    pub created_at: i64,
    pub kdf: KdfParams,
    pub verifier: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferPreviewProxy {
    #[serde(rename = "type")]
    pub proxy_type: ProxyType,
    pub host: String,
    pub port: u16,
    pub has_password: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferPreviewProfile {
    pub key: String,
    pub name: String,
    pub os: OsName,
    pub data: bool,
    pub data_bytes: u64,
    pub cookies: usize,
    pub group: Option<String>,
    pub tags: Vec<String>,
    pub proxy: Option<TransferPreviewProxy>,
    pub extension_ids: Vec<String>,
    pub extensions_missing: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferPreviewExtension {
    pub id: String,
    pub name: String,
    pub version: String,
    pub in_library: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferPreview {
    pub token: String,
    pub file_name: String,
    pub encrypted: bool,
    pub locked: bool,
    pub created_at: i64,
    pub app_version: String,
    pub engine: Option<String>,
    pub engine_newer: bool,
    pub profiles: Vec<TransferPreviewProfile>,
    pub extensions: Vec<TransferPreviewExtension>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferTokenInput {
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferUnlockInput {
    pub token: String,
    pub password: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferImportInput {
    pub token: String,
    pub job_id: String,
    pub keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferFailedItem {
    pub name: String,
    pub error: AppErrorPayload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferImportResult {
    pub created_ids: Vec<String>,
    pub proxies_created: usize,
    pub groups_created: usize,
    pub tags_created: usize,
    pub extensions_installed: usize,
    pub cookies: usize,
    pub failed: Vec<TransferFailedItem>,
}
