use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CookieSameSite {
    Strict,
    Lax,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookiePartitionKey {
    pub top_level_site: String,
    pub has_cross_site_ancestor: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub expires: Option<f64>,
    pub http_only: bool,
    pub secure: bool,
    pub same_site: Option<CookieSameSite>,
    pub partition_key: Option<CookiePartitionKey>,
}

pub fn cookie_key(cookie: &BrowserCookie) -> String {
    let top_site = cookie
        .partition_key
        .as_ref()
        .map(|p| p.top_level_site.as_str())
        .unwrap_or("");
    format!(
        "{}\u{0000}{}\u{0000}{}\u{0000}{top_site}",
        cookie.name, cookie.domain, cookie.path
    )
}

pub fn merge_cookies(base: &[BrowserCookie], extra: &[BrowserCookie]) -> Vec<BrowserCookie> {
    let mut order: Vec<String> = Vec::with_capacity(base.len() + extra.len());
    let mut map: HashMap<String, BrowserCookie> = HashMap::with_capacity(base.len() + extra.len());
    for cookie in base.iter().chain(extra.iter()) {
        let key = cookie_key(cookie);
        if !map.contains_key(&key) {
            order.push(key.clone());
        }
        map.insert(key, cookie.clone());
    }
    order
        .into_iter()
        .filter_map(|k| map.remove(&k))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CookieFormat {
    Json,
    Netscape,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CookieSourceFormat {
    EditThisCookie,
    Cdp,
    Playwright,
    Netscape,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CookieRejectReason {
    InvalidFormat,
    InvalidName,
    InvalidValue,
    InvalidDomain,
    InvalidPath,
    TooLarge,
    HostPrefix,
    SecurePrefix,
    SameSiteNoneInsecure,
    PartitionedInsecure,
    InvalidPartition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookieRejection {
    pub position: usize,
    pub reason: CookieRejectReason,
    pub name: Option<String>,
    pub domain: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CookieParseError {
    Empty,
    TooLarge,
    InvalidJson,
    UnknownFormat,
    TooMany,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CookieParseOutcome {
    Ok {
        ok: bool,
        format: CookieSourceFormat,
        cookies: Vec<BrowserCookie>,
        rejected: Vec<CookieRejection>,
        expired: usize,
        duplicates: usize,
    },
    Err {
        ok: bool,
        error: CookieParseError,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookieImportInput {
    pub id: String,
    pub cookies: Vec<BrowserCookie>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CookieExportTarget {
    File,
    Clipboard,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookieExportInput {
    pub id: String,
    pub format: CookieFormat,
    pub target: CookieExportTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookieFailure {
    pub name: String,
    pub domain: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CookieApplyMode {
    Now,
    Pending,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookieImportResult {
    pub applied: CookieApplyMode,
    pub imported: usize,
    pub failed: Vec<CookieFailure>,
    pub pending: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookieExportResult {
    pub count: usize,
    pub file: Option<String>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookieStatus {
    pub pending: usize,
    pub pending_at: Option<i64>,
    pub running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookiesAppliedEvent {
    pub profile_id: String,
    pub imported: usize,
    pub failed: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PickedCookieFile {
    pub name: String,
    pub text: String,
}
