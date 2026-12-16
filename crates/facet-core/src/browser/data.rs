use std::collections::HashSet;

use crate::models::common::{DesktopOs, MobileOs, OsName};
use crate::models::fingerprint::{
    FingerprintCapabilities, FingerprintConfig, FingerprintMode, GeoMode, GeolocationConfig,
    LanguagesConfig, NavigatorConfig, NoiseConfig, NoiseMode, ScreenConfig, TimezoneConfig,
    UaBrand, UaDataConfig, ValueMode, WebrtcConfig, WebrtcMode,
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MobileGpu {
    pub vendor: &'static str,
    pub renderer: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MobileScreen {
    pub width: u32,
    pub height: u32,
    pub pixel_ratio: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MobileDevice {
    pub id: &'static str,
    pub os: MobileOs,
    pub name: &'static str,
    pub model: &'static str,
    pub os_version: &'static str,
    pub screen: MobileScreen,
    pub viewport_height: u32,
    pub cores: u32,
    pub memory: Option<f64>,
    pub gpu: MobileGpu,
}

const QUALCOMM: &str = "Qualcomm";
const ARM: &str = "ARM";
const APPLE_GPU: MobileGpu = MobileGpu {
    vendor: "Apple Inc.",
    renderer: "Apple GPU",
};

const fn android(
    id: &'static str,
    name: &'static str,
    model: &'static str,
    os_version: &'static str,
    width: u32,
    height: u32,
    pixel_ratio: f64,
    cores: u32,
    memory: f64,
    gpu: MobileGpu,
) -> MobileDevice {
    MobileDevice {
        id,
        os: MobileOs::Android,
        name,
        model,
        os_version,
        screen: MobileScreen {
            width,
            height,
            pixel_ratio,
        },
        viewport_height: height - 76,
        cores,
        memory: Some(memory),
        gpu,
    }
}

const fn iphone(
    id: &'static str,
    name: &'static str,
    os_version: &'static str,
    width: u32,
    height: u32,
    pixel_ratio: f64,
    chrome: u32,
) -> MobileDevice {
    MobileDevice {
        id,
        os: MobileOs::Ios,
        name,
        model: "",
        os_version,
        screen: MobileScreen {
            width,
            height,
            pixel_ratio,
        },
        viewport_height: height - chrome,
        cores: 4,
        memory: None,
        gpu: APPLE_GPU,
    }
}

pub const ANDROID_DEVICES: &[MobileDevice] = &[
    android(
        "galaxy-s25",
        "Samsung Galaxy S25",
        "SM-S931B",
        "15.0.0",
        384,
        832,
        2.8125,
        8,
        8.0,
        MobileGpu {
            vendor: QUALCOMM,
            renderer: "Adreno (TM) 830",
        },
    ),
    android(
        "galaxy-s24",
        "Samsung Galaxy S24",
        "SM-S921U",
        "15.0.0",
        384,
        832,
        2.8125,
        8,
        8.0,
        MobileGpu {
            vendor: QUALCOMM,
            renderer: "Adreno (TM) 750",
        },
    ),
    android(
        "galaxy-s23",
        "Samsung Galaxy S23",
        "SM-S911B",
        "14.0.0",
        360,
        780,
        3.0,
        8,
        8.0,
        MobileGpu {
            vendor: QUALCOMM,
            renderer: "Adreno (TM) 740",
        },
    ),
    android(
        "galaxy-a54",
        "Samsung Galaxy A54 5G",
        "SM-A546B",
        "14.0.0",
        384,
        854,
        2.8125,
        8,
        4.0,
        MobileGpu {
            vendor: ARM,
            renderer: "Mali-G68",
        },
    ),
    android(
        "pixel-9",
        "Google Pixel 9",
        "Pixel 9",
        "15.0.0",
        412,
        923,
        2.625,
        8,
        8.0,
        MobileGpu {
            vendor: ARM,
            renderer: "Mali-G715",
        },
    ),
    android(
        "pixel-8",
        "Google Pixel 8",
        "Pixel 8",
        "15.0.0",
        412,
        915,
        2.625,
        9,
        8.0,
        MobileGpu {
            vendor: ARM,
            renderer: "Mali-G715",
        },
    ),
    android(
        "pixel-7",
        "Google Pixel 7",
        "Pixel 7",
        "14.0.0",
        412,
        915,
        2.625,
        8,
        8.0,
        MobileGpu {
            vendor: ARM,
            renderer: "Mali-G710",
        },
    ),
    android(
        "redmi-note-13-pro",
        "Xiaomi Redmi Note 13 Pro 5G",
        "23117RA68G",
        "14.0.0",
        393,
        873,
        2.75,
        8,
        8.0,
        MobileGpu {
            vendor: QUALCOMM,
            renderer: "Adreno (TM) 710",
        },
    ),
    android(
        "moto-g84",
        "Motorola moto g84 5G",
        "moto g84 5G",
        "14.0.0",
        360,
        800,
        3.0,
        8,
        8.0,
        MobileGpu {
            vendor: QUALCOMM,
            renderer: "Adreno (TM) 619",
        },
    ),
];

pub const IOS_DEVICES: &[MobileDevice] = &[
    iphone("iphone-16-pro-max", "iPhone 16 Pro Max", "18.6", 440, 956, 3.0, 193),
    iphone("iphone-16-pro", "iPhone 16 Pro", "18.6", 402, 874, 3.0, 193),
    iphone("iphone-16", "iPhone 16", "18.5", 393, 852, 3.0, 193),
    iphone("iphone-15-pro-max", "iPhone 15 Pro Max", "18.6", 430, 932, 3.0, 193),
    iphone("iphone-15", "iPhone 15", "18.5", 393, 852, 3.0, 193),
    iphone("iphone-14", "iPhone 14", "18.5", 390, 844, 3.0, 180),
    iphone("iphone-13", "iPhone 13", "18.4", 390, 844, 3.0, 180),
    iphone("iphone-se-3", "iPhone SE (3ª geração)", "18.5", 375, 667, 2.0, 120),
];

pub fn mobile_devices_for(os: MobileOs) -> &'static [MobileDevice] {
    match os {
        MobileOs::Android => ANDROID_DEVICES,
        MobileOs::Ios => IOS_DEVICES,
    }
}

pub fn mobile_device(id: Option<&str>, os: MobileOs) -> Option<&'static MobileDevice> {
    let target = id?;
    mobile_devices_for(os).iter().find(|d| d.id == target)
}

pub fn fingerprint_device(os: OsName, device_id: Option<&str>) -> Option<&'static MobileDevice> {
    let mobile_os = match os {
        OsName::Android => MobileOs::Android,
        OsName::Ios => MobileOs::Ios,
        _ => return None,
    };
    mobile_device(device_id, mobile_os).or_else(|| mobile_devices_for(mobile_os).first())
}

pub fn device_screen(device: &MobileDevice) -> ScreenConfig {
    ScreenConfig {
        width: device.screen.width,
        height: device.screen.height,
        avail_width: device.screen.width,
        avail_height: device.screen.height,
        color_depth: 24,
        pixel_ratio: device.screen.pixel_ratio,
    }
}

const fn screen(
    width: u32,
    height: u32,
    reserved: u32,
    pixel_ratio: f64,
    color_depth: u32,
) -> ScreenConfig {
    ScreenConfig {
        width,
        height,
        avail_width: width,
        avail_height: height - reserved,
        color_depth,
        pixel_ratio,
    }
}

pub const WINDOWS_SCREENS: &[ScreenConfig] = &[
    screen(1920, 1080, 48, 1.0, 24),
    screen(1366, 768, 40, 1.0, 24),
    screen(1536, 864, 48, 1.25, 24),
    screen(2560, 1440, 48, 1.0, 24),
    screen(1440, 900, 40, 1.0, 24),
    screen(1600, 900, 40, 1.0, 24),
    screen(1680, 1050, 40, 1.0, 24),
    screen(1920, 1200, 48, 1.0, 24),
    screen(1280, 1024, 40, 1.0, 24),
    screen(1280, 800, 40, 1.0, 24),
    screen(1360, 768, 40, 1.0, 24),
    screen(2048, 1152, 48, 1.25, 24),
    screen(2560, 1440, 48, 1.5, 24),
    screen(1920, 1080, 48, 2.0, 24),
];

pub const MACOS_SCREENS: &[ScreenConfig] = &[
    screen(1512, 982, 38, 2.0, 30),
    screen(1440, 900, 38, 2.0, 30),
    screen(1728, 1117, 38, 2.0, 30),
    screen(1920, 1080, 25, 1.0, 24),
    screen(1470, 956, 38, 2.0, 30),
    screen(1680, 1050, 25, 2.0, 30),
    screen(1280, 800, 25, 2.0, 30),
    screen(2560, 1440, 25, 1.0, 24),
];

pub const LINUX_SCREENS: &[ScreenConfig] = &[
    screen(1920, 1080, 27, 1.0, 24),
    screen(2560, 1440, 27, 1.0, 24),
    screen(1366, 768, 27, 1.0, 24),
    screen(1920, 1200, 27, 1.0, 24),
    screen(1600, 900, 27, 1.0, 24),
    screen(1680, 1050, 27, 1.0, 24),
    screen(1440, 900, 27, 1.0, 24),
    screen(1920, 1080, 27, 2.0, 24),
];

pub fn screen_presets(os: DesktopOs) -> &'static [ScreenConfig] {
    match os {
        DesktopOs::Windows => WINDOWS_SCREENS,
        DesktopOs::Macos => MACOS_SCREENS,
        DesktopOs::Linux => LINUX_SCREENS,
    }
}

pub fn hardware_concurrency_presets(os: DesktopOs) -> &'static [u32] {
    match os {
        DesktopOs::Windows => &[4, 6, 8, 12, 16, 20, 24, 32],
        DesktopOs::Macos => &[4, 8, 10, 12, 14, 16],
        DesktopOs::Linux => &[4, 8, 12, 16, 20, 24, 32],
    }
}

pub const DEVICE_MEMORY_PRESETS: &[f64] = &[4.0, 8.0];

pub fn plausible_hardware(cores: u32, memory: f64) -> bool {
    memory >= 8.0 || cores <= 8
}

pub fn same_screen(a: &ScreenConfig, b: &ScreenConfig) -> bool {
    a.width == b.width
        && a.height == b.height
        && (a.pixel_ratio - b.pixel_ratio).abs() < f64::EPSILON
}

pub fn screen_key(value: &ScreenConfig) -> String {
    if value.pixel_ratio.fract() == 0.0 {
        format!("{}x{}@{}", value.width, value.height, value.pixel_ratio as i64)
    } else {
        format!("{}x{}@{}", value.width, value.height, value.pixel_ratio)
    }
}

/// Country -> primary browser language mapping based on CLDR likely subtags plus browser overrides.
const COUNTRY_LANGUAGE_MAP: &[(&str, &str)] = &[
    // Browser locale overrides (matching src/shared/data/country-locales.ts)
    ("IN", "en-IN"),
    ("PH", "en-PH"),
    ("PK", "en-PK"),
    ("KE", "en-KE"),
    // Major countries & CLDR likely subtags
    ("AD", "ca-AD"),
    ("AE", "ar-AE"),
    ("AF", "fa-AF"),
    ("AG", "en-AG"),
    ("AI", "en-AI"),
    ("AL", "sq-AL"),
    ("AM", "hy-AM"),
    ("AO", "pt-AO"),
    ("AR", "es-AR"),
    ("AS", "en-AS"),
    ("AT", "de-AT"),
    ("AU", "en-AU"),
    ("AW", "nl-AW"),
    ("AZ", "az-AZ"),
    ("BA", "bs-BA"),
    ("BB", "en-BB"),
    ("BD", "bn-BD"),
    ("BE", "nl-BE"),
    ("BF", "fr-BF"),
    ("BG", "bg-BG"),
    ("BH", "ar-BH"),
    ("BI", "rn-BI"),
    ("BJ", "fr-BJ"),
    ("BM", "en-BM"),
    ("BN", "ms-BN"),
    ("BO", "es-BO"),
    ("BR", "pt-BR"),
    ("BS", "en-BS"),
    ("BT", "dz-BT"),
    ("BW", "en-BW"),
    ("BY", "be-BY"),
    ("BZ", "en-BZ"),
    ("CA", "en-CA"),
    ("CD", "fr-CD"),
    ("CF", "fr-CF"),
    ("CG", "fr-CG"),
    ("CH", "de-CH"),
    ("CI", "fr-CI"),
    ("CL", "es-CL"),
    ("CM", "fr-CM"),
    ("CN", "zh-CN"),
    ("CO", "es-CO"),
    ("CR", "es-CR"),
    ("CU", "es-CU"),
    ("CV", "pt-CV"),
    ("CY", "el-CY"),
    ("CZ", "cs-CZ"),
    ("DE", "de-DE"),
    ("DJ", "aa-DJ"),
    ("DK", "da-DK"),
    ("DM", "en-DM"),
    ("DO", "es-DO"),
    ("DZ", "ar-DZ"),
    ("EC", "es-EC"),
    ("EE", "et-EE"),
    ("EG", "ar-EG"),
    ("ER", "ti-ER"),
    ("ES", "es-ES"),
    ("ET", "am-ET"),
    ("FI", "fi-FI"),
    ("FJ", "en-FJ"),
    ("FO", "fo-FO"),
    ("FR", "fr-FR"),
    ("GA", "fr-GA"),
    ("GB", "en-GB"),
    ("GD", "en-GD"),
    ("GE", "ka-GE"),
    ("GF", "fr-GF"),
    ("GH", "ak-GH"),
    ("GI", "en-GI"),
    ("GL", "kl-GL"),
    ("GM", "en-GM"),
    ("GN", "fr-GN"),
    ("GP", "fr-GP"),
    ("GQ", "es-GQ"),
    ("GR", "el-GR"),
    ("GT", "es-GT"),
    ("GU", "en-GU"),
    ("GW", "pt-GW"),
    ("GY", "en-GY"),
    ("HK", "zh-HK"),
    ("HN", "es-HN"),
    ("HR", "hr-HR"),
    ("HT", "ht-HT"),
    ("HU", "hu-HU"),
    ("ID", "id-ID"),
    ("IE", "en-IE"),
    ("IL", "he-IL"),
    ("IQ", "ar-IQ"),
    ("IR", "fa-IR"),
    ("IS", "is-IS"),
    ("IT", "it-IT"),
    ("JM", "en-JM"),
    ("JO", "ar-JO"),
    ("JP", "ja-JP"),
    ("KG", "ky-KG"),
    ("KH", "km-KH"),
    ("KM", "ar-KM"),
    ("KN", "en-KN"),
    ("KP", "ko-KP"),
    ("KR", "ko-KR"),
    ("KW", "ar-KW"),
    ("KY", "en-KY"),
    ("KZ", "kk-KZ"),
    ("LA", "lo-LA"),
    ("LB", "ar-LB"),
    ("LC", "en-LC"),
    ("LI", "de-LI"),
    ("LK", "si-LK"),
    ("LR", "en-LR"),
    ("LS", "st-LS"),
    ("LT", "lt-LT"),
    ("LU", "fr-LU"),
    ("LV", "lv-LV"),
    ("LY", "ar-LY"),
    ("MA", "ar-MA"),
    ("MC", "fr-MC"),
    ("MD", "ro-MD"),
    ("ME", "sr-ME"),
    ("MG", "mg-MG"),
    ("MK", "mk-MK"),
    ("ML", "bm-ML"),
    ("MM", "my-MM"),
    ("MN", "mn-MN"),
    ("MO", "zh-MO"),
    ("MQ", "fr-MQ"),
    ("MR", "ar-MR"),
    ("MT", "mt-MT"),
    ("MU", "en-MU"),
    ("MV", "dv-MV"),
    ("MW", "ny-MW"),
    ("MX", "es-MX"),
    ("MY", "ms-MY"),
    ("MZ", "pt-MZ"),
    ("NA", "en-NA"),
    ("NC", "fr-NC"),
    ("NE", "fr-NE"),
    ("NG", "en-NG"),
    ("NI", "es-NI"),
    ("NL", "nl-NL"),
    ("NO", "nb-NO"),
    ("NP", "ne-NP"),
    ("NZ", "en-NZ"),
    ("OM", "ar-OM"),
    ("PA", "es-PA"),
    ("PE", "es-PE"),
    ("PF", "fr-PF"),
    ("PG", "tpi-PG"),
    ("PL", "pl-PL"),
    ("PR", "es-PR"),
    ("PS", "ar-PS"),
    ("PT", "pt-PT"),
    ("PY", "gn-PY"),
    ("QA", "ar-QA"),
    ("RE", "fr-RE"),
    ("RO", "ro-RO"),
    ("RS", "sr-RS"),
    ("RU", "ru-RU"),
    ("RW", "rw-RW"),
    ("SA", "ar-SA"),
    ("SC", "fr-SC"),
    ("SD", "ar-SD"),
    ("SE", "sv-SE"),
    ("SG", "en-SG"),
    ("SI", "sl-SI"),
    ("SK", "sk-SK"),
    ("SL", "en-SL"),
    ("SM", "it-SM"),
    ("SN", "fr-SN"),
    ("SO", "so-SO"),
    ("SR", "nl-SR"),
    ("SS", "en-SS"),
    ("ST", "pt-ST"),
    ("SV", "es-SV"),
    ("SY", "ar-SY"),
    ("SZ", "en-SZ"),
    ("TD", "fr-TD"),
    ("TG", "fr-TG"),
    ("TH", "th-TH"),
    ("TJ", "tg-TJ"),
    ("TL", "pt-TL"),
    ("TM", "tk-TM"),
    ("TN", "ar-TN"),
    ("TO", "to-TO"),
    ("TR", "tr-TR"),
    ("TT", "en-TT"),
    ("TW", "zh-TW"),
    ("TZ", "sw-TZ"),
    ("UA", "uk-UA"),
    ("UG", "sw-UG"),
    ("US", "en-US"),
    ("UY", "es-UY"),
    ("UZ", "uz-UZ"),
    ("VA", "it-VA"),
    ("VC", "en-VC"),
    ("VE", "es-VE"),
    ("VG", "en-VG"),
    ("VI", "en-VI"),
    ("VN", "vi-VN"),
    ("VU", "bi-VU"),
    ("WS", "sm-WS"),
    ("XK", "sq-XK"),
    ("YE", "ar-YE"),
    ("ZA", "en-ZA"),
    ("ZM", "en-ZM"),
    ("ZW", "sn-ZW"),
];

pub fn languages_for_country(country_code: Option<&str>) -> Option<Vec<String>> {
    let raw = country_code?.trim().to_ascii_uppercase();
    if raw.len() != 2 || !raw.bytes().all(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let locale = COUNTRY_LANGUAGE_MAP
        .iter()
        .find(|(code, _)| *code == raw.as_str())
        .map(|(_, loc)| *loc)?;
    let language = locale.split('-').next().unwrap_or("en");
    let candidates: Vec<&str> = if language == "en" {
        vec![locale, "en"]
    } else {
        vec![locale, language, "en-US", "en"]
    };
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for item in candidates {
        if seen.insert(item.to_string()) {
            result.push(item.to_string());
        }
    }
    Some(result)
}

pub fn accept_languages_from(tags: &[&str]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut list = Vec::new();
    for raw in tags {
        let normalized = raw.trim().replace('_', "-");
        if normalized.is_empty() {
            continue;
        }
        let mut parts = normalized.split('-');
        let Some(lang) = parts.next() else {
            continue;
        };
        let lang_lower = lang.to_ascii_lowercase();
        if !(2..=3).contains(&lang_lower.len()) || !lang_lower.bytes().all(|b| b.is_ascii_lowercase())
        {
            continue;
        }
        let region_opt = parts.next();
        if parts.next().is_some() {
            // If there are script subtags etc., check if there's a 2-letter or 3-digit region
            // or ignore overly complex invalid tags
            continue;
        }
        let full = if let Some(region) = region_opt {
            let up = region.to_ascii_uppercase();
            let valid_alpha = up.len() == 2 && up.bytes().all(|b| b.is_ascii_uppercase());
            let valid_num = up.len() == 3 && up.bytes().all(|b| b.is_ascii_digit());
            if !valid_alpha && !valid_num {
                continue;
            }
            format!("{lang_lower}-{up}")
        } else {
            lang_lower.clone()
        };
        if seen.insert(full.clone()) {
            list.push(full);
        }
        if seen.insert(lang_lower.clone()) {
            list.push(lang_lower);
        }
    }
    if list.is_empty() {
        vec!["en-US".to_string(), "en".to_string()]
    } else {
        list
    }
}

pub fn valid_language(tag: &str) -> bool {
    let trimmed = tag.trim();
    if trimmed.len() < 2 || trimmed.len() > 35 {
        return false;
    }
    let mut parts = trimmed.split('-');
    let Some(primary) = parts.next() else {
        return false;
    };
    if !(2..=3).contains(&primary.len()) || !primary.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    for sub in parts {
        if sub.is_empty()
            || sub.len() > 8
            || !sub.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return false;
        }
    }
    true
}

pub fn valid_timezone(tz: &str) -> bool {
    let trimmed = tz.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return false;
    }
    if matches!(trimmed, "UTC" | "GMT" | "Etc/UTC" | "Etc/GMT") {
        return true;
    }
    if trimmed.starts_with('/') || trimmed.ends_with('/') || trimmed.contains("//") {
        return false;
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    if !(2..=3).contains(&parts.len()) {
        return false;
    }
    const VALID_AREAS: &[&str] = &[
        "Africa",
        "America",
        "Antarctica",
        "Arctic",
        "Asia",
        "Atlantic",
        "Australia",
        "Etc",
        "Europe",
        "Indian",
        "Pacific",
    ];
    if !VALID_AREAS.contains(&parts[0]) {
        return false;
    }
    parts[1..].iter().all(|seg| {
        !seg.is_empty()
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+'))
    })
}

const GREASE_CHARS: [char; 11] = [' ', '(', ':', '-', '.', '/', ')', ';', '=', '?', '_'];
const GREASE_VERSIONS: [&str; 3] = ["8", "99", "24"];
const BRAND_ORDERS: [[usize; 3]; 6] = [
    [0, 1, 2],
    [0, 2, 1],
    [1, 0, 2],
    [1, 2, 0],
    [2, 0, 1],
    [2, 1, 0],
];

/// Builds GREASE + Chromium (and optional brand) Client Hints lists.
/// For Ungoogled Chromium, `brand` is `None`, emitting only GREASE + `Chromium`.
pub fn build_ua_brands(
    engine_major: u32,
    full_version: Option<&str>,
    brand: Option<&str>,
) -> (Vec<UaBrand>, Vec<UaBrand>) {
    let major = engine_major.to_string();
    let full = full_version
        .map(str::to_string)
        .unwrap_or_else(|| format!("{major}.0.0.0"));
    let idx = engine_major as usize;
    let grease = UaBrand {
        brand: format!(
            "Not{}A{}Brand",
            GREASE_CHARS[idx % 11],
            GREASE_CHARS[(idx + 1) % 11]
        ),
        version: GREASE_VERSIONS[idx % 3].to_string(),
    };
    let grease_brand_name = grease.brand.clone();
    let grease_version = grease.version.clone();

    let brands: Vec<UaBrand> = if let Some(b) = brand {
        let order = BRAND_ORDERS[idx % 6];
        let mut slots: [Option<UaBrand>; 3] = [None, None, None];
        slots[order[0]] = Some(grease);
        slots[order[1]] = Some(UaBrand {
            brand: "Chromium".to_string(),
            version: major.clone(),
        });
        slots[order[2]] = Some(UaBrand {
            brand: b.to_string(),
            version: major,
        });
        slots.into_iter().flatten().collect()
    } else {
        let mut slots: [Option<UaBrand>; 2] = [None, None];
        slots[idx % 2] = Some(grease);
        slots[(idx + 1) % 2] = Some(UaBrand {
            brand: "Chromium".to_string(),
            version: major,
        });
        slots.into_iter().flatten().collect()
    };

    let full_version_list = brands
        .iter()
        .map(|b| {
            if b.brand == grease_brand_name {
                UaBrand {
                    brand: b.brand.clone(),
                    version: format!("{grease_version}.0.0.0"),
                }
            } else {
                UaBrand {
                    brand: b.brand.clone(),
                    version: full.clone(),
                }
            }
        })
        .collect();

    (brands, full_version_list)
}

pub struct OsPreset {
    pub ua_platform: &'static str,
    pub navigator_platform: &'static str,
    pub architecture: &'static str,
    pub bitness: &'static str,
}

pub fn os_preset(os: OsName) -> OsPreset {
    match os {
        OsName::Windows => OsPreset {
            ua_platform: "Windows",
            navigator_platform: "Win32",
            architecture: "x86",
            bitness: "64",
        },
        OsName::Macos => OsPreset {
            ua_platform: "macOS",
            navigator_platform: "MacIntel",
            architecture: "x86",
            bitness: "64",
        },
        OsName::Linux => OsPreset {
            ua_platform: "Linux",
            navigator_platform: "Linux x86_64",
            architecture: "x86",
            bitness: "64",
        },
        OsName::Android => OsPreset {
            ua_platform: "Android",
            navigator_platform: "Linux armv81",
            architecture: "",
            bitness: "",
        },
        OsName::Ios => OsPreset {
            ua_platform: "iOS",
            navigator_platform: "iPhone",
            architecture: "",
            bitness: "",
        },
    }
}

pub fn preset_user_agent(
    os: OsName,
    engine_major: u32,
    ua_suffix: &str,
    device: Option<&MobileDevice>,
) -> String {
    match os {
        OsName::Windows => format!(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{engine_major}.0.0.0 Safari/537.36{ua_suffix}"
        ),
        OsName::Macos => format!(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{engine_major}.0.0.0 Safari/537.36{ua_suffix}"
        ),
        OsName::Linux => format!(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{engine_major}.0.0.0 Safari/537.36{ua_suffix}"
        ),
        OsName::Android => format!(
            "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{engine_major}.0.0.0 Mobile Safari/537.36{ua_suffix}"
        ),
        OsName::Ios => {
            let version = device.map(|d| d.os_version).unwrap_or("18.6");
            let underscored = version.replace('.', "_");
            format!(
                "Mozilla/5.0 (iPhone; CPU iPhone OS {underscored} like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{version} Mobile/15E148 Safari/604.1"
            )
        }
    }
}

pub fn preset_platform_version(os: OsName, device: Option<&MobileDevice>) -> String {
    match os {
        OsName::Windows => "10.0.0".to_string(),
        OsName::Macos => "15.5.0".to_string(),
        OsName::Linux => "6.8.0".to_string(),
        OsName::Android => device.map(|d| d.os_version).unwrap_or("15.0.0").to_string(),
        OsName::Ios => device.map(|d| d.os_version).unwrap_or("18.6").to_string(),
    }
}

pub struct DefaultFingerprintOptions<'a> {
    pub mode: Option<FingerprintMode>,
    pub os: OsName,
    pub engine_major: u32,
    pub timezone: &'a str,
    pub languages: Option<Vec<String>>,
    pub screen: Option<ScreenConfig>,
    pub hardware_concurrency: Option<u32>,
    pub device: Option<&'a str>,
    pub capabilities: Option<&'a FingerprintCapabilities>,
}

pub fn create_default_fingerprint(options: DefaultFingerprintOptions<'_>) -> FingerprintConfig {
    let os = options.os;
    let preset = os_preset(os);
    let device = if os.is_mobile() {
        fingerprint_device(os, options.device)
    } else {
        None
    };

    let (brands, full_version_list) = match options.capabilities {
        Some(cap) => match (&cap.brands, &cap.full_version_list) {
            (Some(b), Some(f)) if !b.is_empty() && !f.is_empty() => (b.clone(), f.clone()),
            _ => build_ua_brands(options.engine_major, None, None),
        },
        None => build_ua_brands(options.engine_major, None, None),
    };
    let ua_suffix = options
        .capabilities
        .and_then(|c| c.ua_suffix.as_deref())
        .unwrap_or("");

    let base_screen = if let Some(dev) = device {
        device_screen(dev)
    } else if let Some(scr) = options.screen {
        scr
    } else {
        let desktop_os = match os {
            OsName::Windows => DesktopOs::Windows,
            OsName::Macos => DesktopOs::Macos,
            _ => DesktopOs::Linux,
        };
        screen_presets(desktop_os)[0].clone()
    };

    let mode = if device.is_some() {
        FingerprintMode::Emulated
    } else {
        options.mode.unwrap_or(FingerprintMode::Native)
    };

    FingerprintConfig {
        version: 2,
        mode,
        os,
        engine_major: options.engine_major,
        user_agent: preset_user_agent(os, options.engine_major, ua_suffix, device),
        ua_data: UaDataConfig {
            brands,
            full_version_list,
            platform: preset.ua_platform.to_string(),
            platform_version: preset_platform_version(os, device),
            architecture: preset.architecture.to_string(),
            bitness: preset.bitness.to_string(),
            model: device.map(|d| d.model.to_string()).unwrap_or_default(),
            mobile: device.is_some(),
            wow64: false,
        },
        navigator: NavigatorConfig {
            platform: preset.navigator_platform.to_string(),
            hardware_concurrency: device
                .map(|d| d.cores)
                .or(options.hardware_concurrency)
                .unwrap_or(8),
            device_memory: device.and_then(|d| d.memory),
            max_touch_points: if device.is_some() { 5 } else { 0 },
        },
        screen: base_screen,
        device: device.map(|d| d.id.to_string()),
        languages: LanguagesConfig {
            mode: ValueMode::Auto,
            list: options
                .languages
                .unwrap_or_else(|| vec!["en-US".to_string(), "en".to_string()]),
        },
        timezone: TimezoneConfig {
            mode: ValueMode::Auto,
            id: options.timezone.to_string(),
        },
        geolocation: GeolocationConfig {
            mode: GeoMode::Auto,
            latitude: None,
            longitude: None,
            accuracy: 100.0,
        },
        webrtc: WebrtcConfig {
            mode: WebrtcMode::ProxyOnly,
        },
        noise: NoiseConfig {
            canvas: NoiseMode::Brave,
            webgl: NoiseMode::Brave,
            audio: NoiseMode::Brave,
        },
    }
}
