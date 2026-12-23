use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::constants::LIMITS;
use crate::db::PendingCookieRepository;
use crate::error::{AppResult, ErrorCode};
use crate::logger::Logger;
use crate::models::cookies::{
    cookie_key, merge_cookies, BrowserCookie, CookieFailure, CookieFormat, CookieParseError,
    CookieParseOutcome, CookiePartitionKey, CookieRejectReason, CookieRejection, CookieSameSite,
    CookieSourceFormat, CookiesAppliedEvent,
};

use super::cdp::CdpClient;

const BATCH_SIZE: usize = 200;
const CDP_TIMEOUT_MS: u64 = 15_000;

fn has_control(value: &str) -> bool {
    value.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn is_ipv4(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().map(|n| n <= 255).unwrap_or(false))
}

fn valid_label(label: &str) -> bool {
    if label.is_empty() || label.len() > 63 {
        return false;
    }
    let bytes = label.as_bytes();
    let is_edge = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
    let is_mid = |b: u8| is_edge(b) || b == b'-';
    if bytes.len() == 1 {
        return is_edge(bytes[0]);
    }
    is_edge(bytes[0]) && is_edge(bytes[bytes.len() - 1]) && bytes[1..bytes.len() - 1].iter().all(|&b| is_mid(b))
}

fn valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if is_ipv4(host) {
        return true;
    }
    if host.starts_with('[') && host.ends_with(']') {
        let inner = &host[1..host.len() - 1];
        return !inner.is_empty()
            && inner
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b':' | b'.'));
    }
    host.split('.').all(valid_label)
}

fn is_ip(host: &str) -> bool {
    is_ipv4(host) || host.starts_with('[')
}

fn value_to_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn same_site_from(value: Option<&Value>) -> Option<CookieSameSite> {
    let s = value?.as_str()?.trim().to_ascii_lowercase();
    match s.as_str() {
        "strict" => Some(CookieSameSite::Strict),
        "lax" => Some(CookieSameSite::Lax),
        "none" | "no_restriction" => Some(CookieSameSite::None),
        _ => None,
    }
}

fn expires_from(value: Option<&Value>) -> Option<f64> {
    let v = value?;
    let num = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) if !s.trim().is_empty() => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if num.is_finite() && num > 0.0 {
        Some(num)
    } else {
        None
    }
}

enum PartitionParse {
    None,
    Valid(CookiePartitionKey),
    Invalid,
}

fn partition_from(value: Option<&Value>) -> PartitionParse {
    let Some(v) = value else {
        return PartitionParse::None;
    };
    match v {
        Value::Null => PartitionParse::None,
        Value::String(s) if s.is_empty() => PartitionParse::None,
        Value::String(s) => PartitionParse::Valid(CookiePartitionKey {
            top_level_site: s.clone(),
            has_cross_site_ancestor: true,
        }),
        Value::Object(obj) => {
            let Some(Value::String(top)) = obj.get("topLevelSite") else {
                return PartitionParse::Invalid;
            };
            let has_cross = obj
                .get("hasCrossSiteAncestor")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            PartitionParse::Valid(CookiePartitionKey {
                top_level_site: top.clone(),
                has_cross_site_ancestor: has_cross,
            })
        }
        _ => PartitionParse::Invalid,
    }
}

fn normalize_domain(domain: &str) -> String {
    domain.trim().to_ascii_lowercase()
}

#[derive(Clone, Copy)]
enum JsonCookieKind {
    EditThisCookie,
    Cdp,
}

enum ParsedEntry {
    Draft { position: usize, cookie: BrowserCookie },
    Reject { position: usize, reason: CookieRejectReason },
}

fn from_json_item(item: &Value, kind: JsonCookieKind, position: usize) -> ParsedEntry {
    let Some(obj) = item.as_object() else {
        return ParsedEntry::Reject {
            position,
            reason: CookieRejectReason::InvalidFormat,
        };
    };
    let Some(name) = value_to_text(obj.get("name")) else {
        return ParsedEntry::Reject {
            position,
            reason: CookieRejectReason::InvalidFormat,
        };
    };
    let value = value_to_text(obj.get("value")).unwrap_or_default();
    let raw_domain = obj
        .get("domain")
        .and_then(|v| v.as_str())
        .map(normalize_domain)
        .unwrap_or_default();
    if raw_domain.is_empty() {
        return ParsedEntry::Reject {
            position,
            reason: CookieRejectReason::InvalidFormat,
        };
    }

    let mut domain = raw_domain;
    let session_flag = obj.get("session").and_then(|v| v.as_bool()) == Some(true);
    let expires = match kind {
        JsonCookieKind::EditThisCookie => {
            if obj.get("hostOnly").and_then(|v| v.as_bool()) == Some(true) {
                domain = domain.trim_start_matches('.').to_string();
            } else if obj.get("hostOnly").and_then(|v| v.as_bool()) == Some(false)
                && !domain.starts_with('.')
            {
                domain = format!(".{domain}");
            }
            if session_flag {
                None
            } else {
                expires_from(obj.get("expirationDate"))
            }
        }
        JsonCookieKind::Cdp => {
            if session_flag {
                None
            } else {
                expires_from(obj.get("expires"))
            }
        }
    };

    let partition_key = match partition_from(obj.get("partitionKey")) {
        PartitionParse::None => None,
        PartitionParse::Valid(pk) => Some(pk),
        PartitionParse::Invalid => {
            return ParsedEntry::Reject {
                position,
                reason: CookieRejectReason::InvalidPartition,
            }
        }
    };

    let path = obj
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("/")
        .to_string();

    ParsedEntry::Draft {
        position,
        cookie: BrowserCookie {
            name,
            value,
            domain,
            path,
            expires,
            http_only: obj.get("httpOnly").and_then(|v| v.as_bool()) == Some(true),
            secure: obj.get("secure").and_then(|v| v.as_bool()) == Some(true),
            same_site: same_site_from(obj.get("sameSite")),
            partition_key,
        },
    }
}

fn from_netscape(source: &str) -> Vec<ParsedEntry> {
    let mut parsed = Vec::new();
    for (idx, raw) in source.lines().enumerate() {
        let position = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut http_only = false;
        let line = if let Some(rest) = raw.strip_prefix("#HttpOnly_") {
            http_only = true;
            rest
        } else if raw.trim_start().starts_with('#') {
            continue;
        } else {
            raw
        };

        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 7 {
            parsed.push(ParsedEntry::Reject {
                position,
                reason: CookieRejectReason::InvalidFormat,
            });
            continue;
        }
        let raw_domain = fields[0];
        let subdomains = fields[1];
        let path = fields[2];
        let secure = fields[3];
        let expiry = fields[4];
        let name = fields[5];
        let value = fields[6..].join("\t");

        let mut domain = normalize_domain(raw_domain);
        if subdomains.trim().eq_ignore_ascii_case("TRUE") {
            if !domain.starts_with('.') {
                domain = format!(".{domain}");
            }
        } else {
            domain = domain.trim_start_matches('.').to_string();
        }

        let exp_num = expiry
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n > 0.0);

        parsed.push(ParsedEntry::Draft {
            position,
            cookie: BrowserCookie {
                name: name.to_string(),
                value,
                domain,
                path: if path.is_empty() {
                    "/".to_string()
                } else {
                    path.to_string()
                },
                expires: exp_num,
                http_only,
                secure: secure.trim().eq_ignore_ascii_case("TRUE"),
                same_site: None,
                partition_key: None,
            },
        });
    }
    parsed
}

fn valid_top_level_site(site: &str) -> bool {
    let lower = site.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("https://") {
        r
    } else if let Some(r) = lower.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    !rest.is_empty() && !rest.chars().any(|c| c == '/' || c.is_whitespace())
}

pub fn validate_cookie(cookie: &BrowserCookie) -> Option<CookieRejectReason> {
    if has_control(&cookie.name)
        || cookie.name.contains(';')
        || cookie.name.contains('=')
        || (cookie.name.is_empty() && cookie.value.is_empty())
    {
        return Some(CookieRejectReason::InvalidName);
    }
    if has_control(&cookie.value) || cookie.value.contains(';') {
        return Some(CookieRejectReason::InvalidValue);
    }
    if cookie.name.len() + cookie.value.len() > LIMITS.cookie_max_bytes {
        return Some(CookieRejectReason::TooLarge);
    }
    let host = cookie.domain.strip_prefix('.').unwrap_or(&cookie.domain);
    if !valid_host(host) || (cookie.domain.starts_with('.') && is_ip(host)) {
        return Some(CookieRejectReason::InvalidDomain);
    }
    if !cookie.path.starts_with('/')
        || has_control(&cookie.path)
        || cookie.path.contains(';')
        || cookie.path.len() > LIMITS.cookie_path_max
    {
        return Some(CookieRejectReason::InvalidPath);
    }
    let lower = cookie.name.to_ascii_lowercase();
    if lower.starts_with("__secure-") && !cookie.secure {
        return Some(CookieRejectReason::SecurePrefix);
    }
    if lower.starts_with("__host-")
        && (!cookie.secure || cookie.domain.starts_with('.') || cookie.path != "/")
    {
        return Some(CookieRejectReason::HostPrefix);
    }
    if cookie.same_site == Some(CookieSameSite::None) && !cookie.secure {
        return Some(CookieRejectReason::SameSiteNoneInsecure);
    }
    if let Some(ref pk) = cookie.partition_key {
        if !valid_top_level_site(&pk.top_level_site) {
            return Some(CookieRejectReason::InvalidPartition);
        }
        if !cookie.secure {
            return Some(CookieRejectReason::PartitionedInsecure);
        }
    }
    None
}

pub fn is_expired(cookie: &BrowserCookie, now_ms: i64) -> bool {
    cookie
        .expires
        .map(|exp| exp * 1000.0 <= now_ms as f64)
        .unwrap_or(false)
}

pub fn parse_cookies(source: &str, now_ms: i64) -> CookieParseOutcome {
    if source.len() > LIMITS.cookies_import_max_bytes {
        return CookieParseOutcome::Err {
            ok: false,
            error: CookieParseError::TooLarge,
        };
    }
    let trimmed = source.trim_start_matches('\u{FEFF}').trim();
    if trimmed.is_empty() {
        return CookieParseOutcome::Err {
            ok: false,
            error: CookieParseError::Empty,
        };
    }

    let (format, parsed) = if trimmed.starts_with('[') || trimmed.starts_with('{') {
        let Ok(data) = serde_json::from_str::<Value>(trimmed) else {
            return CookieParseOutcome::Err {
                ok: false,
                error: CookieParseError::InvalidJson,
            };
        };
        if let Some(arr) = data.as_array() {
            let is_edit_this = arr.iter().any(|item| {
                item.as_object()
                    .map(|o| {
                        o.contains_key("expirationDate")
                            || o.contains_key("hostOnly")
                            || o.contains_key("storeId")
                    })
                    .unwrap_or(false)
            });
            let (fmt, kind) = if is_edit_this {
                (
                    CookieSourceFormat::EditThisCookie,
                    JsonCookieKind::EditThisCookie,
                )
            } else {
                (CookieSourceFormat::Cdp, JsonCookieKind::Cdp)
            };
            let list = arr
                .iter()
                .enumerate()
                .map(|(i, item)| from_json_item(item, kind, i + 1))
                .collect();
            (fmt, list)
        } else if let Some(obj) = data.as_object() {
            if let Some(arr) = obj.get("cookies").and_then(|v| v.as_array()) {
                let fmt = if obj.contains_key("origins") {
                    CookieSourceFormat::Playwright
                } else {
                    CookieSourceFormat::Cdp
                };
                let list = arr
                    .iter()
                    .enumerate()
                    .map(|(i, item)| from_json_item(item, JsonCookieKind::Cdp, i + 1))
                    .collect();
                (fmt, list)
            } else {
                return CookieParseOutcome::Err {
                    ok: false,
                    error: CookieParseError::UnknownFormat,
                };
            }
        } else {
            return CookieParseOutcome::Err {
                ok: false,
                error: CookieParseError::UnknownFormat,
            };
        }
    } else {
        let list = from_netscape(trimmed);
        if !list.iter().any(|e| matches!(e, ParsedEntry::Draft { .. })) {
            return CookieParseOutcome::Err {
                ok: false,
                error: CookieParseError::UnknownFormat,
            };
        }
        (CookieSourceFormat::Netscape, list)
    };

    if parsed.len() > LIMITS.cookies_import_max {
        return CookieParseOutcome::Err {
            ok: false,
            error: CookieParseError::TooMany,
        };
    }

    let mut rejected = Vec::new();
    let mut order: Vec<String> = Vec::new();
    let mut valid_map: HashMap<String, BrowserCookie> = HashMap::new();
    let mut expired = 0usize;
    let mut duplicates = 0usize;

    for entry in parsed {
        match entry {
            ParsedEntry::Reject { position, reason } => {
                rejected.push(CookieRejection {
                    position,
                    reason,
                    name: None,
                    domain: None,
                });
            }
            ParsedEntry::Draft { position, cookie } => {
                if let Some(reason) = validate_cookie(&cookie) {
                    rejected.push(CookieRejection {
                        position,
                        reason,
                        name: Some(cookie.name),
                        domain: Some(cookie.domain),
                    });
                    continue;
                }
                if is_expired(&cookie, now_ms) {
                    expired += 1;
                    continue;
                }
                let key = cookie_key(&cookie);
                if valid_map.contains_key(&key) {
                    duplicates += 1;
                } else {
                    order.push(key.clone());
                }
                valid_map.insert(key, cookie);
            }
        }
    }

    let cookies = order
        .into_iter()
        .filter_map(|k| valid_map.remove(&k))
        .collect();

    CookieParseOutcome::Ok {
        ok: true,
        format,
        cookies,
        rejected,
        expired,
        duplicates,
    }
}

pub fn serialize_cookies(cookies: &[BrowserCookie], format: CookieFormat) -> String {
    let mut list = cookies.to_vec();
    list.sort_by(|a, b| {
        let ha = a.domain.trim_start_matches('.');
        let hb = b.domain.trim_start_matches('.');
        ha.cmp(hb)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.path.cmp(&b.path))
    });

    match format {
        CookieFormat::Json => {
            let items: Vec<Value> = list
                .iter()
                .enumerate()
                .map(|(idx, cookie)| {
                    let same_site = match cookie.same_site {
                        Some(CookieSameSite::None) => "no_restriction",
                        Some(CookieSameSite::Lax) => "lax",
                        Some(CookieSameSite::Strict) => "strict",
                        None => "unspecified",
                    };
                    let mut obj = serde_json::Map::new();
                    obj.insert("domain".to_string(), json!(cookie.domain));
                    if let Some(exp) = cookie.expires {
                        obj.insert("expirationDate".to_string(), json!(exp));
                    }
                    obj.insert(
                        "hostOnly".to_string(),
                        json!(!cookie.domain.starts_with('.')),
                    );
                    obj.insert("httpOnly".to_string(), json!(cookie.http_only));
                    obj.insert("name".to_string(), json!(cookie.name));
                    obj.insert("path".to_string(), json!(cookie.path));
                    obj.insert("sameSite".to_string(), json!(same_site));
                    obj.insert("secure".to_string(), json!(cookie.secure));
                    obj.insert("session".to_string(), json!(cookie.expires.is_none()));
                    obj.insert("storeId".to_string(), json!("0"));
                    obj.insert("value".to_string(), json!(cookie.value));
                    obj.insert("id".to_string(), json!(idx + 1));
                    if let Some(ref pk) = cookie.partition_key {
                        obj.insert("partitionKey".to_string(), json!(pk));
                    }
                    Value::Object(obj)
                })
                .collect();
            serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".to_string())
        }
        CookieFormat::Netscape => {
            let mut lines = vec![
                "# Netscape HTTP Cookie File".to_string(),
                "# Exportado pelo Facet (sem SameSite e sem partição CHIPS).".to_string(),
                String::new(),
            ];
            for cookie in &list {
                let prefix = if cookie.http_only { "#HttpOnly_" } else { "" };
                let sub = if cookie.domain.starts_with('.') {
                    "TRUE"
                } else {
                    "FALSE"
                };
                let sec = if cookie.secure { "TRUE" } else { "FALSE" };
                let exp = cookie
                    .expires
                    .map(|e| (e.floor() as i64).to_string())
                    .unwrap_or_else(|| "0".to_string());
                lines.push(format!(
                    "{prefix}{}\t{sub}\t{}\t{sec}\t{exp}\t{}\t{}",
                    cookie.domain, cookie.path, cookie.name, cookie.value
                ));
            }
            lines.push(String::new());
            lines.join("\n")
        }
    }
}

pub fn from_cdp_cookie(value: &Value) -> Option<BrowserCookie> {
    let obj = value.as_object()?;
    let name = obj.get("name")?.as_str()?.to_string();
    let val = obj.get("value")?.as_str()?.to_string();
    let domain = obj.get("domain")?.as_str()?.to_string();
    let path = obj.get("path")?.as_str()?.to_string();
    let session = obj.get("session").and_then(|v| v.as_bool()).unwrap_or(false);
    let raw_exp = obj.get("expires").and_then(|v| v.as_f64()).unwrap_or(-1.0);
    let expires = if session || raw_exp <= 0.0 {
        None
    } else {
        Some(raw_exp)
    };
    let partition_key = obj.get("partitionKey").and_then(|v| {
        let pk_obj = v.as_object()?;
        Some(CookiePartitionKey {
            top_level_site: pk_obj.get("topLevelSite")?.as_str()?.to_string(),
            has_cross_site_ancestor: pk_obj
                .get("hasCrossSiteAncestor")
                .and_then(|b| b.as_bool())
                .unwrap_or(true),
        })
    });

    Some(BrowserCookie {
        name,
        value: val,
        domain,
        path,
        expires,
        http_only: obj.get("httpOnly").and_then(|v| v.as_bool()).unwrap_or(false),
        secure: obj.get("secure").and_then(|v| v.as_bool()).unwrap_or(false),
        same_site: same_site_from(obj.get("sameSite")),
        partition_key,
    })
}

pub fn to_cdp_cookie(cookie: &BrowserCookie) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("name".to_string(), json!(cookie.name));
    obj.insert("value".to_string(), json!(cookie.value));
    obj.insert("domain".to_string(), json!(cookie.domain));
    obj.insert("path".to_string(), json!(cookie.path));
    obj.insert("secure".to_string(), json!(cookie.secure));
    obj.insert("httpOnly".to_string(), json!(cookie.http_only));
    if let Some(ss) = cookie.same_site {
        obj.insert("sameSite".to_string(), json!(ss));
    }
    if let Some(exp) = cookie.expires {
        obj.insert("expires".to_string(), json!(exp));
    }
    if let Some(ref pk) = cookie.partition_key {
        obj.insert("partitionKey".to_string(), json!(pk));
    }
    Value::Object(obj)
}

pub async fn read_cookies_cdp(client: &CdpClient) -> AppResult<Vec<BrowserCookie>> {
    let res = client
        .send("Storage.getCookies", Some(json!({})), None, CDP_TIMEOUT_MS)
        .await?;
    let cookies = res
        .get("cookies")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(from_cdp_cookie).collect())
        .unwrap_or_default();
    Ok(cookies)
}

pub async fn write_cookies_cdp(
    client: &CdpClient,
    cookies: &[BrowserCookie],
) -> AppResult<(usize, Vec<CookieFailure>)> {
    let mut imported = 0usize;
    let mut failed = Vec::new();
    for chunk in cookies.chunks(BATCH_SIZE) {
        let params: Vec<Value> = chunk.iter().map(to_cdp_cookie).collect();
        match client
            .send(
                "Storage.setCookies",
                Some(json!({ "cookies": params })),
                None,
                CDP_TIMEOUT_MS,
            )
            .await
        {
            Ok(_) => {
                imported += chunk.len();
                continue;
            }
            Err(err) if err.code == ErrorCode::BrowserDisconnected => return Err(err),
            Err(_) => {}
        }

        for cookie in chunk {
            match client
                .send(
                    "Storage.setCookies",
                    Some(json!({ "cookies": [to_cdp_cookie(cookie)] })),
                    None,
                    CDP_TIMEOUT_MS,
                )
                .await
            {
                Ok(_) => imported += 1,
                Err(err) if err.code == ErrorCode::BrowserDisconnected => return Err(err),
                Err(err) => failed.push(CookieFailure {
                    name: cookie.name.clone(),
                    domain: cookie.domain.clone(),
                    reason: err.message,
                }),
            }
        }
    }
    Ok((imported, failed))
}

pub struct PendingCookieApplier {
    repo: Arc<PendingCookieRepository>,
    logger: Logger,
    on_applied: Arc<dyn Fn(CookiesAppliedEvent) + Send + Sync>,
}

impl PendingCookieApplier {
    pub fn new(
        repo: Arc<PendingCookieRepository>,
        logger: Logger,
        on_applied: impl Fn(CookiesAppliedEvent) + Send + Sync + 'static,
    ) -> Self {
        Self {
            repo,
            logger,
            on_applied: Arc::new(on_applied),
        }
    }

    /// Applies pending cookies to an active CDP session before first navigation.
    /// Never fails profile launch; errors are logged and emitted via `CookiesAppliedEvent`.
    pub async fn apply_pending(&self, profile_id: &str, client: &CdpClient, now_ms: i64) {
        let Ok(Some(_)) = self.repo.status(profile_id) else {
            return;
        };
        let cookies = match self.repo.get(profile_id) {
            Ok(Some(list)) => list,
            Ok(None) => return,
            Err(err) => {
                self.logger.warn(format!(
                    "Cookies pendentes ilegíveis para {profile_id}; mantidos para próxima abertura: {}",
                    err.message
                ));
                (self.on_applied)(CookiesAppliedEvent {
                    profile_id: profile_id.to_string(),
                    imported: 0,
                    failed: 0,
                    error: Some(err.message),
                });
                return;
            }
        };

        let active: Vec<BrowserCookie> = cookies
            .into_iter()
            .filter(|c| !is_expired(c, now_ms))
            .collect();

        match write_cookies_cdp(client, &active).await {
            Ok((imported, failed)) => {
                let _ = self.repo.clear(profile_id);
                if !failed.is_empty() {
                    self.logger.warn(format!(
                        "Ungoogled Chromium recusou {} cookies pendentes para {profile_id}",
                        failed.len()
                    ));
                }
                (self.on_applied)(CookiesAppliedEvent {
                    profile_id: profile_id.to_string(),
                    imported,
                    failed: failed.len(),
                    error: None,
                });
            }
            Err(err) => {
                self.logger.warn(format!(
                    "Falha ao aplicar cookies pendentes para {profile_id}: {}",
                    err.message
                ));
                (self.on_applied)(CookiesAppliedEvent {
                    profile_id: profile_id.to_string(),
                    imported: 0,
                    failed: 0,
                    error: Some(err.message),
                });
            }
        }
    }
}

pub fn merge_cookie_lists(base: &[BrowserCookie], extra: &[BrowserCookie]) -> Vec<BrowserCookie> {
    merge_cookies(base, extra)
}

pub fn reject_reason_message(reason: CookieRejectReason) -> &'static str {
    match reason {
        CookieRejectReason::InvalidFormat => "invalidFormat",
        CookieRejectReason::InvalidName => "invalidName",
        CookieRejectReason::InvalidValue => "invalidValue",
        CookieRejectReason::InvalidDomain => "invalidDomain",
        CookieRejectReason::InvalidPath => "invalidPath",
        CookieRejectReason::TooLarge => "tooLarge",
        CookieRejectReason::HostPrefix => "hostPrefix",
        CookieRejectReason::SecurePrefix => "securePrefix",
        CookieRejectReason::SameSiteNoneInsecure => "sameSiteNoneInsecure",
        CookieRejectReason::PartitionedInsecure => "partitionedInsecure",
        CookieRejectReason::InvalidPartition => "invalidPartition",
    }
}

pub fn filter_valid_cookies(
    cookies: &[BrowserCookie],
    now_ms: i64,
) -> (Vec<BrowserCookie>, Vec<CookieFailure>) {
    let mut valid = Vec::new();
    let mut failed = Vec::new();
    for cookie in cookies {
        if let Some(reason) = validate_cookie(cookie) {
            failed.push(CookieFailure {
                name: cookie.name.clone(),
                domain: cookie.domain.clone(),
                reason: reject_reason_message(reason).to_string(),
            });
        } else if !is_expired(cookie, now_ms) {
            valid.push(cookie.clone());
        }
    }
    (valid, failed)
}
