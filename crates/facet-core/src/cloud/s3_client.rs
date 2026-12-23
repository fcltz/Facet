use std::time::Duration;

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, HOST};
use reqwest::{Client, Method, StatusCode};
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::{AppError, AppResult, ErrorCode};

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone)]
pub struct S3Config {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutObjectOutput {
    pub etag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3ObjectMeta {
    pub size_bytes: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3ObjectSummary {
    pub key: String,
    pub size_bytes: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// Pure-Rust S3-compatible HTTP client using AWS Signature V4 (path-style URLs for
/// Cloudflare R2, MinIO, Backblaze B2, Supabase Storage, and AWS S3).
#[derive(Clone)]
pub struct S3Client {
    http: Client,
    base_url: Url,
    base_path: String,
    host_header: String,
    bucket: String,
    region: String,
    access_key_id: String,
    secret_access_key: String,
}

impl S3Client {
    pub fn new(config: S3Config) -> AppResult<Self> {
        let endpoint_raw = config.endpoint.trim();
        let bucket = config.bucket.trim().trim_matches('/').to_string();
        let access_key_id = config.access_key_id.trim().to_string();
        let secret_access_key = config.secret_access_key;
        if endpoint_raw.is_empty()
            || bucket.is_empty()
            || access_key_id.is_empty()
            || secret_access_key.is_empty()
        {
            return Err(AppError::new(
                ErrorCode::CloudNotConfigured,
                "Configuração S3 incompleta",
            ));
        }

        let base_url = Url::parse(endpoint_raw).map_err(|e| {
            AppError::new(
                ErrorCode::CloudNotConfigured,
                format!("Endpoint S3 inválido: {e}"),
            )
        })?;
        if base_url.scheme() != "http" && base_url.scheme() != "https" {
            return Err(AppError::new(
                ErrorCode::CloudNotConfigured,
                "Endpoint S3 deve usar http:// ou https://",
            ));
        }
        let host = base_url.host_str().ok_or_else(|| {
            AppError::new(ErrorCode::CloudNotConfigured, "Endpoint S3 sem host")
        })?;
        let host_header = match base_url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };
        let base_path = base_url.path().trim_end_matches('/').to_string();
        let region = if config.region.trim().is_empty() {
            "auto".to_string()
        } else {
            config.region.trim().to_string()
        };

        let http = Client::builder()
            .use_rustls_tls()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| {
                AppError::new(
                    ErrorCode::CloudSyncFailed,
                    format!("Falha ao iniciar cliente HTTP S3: {e}"),
                )
            })?;

        Ok(Self {
            http,
            base_url,
            base_path,
            host_header,
            bucket,
            region,
            access_key_id,
            secret_access_key,
        })
    }

    pub async fn head_bucket_or_list(&self) -> AppResult<()> {
        let resp = self.send_signed(Method::HEAD, None, &[], Vec::new(), None).await?;
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(AppError::new(
                ErrorCode::CloudAuthFailed,
                format!("Autenticação S3 recusada ({status})"),
            ));
        }
        if status == StatusCode::METHOD_NOT_ALLOWED {
            let _ = self.list_objects_v2_max("", 1).await?;
            return Ok(());
        }
        let body = resp.text().await.unwrap_or_default();
        Err(AppError::new(
            ErrorCode::CloudSyncFailed,
            format!("Falha ao acessar bucket S3 ({status}): {body}"),
        ))
    }

    pub async fn put_object(
        &self,
        key: &str,
        body: Vec<u8>,
        content_type: Option<&str>,
    ) -> AppResult<PutObjectOutput> {
        let resp = self
            .send_signed(Method::PUT, Some(key), &[], body, content_type)
            .await?;
        let status = resp.status();
        if status.is_success() {
            let etag = resp
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim_matches('"').to_string());
            return Ok(PutObjectOutput { etag });
        }
        Err(map_s3_error(status, resp.text().await.unwrap_or_default()))
    }

    pub async fn get_object(&self, key: &str) -> AppResult<Option<Vec<u8>>> {
        let resp = self
            .send_signed(Method::GET, Some(key), &[], Vec::new(), None)
            .await?;
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status.is_success() {
            let bytes = resp.bytes().await.map_err(|e| {
                AppError::new(
                    ErrorCode::CloudSyncFailed,
                    format!("Erro ao ler objeto S3: {e}"),
                )
            })?;
            return Ok(Some(bytes.to_vec()));
        }
        Err(map_s3_error(status, resp.text().await.unwrap_or_default()))
    }

    pub async fn head_object(&self, key: &str) -> AppResult<Option<S3ObjectMeta>> {
        let resp = self
            .send_signed(Method::HEAD, Some(key), &[], Vec::new(), None)
            .await?;
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status.is_success() {
            let size_bytes = resp
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let etag = resp
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim_matches('"').to_string());
            let last_modified = resp
                .headers()
                .get("last-modified")
                .and_then(|v| v.to_str().ok())
                .map(ToOwned::to_owned);
            return Ok(Some(S3ObjectMeta {
                size_bytes,
                etag,
                last_modified,
            }));
        }
        Err(map_s3_error(status, resp.text().await.unwrap_or_default()))
    }

    pub async fn delete_object(&self, key: &str) -> AppResult<()> {
        let resp = self
            .send_signed(Method::DELETE, Some(key), &[], Vec::new(), None)
            .await?;
        let status = resp.status();
        if status.is_success() || status == StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(map_s3_error(status, resp.text().await.unwrap_or_default()))
    }

    pub async fn list_objects_v2(&self, prefix: &str) -> AppResult<Vec<S3ObjectSummary>> {
        let mut all = Vec::new();
        let mut continuation: Option<String> = None;

        loop {
            let mut query: Vec<(&str, String)> = vec![("list-type", "2".to_string())];
            if !prefix.is_empty() {
                query.push(("prefix", prefix.to_string()));
            }
            if let Some(token) = &continuation {
                query.push(("continuation-token", token.clone()));
            }
            let query_refs: Vec<(&str, &str)> =
                query.iter().map(|(k, v)| (*k, v.as_str())).collect();

            let resp = self
                .send_signed(Method::GET, None, &query_refs, Vec::new(), None)
                .await?;
            let status = resp.status();
            let xml = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                return Err(map_s3_error(status, xml));
            }
            let page = parse_list_objects_v2_xml(&xml)?;
            all.extend(page.objects);
            if page.is_truncated {
                continuation = page.next_continuation_token;
                if continuation.is_none() {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(all)
    }

    async fn list_objects_v2_max(
        &self,
        prefix: &str,
        max_keys: usize,
    ) -> AppResult<Vec<S3ObjectSummary>> {
        let max_str = max_keys.to_string();
        let mut query = vec![("list-type", "2"), ("max-keys", max_str.as_str())];
        if !prefix.is_empty() {
            query.push(("prefix", prefix));
        }
        let resp = self
            .send_signed(Method::GET, None, &query, Vec::new(), None)
            .await?;
        let status = resp.status();
        let xml = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(map_s3_error(status, xml));
        }
        Ok(parse_list_objects_v2_xml(&xml)?.objects)
    }

    async fn send_signed(
        &self,
        method: Method,
        key: Option<&str>,
        query: &[(&str, &str)],
        body: Vec<u8>,
        content_type: Option<&str>,
    ) -> AppResult<reqwest::Response> {
        self.send_signed_at(method, key, query, body, content_type, Utc::now())
            .await
    }

    pub(crate) async fn send_signed_at(
        &self,
        method: Method,
        key: Option<&str>,
        query: &[(&str, &str)],
        body: Vec<u8>,
        content_type: Option<&str>,
        now: DateTime<Utc>,
    ) -> AppResult<reqwest::Response> {
        let signed = self.build_signed_request(&method, key, query, &body, content_type, now)?;
        let mut req = self.http.request(method, signed.url).headers(signed.headers);
        if !body.is_empty() {
            req = req.body(body);
        }
        req.send().await.map_err(|e| {
            AppError::new(
                ErrorCode::CloudSyncFailed,
                format!("Erro de rede S3: {e}"),
            )
        })
    }

    pub(crate) fn build_signed_request(
        &self,
        method: &Method,
        key: Option<&str>,
        query: &[(&str, &str)],
        body: &[u8],
        content_type: Option<&str>,
        now: DateTime<Utc>,
    ) -> AppResult<SignedRequest> {
        let canonical_uri = build_canonical_uri(&self.base_path, &self.bucket, key);
        let canonical_query = build_canonical_query(query);

        let origin = format!(
            "{}://{}",
            self.base_url.scheme(),
            self.host_header
        );
        let url_str = if canonical_query.is_empty() {
            format!("{origin}{canonical_uri}")
        } else {
            format!("{origin}{canonical_uri}?{canonical_query}")
        };
        let url = Url::parse(&url_str).map_err(|e| {
            AppError::new(ErrorCode::CloudSyncFailed, format!("URL S3 inválida: {e}"))
        })?;

        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();
        let payload_sha256 = sha256_hex(body);

        let canonical_headers = format!(
            "host:{}\nx-amz-content-sha256:{}\nx-amz-date:{}\n",
            self.host_header, payload_sha256, amz_date
        );
        let signed_headers = "host;x-amz-content-sha256;x-amz-date";

        let canonical_request = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            method.as_str(),
            canonical_uri,
            canonical_query,
            canonical_headers,
            signed_headers,
            payload_sha256
        );

        let scope = format!("{date_stamp}/{}/s3/aws4_request", self.region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            sha256_hex(canonical_request.as_bytes())
        );

        let signing_key = derive_sigv4_key(&self.secret_access_key, &date_stamp, &self.region);
        let signature = hex::encode(hmac_sha256(&signing_key, string_to_sign.as_bytes()));
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.access_key_id
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            HOST,
            HeaderValue::from_str(&self.host_header)
                .map_err(|_| AppError::new(ErrorCode::CloudNotConfigured, "Host inválido"))?,
        );
        headers.insert(
            "x-amz-date",
            HeaderValue::from_str(&amz_date).expect("valid amz_date"),
        );
        headers.insert(
            "x-amz-content-sha256",
            HeaderValue::from_str(&payload_sha256).expect("valid sha256 hex"),
        );
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&authorization).map_err(|_| {
                AppError::new(ErrorCode::CloudNotConfigured, "Access Key ID inválido")
            })?,
        );
        if let Some(ct) = content_type {
            if let Ok(hv) = HeaderValue::from_str(ct) {
                headers.insert(CONTENT_TYPE, hv);
            }
        }

        Ok(SignedRequest { url, headers })
    }
}

pub(crate) struct SignedRequest {
    pub url: Url,
    pub headers: HeaderMap,
}

fn map_s3_error(status: StatusCode, body: String) -> AppError {
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        AppError::new(
            ErrorCode::CloudAuthFailed,
            format!("Autenticação S3 recusada ({status}): {body}"),
        )
    } else {
        AppError::new(
            ErrorCode::CloudSyncFailed,
            format!("Erro S3 ({status}): {body}"),
        )
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn derive_sigv4_key(secret: &str, date_stamp: &str, region: &str) -> Vec<u8> {
    let k_secret = format!("AWS4{secret}");
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    hmac_sha256(&k_service, b"aws4_request")
}

/// Percent-encodes according to AWS SigV4 `UriEncode` (unreserved: `A-Z a-z 0-9 - _ . ~`).
fn aws_uri_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            b => {
                out.push('%');
                out.push(hex_upper((b >> 4) & 0xF));
                out.push(hex_upper(b & 0xF));
            }
        }
    }
    out
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

fn build_canonical_uri(base_path: &str, bucket: &str, key: Option<&str>) -> String {
    let mut segments: Vec<String> = Vec::new();
    for seg in base_path.split('/').filter(|s| !s.is_empty()) {
        segments.push(aws_uri_encode(seg));
    }
    segments.push(aws_uri_encode(bucket));
    if let Some(k) = key {
        let trimmed = k.trim_start_matches('/');
        for seg in trimmed.split('/') {
            if !seg.is_empty() {
                segments.push(aws_uri_encode(seg));
            }
        }
    }
    format!("/{}", segments.join("/"))
}

fn build_canonical_query(params: &[(&str, &str)]) -> String {
    if params.is_empty() {
        return String::new();
    }
    let mut encoded: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (aws_uri_encode(k), aws_uri_encode(v)))
        .collect();
    encoded.sort();
    encoded
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

struct ListObjectsPage {
    objects: Vec<S3ObjectSummary>,
    is_truncated: bool,
    next_continuation_token: Option<String>,
}

fn parse_list_objects_v2_xml(xml: &str) -> AppResult<ListObjectsPage> {
    let is_truncated = extract_tag(xml, "IsTruncated")
        .map(|s| s.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let next_continuation_token = extract_tag(xml, "NextContinuationToken").map(unescape_xml);

    let mut objects = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel_start) = xml[search_from..].find("<Contents>") {
        let start = search_from + rel_start + "<Contents>".len();
        let Some(rel_end) = xml[start..].find("</Contents>") else {
            break;
        };
        let block = &xml[start..start + rel_end];
        if let Some(key) = extract_tag(block, "Key").map(unescape_xml) {
            let size_bytes = extract_tag(block, "Size")
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            let etag = extract_tag(block, "ETag")
                .map(unescape_xml)
                .map(|s| s.trim_matches('"').to_string());
            let last_modified = extract_tag(block, "LastModified").map(unescape_xml);
            objects.push(S3ObjectSummary {
                key,
                size_bytes,
                etag,
                last_modified,
            });
        }
        search_from = start + rel_end + "</Contents>".len();
    }

    Ok(ListObjectsPage {
        objects,
        is_truncated,
        next_continuation_token,
    })
}

fn extract_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(&xml[start..end])
}

fn unescape_xml(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn sigv4_signature_is_deterministic_and_well_formed() {
        let client = S3Client::new(S3Config {
            endpoint: "https://s3.us-east-1.amazonaws.com".to_string(),
            bucket: "my-bucket".to_string(),
            region: "us-east-1".to_string(),
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
        })
        .unwrap();

        let fixed_time = Utc.with_ymd_and_hms(2026, 12, 15, 12, 0, 0).unwrap();
        let req = client
            .build_signed_request(
                &Method::GET,
                Some("profiles/abc/manifest.json"),
                &[],
                b"",
                None,
                fixed_time,
            )
            .unwrap();

        assert_eq!(
            req.url.as_str(),
            "https://s3.us-east-1.amazonaws.com/my-bucket/profiles/abc/manifest.json"
        );
        assert_eq!(
            req.headers.get("x-amz-date").unwrap().to_str().unwrap(),
            "20261215T120000Z"
        );
        assert_eq!(
            req.headers
                .get("x-amz-content-sha256")
                .unwrap()
                .to_str()
                .unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let auth = req.headers.get(AUTHORIZATION).unwrap().to_str().unwrap();
        assert!(auth.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20261215/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
        ));
    }

    #[test]
    fn parses_list_objects_v2_xml_with_entities() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <ListBucketResult>
            <Name>facet</Name>
            <IsTruncated>true</IsTruncated>
            <NextContinuationToken>tok&amp;1</NextContinuationToken>
            <Contents>
                <Key>prefix/profiles/id1/manifest.json</Key>
                <LastModified>2026-12-15T10:00:00Z</LastModified>
                <ETag>&quot;abc123&quot;</ETag>
                <Size>512</Size>
            </Contents>
        </ListBucketResult>"#;

        let page = parse_list_objects_v2_xml(xml).unwrap();
        assert!(page.is_truncated);
        assert_eq!(page.next_continuation_token.as_deref(), Some("tok&1"));
        assert_eq!(page.objects.len(), 1);
        assert_eq!(page.objects[0].key, "prefix/profiles/id1/manifest.json");
        assert_eq!(page.objects[0].etag.as_deref(), Some("abc123"));
        assert_eq!(page.objects[0].size_bytes, 512);
    }
}
