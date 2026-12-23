pub mod s3_client;
pub mod sync_service;

use serde::{Deserialize, Serialize};

use crate::models::common::OsName;
use crate::models::proxy::PasswordChange;

pub use crate::models::cloud::{
    CloudProfileRecord, CloudSyncConfig, CloudSyncResult, CloudTestResult,
};
pub use s3_client::{PutObjectOutput, S3Client, S3Config, S3ObjectMeta, S3ObjectSummary};
pub use sync_service::{
    CloudEncryptedHeader, CloudRemoteManifest, CloudSyncDeps, CloudSyncService,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudStatus {
    pub config: CloudSyncConfig,
    pub has_secret_key: bool,
    pub has_encryption_password: bool,
    pub profiles: Vec<CloudProfileRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudConfigureInput {
    pub config: CloudSyncConfig,
    pub secret_access_key: PasswordChange,
    pub encryption_password: PasswordChange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCloudProfile {
    pub profile_id: String,
    pub name: Option<String>,
    pub remote_key: String,
    pub size_bytes: u64,
    pub encrypted: bool,
    pub updated_at: i64,
    pub local_synced_at: Option<i64>,
    pub os: OsName,
    pub content_sha256: String,
    pub exists_locally: bool,
}
