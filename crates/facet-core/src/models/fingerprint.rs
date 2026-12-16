use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{HashMap, HashSet};

use super::common::{BrowserKind, OsName};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ValueMode {
    #[default]
    Auto,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum GeoMode {
    #[default]
    Auto,
    Manual,
    Block,
    Prompt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WebrtcMode {
    #[default]
    ProxyOnly,
    Disabled,
    Real,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum NoiseMode {
    #[default]
    #[serde(alias = "on")]
    Brave,
    Off,
}

impl NoiseMode {
    pub fn is_enabled(self) -> bool {
        matches!(self, Self::Brave)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum FingerprintMode {
    #[default]
    Native,
    Emulated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UaBrand {
    pub brand: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenConfig {
    pub width: u32,
    pub height: u32,
    pub avail_width: u32,
    pub avail_height: u32,
    pub color_depth: u32,
    pub pixel_ratio: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UaDataConfig {
    pub brands: Vec<UaBrand>,
    pub full_version_list: Vec<UaBrand>,
    pub platform: String,
    pub platform_version: String,
    pub architecture: String,
    pub bitness: String,
    pub model: String,
    pub mobile: bool,
    pub wow64: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NavigatorConfig {
    pub platform: String,
    pub hardware_concurrency: u32,
    pub device_memory: Option<f64>,
    pub max_touch_points: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanguagesConfig {
    pub mode: ValueMode,
    pub list: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimezoneConfig {
    pub mode: ValueMode,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeolocationConfig {
    pub mode: GeoMode,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub accuracy: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebrtcConfig {
    pub mode: WebrtcMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoiseConfig {
    pub canvas: NoiseMode,
    pub webgl: NoiseMode,
    pub audio: NoiseMode,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FingerprintConfig {
    pub version: u8,
    pub mode: FingerprintMode,
    pub os: OsName,
    pub engine_major: u32,
    pub user_agent: String,
    pub ua_data: UaDataConfig,
    pub navigator: NavigatorConfig,
    pub screen: ScreenConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    pub languages: LanguagesConfig,
    pub timezone: TimezoneConfig,
    pub geolocation: GeolocationConfig,
    pub webrtc: WebrtcConfig,
    pub noise: NoiseConfig,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFingerprintConfig {
    version: u8,
    #[serde(default)]
    mode: Option<FingerprintMode>,
    os: OsName,
    engine_major: u32,
    user_agent: String,
    ua_data: UaDataConfig,
    navigator: NavigatorConfig,
    screen: ScreenConfig,
    #[serde(default)]
    device: Option<String>,
    languages: LanguagesConfig,
    timezone: TimezoneConfig,
    geolocation: GeolocationConfig,
    webrtc: WebrtcConfig,
    noise: NoiseConfig,
}

impl<'de> Deserialize<'de> for FingerprintConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawFingerprintConfig::deserialize(deserializer)?;
        let mode = match (raw.version, raw.mode) {
            (1, None) => FingerprintMode::Emulated,
            (_, Some(m)) => m,
            (_, None) => return Err(serde::de::Error::missing_field("mode")),
        };
        let version = if raw.version == 1 { 2 } else { raw.version };
        Ok(Self {
            version,
            mode,
            os: raw.os,
            engine_major: raw.engine_major,
            user_agent: raw.user_agent,
            ua_data: raw.ua_data,
            navigator: raw.navigator,
            screen: raw.screen,
            device: raw.device,
            languages: raw.languages,
            timezone: raw.timezone,
            geolocation: raw.geolocation,
            webrtc: raw.webrtc,
            noise: raw.noise,
        })
    }
}

pub fn fingerprint_key(config: &FingerprintConfig) -> Option<String> {
    if config.mode == FingerprintMode::Native {
        return None;
    }
    let s = &config.screen;
    let n = &config.navigator;
    let mem = n
        .device_memory
        .map(|v| {
            if v.fract() == 0.0 {
                format!("{}", v as i64)
            } else {
                v.to_string()
            }
        })
        .unwrap_or_else(|| "brave".to_string());
    let ratio = if s.pixel_ratio.fract() == 0.0 {
        format!("{}", s.pixel_ratio as i64)
    } else {
        s.pixel_ratio.to_string()
    };
    let mut parts = vec![
        config.os.as_str().to_string(),
        format!("{}x{}", s.width, s.height),
        format!("{}x{}", s.avail_width, s.avail_height),
        s.color_depth.to_string(),
        ratio,
        n.hardware_concurrency.to_string(),
        mem,
        n.max_touch_points.to_string(),
    ];
    if config.os.is_mobile() {
        if let Some(device) = &config.device {
            if !device.is_empty() {
                parts.push(device.clone());
            }
        }
    }
    Some(parts.join("|"))
}

#[derive(Debug, Clone, Default)]
pub struct FingerprintUsage {
    pub in_use: HashMap<String, usize>,
    pub used: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FingerprintGenerateInput {
    pub os: OsName,
    #[serde(default)]
    pub browser: Option<BrowserKind>,
    #[serde(default)]
    pub current: Option<FingerprintConfig>,
    #[serde(default)]
    pub fresh: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FingerprintCapabilities {
    pub engine_major: u32,
    pub product: String,
    pub host_os: OsName,
    pub native_user_agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<BrowserKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brands: Option<Vec<UaBrand>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_version_list: Option<Vec<UaBrand>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ua_suffix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_noise: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FingerprintSnapshot {
    pub configured: FingerprintConfig,
    pub effective: FingerprintConfig,
    pub engine_product: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenObservation {
    pub width: u32,
    pub height: u32,
    pub avail_width: u32,
    pub avail_height: u32,
    pub pixel_ratio: f64,
    pub color_depth: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FingerprintObservation {
    pub target_type: String,
    pub user_agent: String,
    pub platform: String,
    pub languages: Vec<String>,
    pub timezone: String,
    pub hardware_concurrency: u32,
    pub device_memory: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_touch_points: Option<u32>,
    pub screen: Option<ScreenObservation>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FingerprintSessionState {
    pub snapshot: Option<FingerprintSnapshot>,
    pub active: bool,
    pub pending_restart: bool,
    pub observations: Vec<FingerprintObservation>,
    pub warnings: Vec<String>,
}
