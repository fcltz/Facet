use std::collections::HashSet;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::OnceLock;

use regex::Regex;
use url::Url;

use crate::constants::LIMITS;
use crate::db::proxies::ProxyEndpoint;
use crate::models::proxy::{
    ProxyImportLine, ProxyImportLineStatus, ProxyImportPreview, ProxyLineError, ProxyType,
};

use super::forwarder::UpstreamProxy;

const MASK: &str = "\u{2022}\u{2022}\u{2022}\u{2022}";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedProxy {
    pub proxy_type: ProxyType,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedProxyImport {
    pub lines: Vec<ProxyImportLine>,
    pub entries: Vec<Option<ParsedProxy>>,
    pub valid: usize,
    pub invalid: usize,
    pub duplicates: usize,
    pub truncated: bool,
}

impl ParsedProxyImport {
    pub fn into_preview(self) -> ProxyImportPreview {
        ProxyImportPreview {
            lines: self.lines,
            valid: self.valid,
            invalid: self.invalid,
            duplicates: self.duplicates,
            truncated: self.truncated,
        }
    }

    pub fn to_preview(&self) -> ProxyImportPreview {
        ProxyImportPreview {
            lines: self.lines.clone(),
            valid: self.valid,
            invalid: self.invalid,
            duplicates: self.duplicates,
            truncated: self.truncated,
        }
    }

    pub fn valid_proxies(&self) -> Vec<&ParsedProxy> {
        self.lines
            .iter()
            .zip(self.entries.iter())
            .filter_map(|(line, entry)| {
                if line.status == ProxyImportLineStatus::Ok {
                    entry.as_ref()
                } else {
                    None
                }
            })
            .collect()
    }
}

impl From<ParsedProxyImport> for ProxyImportPreview {
    fn from(value: ParsedProxyImport) -> Self {
        value.into_preview()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PastedProxyField {
    Address,
    Credential,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastedProxy {
    pub proxy: ParsedProxy,
    pub typed: bool,
}

pub fn is_ipv4(value: &str) -> bool {
    value.parse::<Ipv4Addr>().is_ok()
}

/// Validates an IPv6 address without surrounding brackets.
pub fn is_ipv6(value: &str) -> bool {
    if !value.contains(':')
        || value
            .chars()
            .any(|c| matches!(c, '[' | ']' | '/' | '@') || c.is_whitespace())
    {
        return false;
    }
    value.parse::<Ipv6Addr>().is_ok()
}

pub fn is_valid_proxy_host(value: &str) -> bool {
    if is_ipv4(value) || is_ipv6(value) {
        return true;
    }
    if value.is_empty() || value.len() > 253 {
        return false;
    }
    if value.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return false;
    }
    for label in value.split('.') {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        let bytes = label.as_bytes();
        let is_edge = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let is_mid = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
        if !is_edge(bytes[0]) || !is_edge(bytes[bytes.len() - 1]) {
            return false;
        }
        if !bytes.iter().all(|&b| is_mid(b)) {
            return false;
        }
    }
    true
}

pub fn format_host(host: &str) -> String {
    if is_ipv6(host) {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

pub fn proxy_endpoint(host: &str, port: u16) -> String {
    format!("{}:{port}", format_host(host))
}

pub fn is_http_url(value: &str) -> bool {
    match Url::parse(value) {
        Ok(url) => matches!(url.scheme(), "http" | "https"),
        Err(_) => false,
    }
}

pub fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        let is_unreserved = byte.is_ascii_alphanumeric()
            || matches!(
                *byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if is_unreserved {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

pub fn decode_uri_component(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            let val = u8::from_str_radix(hex, 16).ok()?;
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub fn upstream_url(proxy: &UpstreamProxy) -> String {
    let scheme = match proxy.proxy_type {
        ProxyType::Http => "http",
        ProxyType::Https => "https",
        ProxyType::Socks5 => "socks5h",
    };
    let auth = if proxy.username.is_empty() {
        String::new()
    } else {
        format!(
            "{}:{}@",
            encode_uri_component(&proxy.username),
            encode_uri_component(proxy.password.as_deref().unwrap_or(""))
        )
    };
    format!("{scheme}://{auth}{}:{}", format_host(&proxy.host), proxy.port)
}

pub fn describe_upstream(proxy_type: ProxyType, host: &str, port: u16) -> String {
    format!("{}://{}:{port}", proxy_type.as_str(), format_host(host))
}

pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    static URL_CREDS_RE: OnceLock<Regex> = OnceLock::new();
    let re = URL_CREDS_RE
        .get_or_init(|| Regex::new(r"(?i)([a-z][a-z0-9+.-]*://)[^\s/@]+@").expect("valid regex"));
    let mut result = re.replace_all(text, "${1}***@").into_owned();
    for &secret in secrets {
        if secret.chars().count() < 3 {
            continue;
        }
        let encoded = encode_uri_component(secret);
        result = result.replace(secret, "***");
        if encoded != secret {
            result = result.replace(&encoded, "***");
        }
    }
    result
}

pub fn proxy_key(proxy_type: ProxyType, host: &str, port: u16, username: &str) -> String {
    format!(
        "{}|{}|{port}|{username}",
        proxy_type.as_str(),
        host.to_lowercase()
    )
}

pub fn display_proxy(proxy: &ParsedProxy) -> String {
    let auth = if proxy.username.is_empty() {
        String::new()
    } else if proxy.password.is_empty() {
        format!("{}@", proxy.username)
    } else {
        format!("{}:{MASK}@", proxy.username)
    };
    format!(
        "{}://{auth}{}",
        proxy.proxy_type.as_str(),
        proxy_endpoint(&proxy.host, proxy.port)
    )
}

fn strong_host(host: &str) -> bool {
    is_ipv4(host) || is_ipv6(host) || host.contains('.')
}

fn parse_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || raw.len() > 5 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u32 = raw.parse().ok()?;
    if (1..=65535).contains(&port) {
        Some(port as u16)
    } else {
        None
    }
}

fn parse_host_port(raw: &str) -> Result<(String, u16), ProxyLineError> {
    let (host_raw, port_raw) = if let Some(rest) = raw.strip_prefix('[') {
        let Some((inside, after)) = rest.split_once("]:") else {
            return Err(ProxyLineError::InvalidFormat);
        };
        if inside.is_empty() || inside.contains(']') || after.contains(':') {
            return Err(ProxyLineError::InvalidFormat);
        }
        (inside, after)
    } else {
        let Some(index) = raw.rfind(':') else {
            return Err(ProxyLineError::InvalidFormat);
        };
        if index == 0 {
            return Err(ProxyLineError::InvalidFormat);
        }
        let h = &raw[..index];
        let p = &raw[index + 1..];
        if h.contains(':') {
            return Err(ProxyLineError::InvalidFormat);
        }
        (h, p)
    };
    let host = host_raw.to_lowercase();
    if !is_valid_proxy_host(&host) {
        return Err(ProxyLineError::InvalidHost);
    }
    let port = parse_port(port_raw).ok_or(ProxyLineError::InvalidPort)?;
    Ok((host, port))
}

fn with_credentials(
    proxy_type: ProxyType,
    host_port: Result<(String, u16), ProxyLineError>,
    username: String,
    password: String,
) -> Result<ParsedProxy, ProxyLineError> {
    let (host, port) = host_port?;
    if username.chars().count() > LIMITS.proxy_credential_max
        || password.chars().count() > LIMITS.proxy_credential_max
    {
        return Err(ProxyLineError::CredentialTooLong);
    }
    if !password.is_empty() && username.is_empty() {
        return Err(ProxyLineError::PasswordWithoutUser);
    }
    Ok(ParsedProxy {
        proxy_type,
        host,
        port,
        username,
        password,
    })
}

fn split_user_info(user_info: &str) -> (&str, &str) {
    match user_info.find(':') {
        Some(idx) => (&user_info[..idx], &user_info[idx + 1..]),
        None => (user_info, ""),
    }
}

fn scheme_prefix(line: &str) -> Option<(&str, &str)> {
    static SCHEME_RE: OnceLock<Regex> = OnceLock::new();
    let re = SCHEME_RE
        .get_or_init(|| Regex::new(r"(?i)^([a-z][a-z0-9+.-]*)://(.*)$").expect("valid regex"));
    let caps = re.captures(line)?;
    let scheme = caps.get(1)?.as_str();
    let rest = caps.get(2)?.as_str();
    Some((scheme, rest))
}

fn parse_scheme(scheme: &str) -> Result<ProxyType, ProxyLineError> {
    match scheme.to_ascii_lowercase().as_str() {
        "http" => Ok(ProxyType::Http),
        "https" => Ok(ProxyType::Https),
        "socks" | "socks5" | "socks5h" => Ok(ProxyType::Socks5),
        _ => Err(ProxyLineError::UnsupportedType),
    }
}

fn parse_url_form(line: &str) -> Result<ParsedProxy, ProxyLineError> {
    let Some((scheme, raw_rest)) = scheme_prefix(line) else {
        return Err(ProxyLineError::InvalidFormat);
    };
    let proxy_type = parse_scheme(scheme)?;
    let rest = raw_rest.trim_end_matches('/');
    if rest.contains('/') || rest.contains('?') || rest.contains('#') {
        return Err(ProxyLineError::InvalidFormat);
    }
    let Some(at) = rest.rfind('@') else {
        return with_credentials(
            proxy_type,
            parse_host_port(rest),
            String::new(),
            String::new(),
        );
    };
    let host_port = parse_host_port(&rest[at + 1..]);
    let (user_raw, pass_raw) = split_user_info(&rest[..at]);
    let user = decode_uri_component(user_raw).ok_or(ProxyLineError::InvalidFormat)?;
    let pass = decode_uri_component(pass_raw).ok_or(ProxyLineError::InvalidFormat)?;
    with_credentials(proxy_type, host_port, user, pass)
}

fn parse_at_form(line: &str, proxy_type: ProxyType) -> Result<ParsedProxy, ProxyLineError> {
    let Some(at) = line.rfind('@') else {
        return Err(ProxyLineError::InvalidFormat);
    };
    let left = &line[..at];
    let right = &line[at + 1..];
    let right_host = parse_host_port(right);
    if right_host.is_ok() {
        let (user, pass) = split_user_info(left);
        return with_credentials(proxy_type, right_host, user.to_string(), pass.to_string());
    }
    let left_host = parse_host_port(left);
    if left_host.is_ok() {
        let (user, pass) = split_user_info(right);
        return with_credentials(proxy_type, left_host, user.to_string(), pass.to_string());
    }
    Err(right_host.unwrap_err())
}

fn parse_colon_form(line: &str, proxy_type: ProxyType) -> Result<ParsedProxy, ProxyLineError> {
    if line.starts_with('[') {
        static V6_COLON_RE: OnceLock<Regex> = OnceLock::new();
        let re = V6_COLON_RE.get_or_init(|| {
            Regex::new(r"^(\[[^\]]+\]:[^:]*)(?::([^:]*):(.*))?$").expect("valid regex")
        });
        let Some(caps) = re.captures(line) else {
            return Err(ProxyLineError::InvalidFormat);
        };
        let hp = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let user = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        let pass = caps.get(3).map(|m| m.as_str()).unwrap_or("");
        return with_credentials(
            proxy_type,
            parse_host_port(hp),
            user.to_string(),
            pass.to_string(),
        );
    }

    let parts: Vec<&str> = line.split(':').collect();
    if parts.len() == 2 {
        return with_credentials(
            proxy_type,
            parse_host_port(line),
            String::new(),
            String::new(),
        );
    }
    if parts.len() < 4 {
        return Err(ProxyLineError::InvalidFormat);
    }

    let host_first_hp = parse_host_port(&format!("{}:{}", parts[0], parts[1]));
    let as_host_first = if host_first_hp.is_ok() {
        Some(with_credentials(
            proxy_type,
            host_first_hp.clone(),
            parts[2].to_string(),
            parts[3..].join(":"),
        ))
    } else {
        None
    };

    let as_user_first = if parts.len() == 4 {
        let user_first_hp = parse_host_port(&format!("{}:{}", parts[2], parts[3]));
        if user_first_hp.is_ok() {
            Some(with_credentials(
                proxy_type,
                user_first_hp,
                parts[0].to_string(),
                parts[1].to_string(),
            ))
        } else {
            None
        }
    } else {
        None
    };

    match (as_host_first, as_user_first) {
        (Some(Ok(hf)), Some(Ok(uf))) => {
            let hf_strong = strong_host(&hf.host);
            let uf_strong = strong_host(&uf.host);
            if hf_strong && !uf_strong {
                Ok(hf)
            } else if uf_strong && !hf_strong {
                Ok(uf)
            } else {
                Err(ProxyLineError::Ambiguous)
            }
        }
        (Some(res), _) => res,
        (None, Some(res)) => res,
        (None, None) => match host_first_hp {
            Ok(_) => Err(ProxyLineError::InvalidFormat),
            Err(err) => Err(err),
        },
    }
}

pub fn parse_proxy_line(raw: &str, default_type: ProxyType) -> Result<ParsedProxy, ProxyLineError> {
    let line = raw.trim();
    if line.is_empty() {
        return Err(ProxyLineError::InvalidFormat);
    }
    if scheme_prefix(line).is_some() {
        return parse_url_form(line);
    }
    if line.contains('@') {
        let at_form = parse_at_form(line, default_type);
        if at_form.is_ok() {
            return at_form;
        }
        let colon_form = parse_colon_form(line, default_type);
        return if colon_form.is_ok() {
            colon_form
        } else {
            at_form
        };
    }
    parse_colon_form(line, default_type)
}

fn mask_invalid(line: &str) -> String {
    if let Some(at) = line.rfind('@') {
        if at > 0 {
            let scheme_len = if let Some((scheme, _)) = scheme_prefix(line) {
                scheme.len() + 3
            } else {
                0
            };
            if at >= scheme_len {
                let user_info = &line[scheme_len..at];
                if let Some(colon) = user_info.find(':') {
                    return format!(
                        "{}{}:{MASK}{}",
                        &line[..scheme_len],
                        &user_info[..colon],
                        &line[at..]
                    );
                }
            }
        }
    }
    let parts: Vec<&str> = line.split(':').collect();
    if parts.len() >= 4 {
        return format!("{}:{MASK}:{}:{MASK}", parts[0], parts[2]);
    }
    line.to_string()
}

pub fn parse_proxy_import(
    text: &str,
    default_type: ProxyType,
    existing: &[ProxyEndpoint],
) -> ParsedProxyImport {
    parse_proxy_import_with_limit(text, default_type, existing, LIMITS.proxy_import_max_lines)
}

pub fn parse_proxy_import_with_limit(
    text: &str,
    default_type: ProxyType,
    existing: &[ProxyEndpoint],
    max_lines: usize,
) -> ParsedProxyImport {
    let existing_keys: HashSet<String> = existing
        .iter()
        .map(|ep| proxy_key(ep.proxy_type, &ep.host, ep.port, &ep.username))
        .collect();
    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    let mut entries = Vec::new();
    let mut valid = 0usize;
    let mut invalid = 0usize;
    let mut duplicates = 0usize;
    let mut truncated = false;

    for (idx, raw_line) in text.split('\n').enumerate() {
        let raw = raw_line.trim_end_matches('\r').trim();
        if raw.is_empty() || raw.starts_with('#') {
            continue;
        }
        if lines.len() >= max_lines {
            truncated = true;
            break;
        }
        let line_num = idx + 1;
        match parse_proxy_line(raw, default_type) {
            Err(err) => {
                invalid += 1;
                lines.push(ProxyImportLine {
                    line: line_num,
                    display: mask_invalid(raw),
                    status: ProxyImportLineStatus::Invalid,
                    error: Some(err),
                    proxy_type: None,
                    endpoint: None,
                    username: String::new(),
                });
                entries.push(None);
            }
            Ok(proxy) => {
                let key = proxy_key(proxy.proxy_type, &proxy.host, proxy.port, &proxy.username);
                let dup_in_list = !seen.insert(key.clone());
                let exists = existing_keys.contains(&key);
                let (status, error) = if dup_in_list {
                    duplicates += 1;
                    (
                        ProxyImportLineStatus::Duplicate,
                        Some(ProxyLineError::DuplicateInList),
                    )
                } else if exists {
                    duplicates += 1;
                    (
                        ProxyImportLineStatus::Duplicate,
                        Some(ProxyLineError::AlreadyExists),
                    )
                } else {
                    valid += 1;
                    (ProxyImportLineStatus::Ok, None)
                };
                lines.push(ProxyImportLine {
                    line: line_num,
                    display: display_proxy(&proxy),
                    status,
                    error,
                    proxy_type: Some(proxy.proxy_type),
                    endpoint: Some(proxy_endpoint(&proxy.host, proxy.port)),
                    username: proxy.username.clone(),
                });
                entries.push(Some(proxy));
            }
        }
    }

    ParsedProxyImport {
        lines,
        entries,
        valid,
        invalid,
        duplicates,
        truncated,
    }
}

pub fn parse_pasted_proxy(
    text: &str,
    default_type: ProxyType,
    field: PastedProxyField,
) -> Option<PastedProxy> {
    let line = text.trim();
    if line.is_empty() || line.contains('\r') || line.contains('\n') {
        return None;
    }
    let typed = scheme_prefix(line).is_some();
    if field == PastedProxyField::Credential
        && !typed
        && !line.contains('@')
        && line.split(':').count() < 4
    {
        return None;
    }
    parse_proxy_line(line, default_type)
        .ok()
        .map(|proxy| PastedProxy { proxy, typed })
}
