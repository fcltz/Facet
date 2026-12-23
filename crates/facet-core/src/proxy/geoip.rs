use std::collections::HashMap;
use std::error::Error as StdError;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{AppError, AppResult, ErrorCode};
use crate::models::common::GeoIpProvider;
use crate::models::proxy::ProxyGeo;

use super::parser::redact_secrets;

pub const DEFAULT_TRACE_URL: &str = "https://1.1.1.1/cdn-cgi/trace";
const DEFAULT_GEO_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_GEO_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_GEO_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GeoProviderId {
    Ipwhois,
    Geojs,
    Ipinfo,
    Ipapi,
}

impl GeoProviderId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ipwhois => "ipwhois",
            Self::Geojs => "geojs",
            Self::Ipinfo => "ipinfo",
            Self::Ipapi => "ipapi",
        }
    }

    pub fn default_url(self, token: Option<&str>) -> String {
        match self {
            Self::Ipwhois => "https://ipwho.is/".to_string(),
            Self::Geojs => "https://get.geojs.io/v1/ip/geo.json".to_string(),
            Self::Ipinfo => match token.map(str::trim).filter(|t| !t.is_empty()) {
                Some(t) => format!(
                    "https://ipinfo.io/json?token={}",
                    super::parser::encode_uri_component(t)
                ),
                None => "https://ipinfo.io/json".to_string(),
            },
            Self::Ipapi => {
                "http://ip-api.com/json/?fields=status,message,query,country,countryCode,regionName,city,lat,lon,timezone"
                    .to_string()
            }
        }
    }
}

pub const AUTO_PROVIDER_ORDER: [GeoProviderId; 4] = [
    GeoProviderId::Ipwhois,
    GeoProviderId::Geojs,
    GeoProviderId::Ipinfo,
    GeoProviderId::Ipapi,
];

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TraceInfo {
    pub ip: Option<String>,
    pub country_code: Option<String>,
}

/// Parses `ip=...` and `loc=XX` from Cloudflare `/cdn-cgi/trace` responses.
pub fn parse_trace(body: &str) -> TraceInfo {
    let mut ip: Option<String> = None;
    let mut country_code: Option<String> = None;
    for line in body.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "ip" if !val.is_empty() && val.len() <= 45 => {
                ip = Some(val.to_string());
            }
            "loc" => {
                country_code = normalize_country_code(val);
            }
            _ => {}
        }
    }
    TraceInfo { ip, country_code }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GeoResult {
    pub ip: Option<String>,
    pub country_code: Option<String>,
    pub country_name: Option<String>,
    pub region: Option<String>,
    pub city: Option<String>,
    pub timezone: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
}

impl GeoResult {
    pub fn into_proxy_geo(self) -> ProxyGeo {
        ProxyGeo {
            country_code: self.country_code,
            country_name: self.country_name,
            region: self.region,
            city: self.city,
            timezone: self.timezone,
            latitude: self.latitude,
            longitude: self.longitude,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GeoLookupOutcome {
    pub geo: GeoResult,
    pub tunnel_ms: Option<i64>,
}

fn json_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => None,
    }
}

fn json_number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<f64>().ok().filter(|x| x.is_finite())
            }
        }
        _ => None,
    }
}

pub fn normalize_country_code(raw: &str) -> Option<String> {
    let code = raw.trim().to_ascii_uppercase();
    if code.len() == 2 && code.bytes().all(|b| b.is_ascii_uppercase()) {
        Some(code)
    } else {
        None
    }
}

fn normalize_timezone(value: Option<&Value>) -> Option<String> {
    let id = json_text(value)?;
    if matches!(id.as_str(), "UTC" | "GMT" | "Etc/UTC" | "Etc/GMT") {
        return Some(id);
    }
    let (area, loc) = id.split_once('/')?;
    if loc.is_empty() {
        return None;
    }
    let valid_area = matches!(
        area,
        "Africa"
            | "America"
            | "Antarctica"
            | "Arctic"
            | "Asia"
            | "Atlantic"
            | "Australia"
            | "Europe"
            | "Indian"
            | "Pacific"
            | "Etc"
    );
    if valid_area {
        Some(id)
    } else {
        None
    }
}

fn normalize_coordinate(value: Option<&Value>, limit: f64) -> Option<f64> {
    let n = json_number(value)?;
    if n.abs() <= limit {
        Some(n)
    } else {
        None
    }
}

pub fn region_name(code: &str) -> Option<&'static str> {
    match code.to_ascii_uppercase().as_str() {
        "AD" => Some("Andorra"),
        "AE" => Some("United Arab Emirates"),
        "AF" => Some("Afghanistan"),
        "AG" => Some("Antigua & Barbuda"),
        "AI" => Some("Anguilla"),
        "AL" => Some("Albania"),
        "AM" => Some("Armenia"),
        "AO" => Some("Angola"),
        "AQ" => Some("Antarctica"),
        "AR" => Some("Argentina"),
        "AS" => Some("American Samoa"),
        "AT" => Some("Austria"),
        "AU" => Some("Australia"),
        "AW" => Some("Aruba"),
        "AX" => Some("Åland Islands"),
        "AZ" => Some("Azerbaijan"),
        "BA" => Some("Bosnia & Herzegovina"),
        "BB" => Some("Barbados"),
        "BD" => Some("Bangladesh"),
        "BE" => Some("Belgium"),
        "BF" => Some("Burkina Faso"),
        "BG" => Some("Bulgaria"),
        "BH" => Some("Bahrain"),
        "BI" => Some("Burundi"),
        "BJ" => Some("Benin"),
        "BL" => Some("St. Barthélemy"),
        "BM" => Some("Bermuda"),
        "BN" => Some("Brunei"),
        "BO" => Some("Bolivia"),
        "BQ" => Some("Caribbean Netherlands"),
        "BR" => Some("Brazil"),
        "BS" => Some("Bahamas"),
        "BT" => Some("Bhutan"),
        "BV" => Some("Bouvet Island"),
        "BW" => Some("Botswana"),
        "BY" => Some("Belarus"),
        "BZ" => Some("Belize"),
        "CA" => Some("Canada"),
        "CC" => Some("Cocos (Keeling) Islands"),
        "CD" => Some("Congo - Kinshasa"),
        "CF" => Some("Central African Republic"),
        "CG" => Some("Congo - Brazzaville"),
        "CH" => Some("Switzerland"),
        "CI" => Some("Côte d’Ivoire"),
        "CK" => Some("Cook Islands"),
        "CL" => Some("Chile"),
        "CM" => Some("Cameroon"),
        "CN" => Some("China"),
        "CO" => Some("Colombia"),
        "CR" => Some("Costa Rica"),
        "CU" => Some("Cuba"),
        "CV" => Some("Cape Verde"),
        "CW" => Some("Curaçao"),
        "CX" => Some("Christmas Island"),
        "CY" => Some("Cyprus"),
        "CZ" => Some("Czechia"),
        "DE" => Some("Germany"),
        "DJ" => Some("Djibouti"),
        "DK" => Some("Denmark"),
        "DM" => Some("Dominica"),
        "DO" => Some("Dominican Republic"),
        "DZ" => Some("Algeria"),
        "EC" => Some("Ecuador"),
        "EE" => Some("Estonia"),
        "EG" => Some("Egypt"),
        "EH" => Some("Western Sahara"),
        "ER" => Some("Eritrea"),
        "ES" => Some("Spain"),
        "ET" => Some("Ethiopia"),
        "FI" => Some("Finland"),
        "FJ" => Some("Fiji"),
        "FK" => Some("Falkland Islands"),
        "FM" => Some("Micronesia"),
        "FO" => Some("Faroe Islands"),
        "FR" => Some("France"),
        "GA" => Some("Gabon"),
        "GB" => Some("United Kingdom"),
        "GD" => Some("Grenada"),
        "GE" => Some("Georgia"),
        "GF" => Some("French Guiana"),
        "GG" => Some("Guernsey"),
        "GH" => Some("Ghana"),
        "GI" => Some("Gibraltar"),
        "GL" => Some("Greenland"),
        "GM" => Some("Gambia"),
        "GN" => Some("Guinea"),
        "GP" => Some("Guadeloupe"),
        "GQ" => Some("Equatorial Guinea"),
        "GR" => Some("Greece"),
        "GS" => Some("South Georgia & South Sandwich Islands"),
        "GT" => Some("Guatemala"),
        "GU" => Some("Guam"),
        "GW" => Some("Guinea-Bissau"),
        "GY" => Some("Guyana"),
        "HK" => Some("Hong Kong SAR China"),
        "HM" => Some("Heard & McDonald Islands"),
        "HN" => Some("Honduras"),
        "HR" => Some("Croatia"),
        "HT" => Some("Haiti"),
        "HU" => Some("Hungary"),
        "ID" => Some("Indonesia"),
        "IE" => Some("Ireland"),
        "IL" => Some("Israel"),
        "IM" => Some("Isle of Man"),
        "IN" => Some("India"),
        "IO" => Some("British Indian Ocean Territory"),
        "IQ" => Some("Iraq"),
        "IR" => Some("Iran"),
        "IS" => Some("Iceland"),
        "IT" => Some("Italy"),
        "JE" => Some("Jersey"),
        "JM" => Some("Jamaica"),
        "JO" => Some("Jordan"),
        "JP" => Some("Japan"),
        "KE" => Some("Kenya"),
        "KG" => Some("Kyrgyzstan"),
        "KH" => Some("Cambodia"),
        "KI" => Some("Kiribati"),
        "KM" => Some("Comoros"),
        "KN" => Some("St. Kitts & Nevis"),
        "KP" => Some("North Korea"),
        "KR" => Some("South Korea"),
        "KW" => Some("Kuwait"),
        "KY" => Some("Cayman Islands"),
        "KZ" => Some("Kazakhstan"),
        "LA" => Some("Laos"),
        "LB" => Some("Lebanon"),
        "LC" => Some("St. Lucia"),
        "LI" => Some("Liechtenstein"),
        "LK" => Some("Sri Lanka"),
        "LR" => Some("Liberia"),
        "LS" => Some("Lesotho"),
        "LT" => Some("Lithuania"),
        "LU" => Some("Luxembourg"),
        "LV" => Some("Latvia"),
        "LY" => Some("Libya"),
        "MA" => Some("Morocco"),
        "MC" => Some("Monaco"),
        "MD" => Some("Moldova"),
        "ME" => Some("Montenegro"),
        "MF" => Some("St. Martin"),
        "MG" => Some("Madagascar"),
        "MH" => Some("Marshall Islands"),
        "MK" => Some("North Macedonia"),
        "ML" => Some("Mali"),
        "MM" => Some("Myanmar (Burma)"),
        "MN" => Some("Mongolia"),
        "MO" => Some("Macao SAR China"),
        "MP" => Some("Northern Mariana Islands"),
        "MQ" => Some("Martinique"),
        "MR" => Some("Mauritania"),
        "MS" => Some("Montserrat"),
        "MT" => Some("Malta"),
        "MU" => Some("Mauritius"),
        "MV" => Some("Maldives"),
        "MW" => Some("Malawi"),
        "MX" => Some("Mexico"),
        "MY" => Some("Malaysia"),
        "MZ" => Some("Mozambique"),
        "NA" => Some("Namibia"),
        "NC" => Some("New Caledonia"),
        "NE" => Some("Niger"),
        "NF" => Some("Norfolk Island"),
        "NG" => Some("Nigeria"),
        "NI" => Some("Nicaragua"),
        "NL" => Some("Netherlands"),
        "NO" => Some("Norway"),
        "NP" => Some("Nepal"),
        "NR" => Some("Nauru"),
        "NU" => Some("Niue"),
        "NZ" => Some("New Zealand"),
        "OM" => Some("Oman"),
        "PA" => Some("Panama"),
        "PE" => Some("Peru"),
        "PF" => Some("French Polynesia"),
        "PG" => Some("Papua New Guinea"),
        "PH" => Some("Philippines"),
        "PK" => Some("Pakistan"),
        "PL" => Some("Poland"),
        "PM" => Some("St. Pierre & Miquelon"),
        "PN" => Some("Pitcairn Islands"),
        "PR" => Some("Puerto Rico"),
        "PS" => Some("Palestinian Territories"),
        "PT" => Some("Portugal"),
        "PW" => Some("Palau"),
        "PY" => Some("Paraguay"),
        "QA" => Some("Qatar"),
        "RE" => Some("Réunion"),
        "RO" => Some("Romania"),
        "RS" => Some("Serbia"),
        "RU" => Some("Russia"),
        "RW" => Some("Rwanda"),
        "SA" => Some("Saudi Arabia"),
        "SB" => Some("Solomon Islands"),
        "SC" => Some("Seychelles"),
        "SD" => Some("Sudan"),
        "SE" => Some("Sweden"),
        "SG" => Some("Singapore"),
        "SH" => Some("St. Helena"),
        "SI" => Some("Slovenia"),
        "SJ" => Some("Svalbard & Jan Mayen"),
        "SK" => Some("Slovakia"),
        "SL" => Some("Sierra Leone"),
        "SM" => Some("San Marino"),
        "SN" => Some("Senegal"),
        "SO" => Some("Somalia"),
        "SR" => Some("Suriname"),
        "SS" => Some("South Sudan"),
        "ST" => Some("São Tomé & Príncipe"),
        "SV" => Some("El Salvador"),
        "SX" => Some("Sint Maarten"),
        "SY" => Some("Syria"),
        "SZ" => Some("Eswatini"),
        "TC" => Some("Turks & Caicos Islands"),
        "TD" => Some("Chad"),
        "TF" => Some("French Southern Territories"),
        "TG" => Some("Togo"),
        "TH" => Some("Thailand"),
        "TJ" => Some("Tajikistan"),
        "TK" => Some("Tokelau"),
        "TL" => Some("Timor-Leste"),
        "TM" => Some("Turkmenistan"),
        "TN" => Some("Tunisia"),
        "TO" => Some("Tonga"),
        "TR" => Some("Türkiye"),
        "TT" => Some("Trinidad & Tobago"),
        "TV" => Some("Tuvalu"),
        "TW" => Some("Taiwan"),
        "TZ" => Some("Tanzania"),
        "UA" => Some("Ukraine"),
        "UG" => Some("Uganda"),
        "UM" => Some("U.S. Outlying Islands"),
        "US" => Some("United States"),
        "UY" => Some("Uruguay"),
        "UZ" => Some("Uzbekistan"),
        "VA" => Some("Vatican City"),
        "VC" => Some("St. Vincent & Grenadines"),
        "VE" => Some("Venezuela"),
        "VG" => Some("British Virgin Islands"),
        "VI" => Some("U.S. Virgin Islands"),
        "VN" => Some("Vietnam"),
        "VU" => Some("Vanuatu"),
        "WF" => Some("Wallis & Futuna"),
        "WS" => Some("Samoa"),
        "XK" => Some("Kosovo"),
        "YE" => Some("Yemen"),
        "YT" => Some("Mayotte"),
        "ZA" => Some("South Africa"),
        "ZM" => Some("Zambia"),
        "ZW" => Some("Zimbabwe"),
        _ => None,
    }
}

fn normalize_geo(
    ip: Option<&Value>,
    country_code_val: Option<&Value>,
    country_name_val: Option<&Value>,
    region_val: Option<&Value>,
    city_val: Option<&Value>,
    timezone_val: Option<&Value>,
    lat_val: Option<&Value>,
    lon_val: Option<&Value>,
) -> GeoResult {
    let code = json_text(country_code_val).and_then(|s| normalize_country_code(&s));
    let country_name = json_text(country_name_val)
        .or_else(|| code.as_deref().and_then(region_name).map(str::to_string));
    GeoResult {
        ip: json_text(ip),
        country_code: code,
        country_name,
        region: json_text(region_val),
        city: json_text(city_val),
        timezone: normalize_timezone(timezone_val),
        latitude: normalize_coordinate(lat_val, 90.0),
        longitude: normalize_coordinate(lon_val, 180.0),
    }
}

pub fn parse_provider_response(provider: GeoProviderId, body: &Value) -> Result<GeoResult, String> {
    let obj = body
        .as_object()
        .ok_or_else(|| "Resposta não é um objeto JSON".to_string())?;
    match provider {
        GeoProviderId::Ipwhois => {
            if obj.get("success").and_then(Value::as_bool) == Some(false) {
                let msg = json_text(obj.get("message"))
                    .unwrap_or_else(|| "ipwho.is recusou a consulta".to_string());
                return Err(msg);
            }
            let tz = match obj.get("timezone") {
                Some(Value::Object(tz_obj)) => tz_obj.get("id"),
                other => other,
            };
            Ok(normalize_geo(
                obj.get("ip"),
                obj.get("country_code"),
                obj.get("country"),
                obj.get("region"),
                obj.get("city"),
                tz,
                obj.get("latitude"),
                obj.get("longitude"),
            ))
        }
        GeoProviderId::Geojs => Ok(normalize_geo(
            obj.get("ip"),
            obj.get("country_code"),
            obj.get("country"),
            obj.get("region"),
            obj.get("city"),
            obj.get("timezone"),
            obj.get("latitude"),
            obj.get("longitude"),
        )),
        GeoProviderId::Ipinfo => {
            if let Some(err_val) = obj.get("error") {
                let msg = err_val
                    .as_object()
                    .and_then(|m| json_text(m.get("message")))
                    .unwrap_or_else(|| "ipinfo.io recusou a consulta".to_string());
                return Err(msg);
            }
            let (lat_v, lon_v) = match json_text(obj.get("loc")) {
                Some(loc) => {
                    let mut parts = loc.split(',');
                    (
                        parts.next().map(|s| Value::String(s.to_string())),
                        parts.next().map(|s| Value::String(s.to_string())),
                    )
                }
                None => (None, None),
            };
            Ok(normalize_geo(
                obj.get("ip"),
                obj.get("country"),
                None,
                obj.get("region"),
                obj.get("city"),
                obj.get("timezone"),
                lat_v.as_ref(),
                lon_v.as_ref(),
            ))
        }
        GeoProviderId::Ipapi => {
            if obj.get("status").and_then(Value::as_str) != Some("success") {
                let msg = json_text(obj.get("message"))
                    .unwrap_or_else(|| "ip-api.com recusou a consulta".to_string());
                return Err(msg);
            }
            Ok(normalize_geo(
                obj.get("query"),
                obj.get("countryCode"),
                obj.get("country"),
                obj.get("regionName"),
                obj.get("city"),
                obj.get("timezone"),
                obj.get("lat"),
                obj.get("lon"),
            ))
        }
    }
}

pub const FATAL_PROXY_STATUSES: &[u16] = &[407, 593, 594, 595, 596, 597, 599];

pub fn proxy_status_error(status: u16) -> AppError {
    let details = serde_json::json!({ "proxyStatus": status });
    match status {
        407 | 597 => AppError::with_details(
            ErrorCode::ProxyAuthFailed,
            "O proxy recusou usuário ou senha",
            details,
        ),
        504 => AppError::with_details(
            ErrorCode::ProxyTimeout,
            "O proxy não respondeu a tempo",
            details,
        ),
        590 => AppError::with_details(
            ErrorCode::ProxyUnreachable,
            "O proxy respondeu com erro ao abrir a conexão",
            details,
        ),
        592 => AppError::with_details(
            ErrorCode::ProxyUnreachable,
            "O proxy respondeu com um status inválido",
            details,
        ),
        593 => AppError::with_details(
            ErrorCode::ProxyUnreachable,
            "Endereço do proxy ou do destino não encontrado (DNS)",
            details,
        ),
        594 => AppError::with_details(
            ErrorCode::ProxyUnreachable,
            "O proxy recusou a conexão",
            details,
        ),
        595 | 596 => AppError::with_details(
            ErrorCode::ProxyUnreachable,
            "A conexão com o proxy foi interrompida",
            details,
        ),
        599 => AppError::with_details(ErrorCode::ProxyUnreachable, "Erro no proxy remoto", details),
        _ => AppError::with_details(
            ErrorCode::ProxyUnreachable,
            format!("O proxy respondeu HTTP {status}"),
            details,
        ),
    }
}

pub fn is_fatal_proxy_error(error: &AppError) -> bool {
    if matches!(
        error.code,
        ErrorCode::ProxyTimeout | ErrorCode::ProxyAuthFailed | ErrorCode::Cancelled
    ) {
        return true;
    }
    error
        .details
        .as_ref()
        .and_then(|d| d.get("proxyStatus"))
        .and_then(Value::as_u64)
        .is_some_and(|s| FATAL_PROXY_STATUSES.contains(&(s as u16)))
}

fn format_error_chain(err: &(dyn StdError + 'static)) -> String {
    let mut parts = vec![err.to_string()];
    let mut cur = err.source();
    while let Some(src) = cur {
        parts.push(src.to_string());
        cur = src.source();
    }
    parts.join(": ")
}

pub(crate) fn classify_reqwest_error(err: &reqwest::Error) -> AppError {
    if err.is_timeout() {
        return AppError::with_details(
            ErrorCode::ProxyTimeout,
            "O proxy não respondeu a tempo",
            serde_json::json!({ "proxyStatus": 504 }),
        );
    }
    let full = format_error_chain(err);
    let lower = full.to_ascii_lowercase();
    if lower.contains("407")
        || lower.contains("proxy authentication required")
        || lower.contains("proxy auth")
    {
        return AppError::with_details(
            ErrorCode::ProxyAuthFailed,
            "O proxy recusou usuário ou senha",
            serde_json::json!({ "proxyStatus": 407 }),
        );
    }
    if lower.contains("certificate") || lower.contains("tls") {
        return AppError::with_details(
            ErrorCode::ProxyUnreachable,
            format!("Certificado TLS inválido: {full}"),
            serde_json::json!({ "tls": true }),
        );
    }
    AppError::with_details(
        ErrorCode::ProxyUnreachable,
        full,
        serde_json::json!({ "proxyStatus": 599 }),
    )
}

pub async fn request_via_local_proxy(
    proxy_port: u16,
    url: &str,
    timeout: Duration,
    accept_invalid_certs: bool,
) -> AppResult<(u16, String, i64)> {
    let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{proxy_port}"))
        .map_err(|e| AppError::internal(format!("Local proxy URL invalid: {e}")))?;

    let mut builder = reqwest::Client::builder()
        .proxy(proxy)
        .timeout(timeout)
        .user_agent("Facet proxy check");
    if accept_invalid_certs {
        builder = builder.danger_accept_invalid_certs(true);
    }
    let client = builder
        .build()
        .map_err(|e| AppError::internal(format!("HTTP client build error: {e}")))?;

    let started = Instant::now();
    let resp = client
        .get(url)
        .header("accept", "application/json, text/plain, */*")
        .send()
        .await
        .map_err(|e| classify_reqwest_error(&e))?;

    let elapsed_ms = started.elapsed().as_millis() as i64;
    let status = resp.status().as_u16();
    if status >= 590 || status == 407 || status == 504 {
        return Err(proxy_status_error(status));
    }

    let bytes = resp.bytes().await.map_err(|e| classify_reqwest_error(&e))?;
    let capped = if bytes.len() > MAX_GEO_BYTES {
        &bytes[..MAX_GEO_BYTES]
    } else {
        &bytes[..]
    };
    let body = String::from_utf8_lossy(capped).into_owned();
    Ok((status, body, elapsed_ms))
}

#[derive(Clone)]
pub struct GeoIpOptions {
    pub provider: Arc<dyn Fn() -> GeoIpProvider + Send + Sync>,
    pub token: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub url_overrides: HashMap<GeoProviderId, String>,
    pub ttl: Duration,
    pub timeout: Duration,
    pub accept_invalid_certs: bool,
}

impl Default for GeoIpOptions {
    fn default() -> Self {
        Self {
            provider: Arc::new(|| GeoIpProvider::Auto),
            token: Arc::new(|| None),
            url_overrides: HashMap::new(),
            ttl: DEFAULT_GEO_TTL,
            timeout: DEFAULT_GEO_TIMEOUT,
            accept_invalid_certs: false,
        }
    }
}

impl GeoIpOptions {
    pub fn with_static(provider: GeoIpProvider, token: Option<String>) -> Self {
        Self {
            provider: Arc::new(move || provider),
            token: Arc::new(move || token.clone()),
            ..Self::default()
        }
    }
}

#[derive(Clone)]
struct CachedGeo {
    at_ms: i64,
    geo: GeoResult,
}

pub struct GeoIpClient {
    options: GeoIpOptions,
    cache: RwLock<HashMap<String, CachedGeo>>,
}

impl GeoIpClient {
    pub fn new(options: GeoIpOptions) -> Self {
        Self {
            options,
            cache: RwLock::new(HashMap::new()),
        }
    }

    /// Seeds the Geo-IP cache with previously persisted proxy metadata from SQLite.
    pub fn remember(&self, ip: &str, geo: &ProxyGeo, at_ms: i64) {
        let trimmed = ip.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut guard = self.cache.write().expect("geo cache lock poisoned");
        if let Some(existing) = guard.get(trimmed) {
            if existing.at_ms >= at_ms {
                return;
            }
        }
        guard.insert(
            trimmed.to_string(),
            CachedGeo {
                at_ms,
                geo: GeoResult {
                    ip: Some(trimmed.to_string()),
                    country_code: geo.country_code.clone(),
                    country_name: geo.country_name.clone(),
                    region: geo.region.clone(),
                    city: geo.city.clone(),
                    timezone: geo.timezone.clone(),
                    latitude: geo.latitude,
                    longitude: geo.longitude,
                },
            },
        );
    }

    pub fn cached(&self, ip: Option<&str>) -> Option<GeoResult> {
        let ip = ip?.trim();
        if ip.is_empty() {
            return None;
        }
        let now_ms = Utc::now().timestamp_millis();
        let ttl_ms = self.options.ttl.as_millis() as i64;
        let guard = self.cache.read().expect("geo cache lock poisoned");
        let hit = guard.get(ip)?;
        if now_ms.saturating_sub(hit.at_ms) > ttl_ms {
            None
        } else {
            Some(hit.geo.clone())
        }
    }

    pub fn has_cached_entries(&self) -> bool {
        let now_ms = Utc::now().timestamp_millis();
        let ttl_ms = self.options.ttl.as_millis() as i64;
        let guard = self.cache.read().expect("geo cache lock poisoned");
        guard
            .values()
            .any(|hit| now_ms.saturating_sub(hit.at_ms) <= ttl_ms)
    }

    fn provider_url(&self, id: GeoProviderId, token: Option<&str>) -> String {
        if let Some(override_url) = self.options.url_overrides.get(&id) {
            override_url.clone()
        } else {
            id.default_url(token)
        }
    }

    /// Queries geolocation through the local proxy forwarder (`127.0.0.1:<proxy_port>`).
    pub async fn lookup(
        &self,
        proxy_port: u16,
        known_ip: Option<&str>,
    ) -> AppResult<GeoLookupOutcome> {
        if let Some(hit) = self.cached(known_ip) {
            return Ok(GeoLookupOutcome {
                geo: hit,
                tunnel_ms: None,
            });
        }

        let choice = (self.options.provider)();
        let order: Vec<GeoProviderId> = match choice {
            GeoIpProvider::Auto => AUTO_PROVIDER_ORDER.to_vec(),
            GeoIpProvider::Ipwhois => vec![GeoProviderId::Ipwhois],
            GeoIpProvider::Geojs => vec![GeoProviderId::Geojs],
            GeoIpProvider::Ipinfo => vec![GeoProviderId::Ipinfo],
            GeoIpProvider::Ipapi => vec![GeoProviderId::Ipapi],
        };
        let token = (self.options.token)();
        let token_ref = token.as_deref();
        let mut errors: Vec<String> = Vec::new();

        for id in order {
            let url = self.provider_url(id, token_ref);
            let res = request_via_local_proxy(
                proxy_port,
                &url,
                self.options.timeout,
                self.options.accept_invalid_certs,
            )
            .await;

            match res {
                Err(err) => {
                    if is_fatal_proxy_error(&err) {
                        return Err(err);
                    }
                    let msg = match token_ref {
                        Some(t) => redact_secrets(&err.message, &[t]),
                        None => err.message,
                    };
                    errors.push(format!("{}: {msg}", id.as_str()));
                }
                Ok((status, body, elapsed_ms)) => {
                    if status != 200 {
                        errors.push(format!("{}: HTTP {status}", id.as_str()));
                        continue;
                    }
                    let json: Value = match serde_json::from_str(&body) {
                        Ok(v) => v,
                        Err(_) => {
                            errors.push(format!("{}: resposta não é JSON", id.as_str()));
                            continue;
                        }
                    };
                    match parse_provider_response(id, &json) {
                        Err(reason) => {
                            let clean = match token_ref {
                                Some(t) => redact_secrets(&reason, &[t]),
                                None => reason,
                            };
                            errors.push(format!("{}: {clean}", id.as_str()));
                        }
                        Ok(mut geo) => {
                            if geo.ip.is_none() {
                                geo.ip = known_ip.map(str::to_string);
                            }
                            if let Some(ip) = geo.ip.clone() {
                                let mut guard =
                                    self.cache.write().expect("geo cache lock poisoned");
                                guard.insert(
                                    ip,
                                    CachedGeo {
                                        at_ms: Utc::now().timestamp_millis(),
                                        geo: geo.clone(),
                                    },
                                );
                            }
                            return Ok(GeoLookupOutcome {
                                geo,
                                tunnel_ms: Some(elapsed_ms),
                            });
                        }
                    }
                }
            }
        }

        Err(AppError::new(
            ErrorCode::GeoipFailed,
            format!("Nenhum provedor de geo-IP respondeu ({})", errors.join("; ")),
        ))
    }
}
