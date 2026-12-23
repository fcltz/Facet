use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use chrono::Utc;
use rand::Rng;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::constants::{BROWSER_NAME_UNGOOGLED, PREVIEW_ENGINE_MAJOR};
use crate::db::BrowserCacheRepository;
use crate::error::{AppError, AppResult, ErrorCode};
use crate::logger::Logger;
use crate::models::browser::{BrowserCapabilitiesCacheEntry, BrowserInfo, BrowserSource};
use crate::models::common::{BrowserKind, DesktopOs, OsName};
use crate::models::fingerprint::{
    fingerprint_key, FingerprintCapabilities, FingerprintConfig, FingerprintMode,
    FingerprintObservation, FingerprintSnapshot, FingerprintUsage, GeoMode, ScreenConfig,
    ScreenObservation, UaBrand, ValueMode, WebrtcMode,
};
use crate::models::proxy::ProxyGeo;

use super::cdp::{wait_for_devtools_port, CdpClient};
use super::data::{
    build_ua_brands, create_default_fingerprint, device_screen, fingerprint_device,
    hardware_concurrency_presets, mobile_devices_for, os_preset, plausible_hardware,
    preset_user_agent, same_screen, screen_presets, valid_language, valid_timezone,
    DefaultFingerprintOptions, DEVICE_MEMORY_PRESETS,
};
use super::fingerprint_scripts::{document_script, worker_script, OBSERVE_FINGERPRINT};
use super::preferences::{prepare_preferences, PreferenceOptions};
use super::process::{inspect_process, terminate_owned_process, wait_for_exit};

const IP_GEO_ACCURACY: f64 = 1500.0;
pub const PREPARE_TIMEOUT_MS: u64 = 15_000;
const VANISH_WAIT_MS: u64 = 2_000;
const NAVIGATION_WAIT_MS: u64 = 300;
const NAVIGATION_REQUEST_MS: u64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostLocale {
    pub timezone: String,
    pub languages: Vec<String>,
}

impl Default for HostLocale {
    fn default() -> Self {
        Self {
            timezone: "UTC".to_string(),
            languages: vec!["en-US".to_string(), "en".to_string()],
        }
    }
}

pub fn host_os() -> OsName {
    #[cfg(target_os = "windows")]
    return OsName::Windows;
    #[cfg(target_os = "macos")]
    return OsName::Macos;
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    return OsName::Linux;
}

pub fn user_agent_suffix(user_agent: &str) -> String {
    if let Some(pos) = user_agent.find("Safari/537.36") {
        user_agent[pos + "Safari/537.36".len()..].to_string()
    } else {
        String::new()
    }
}

fn parse_chromium_major(product: &str) -> Option<u32> {
    for prefix in ["Chrome/", "Chromium/"] {
        if let Some(idx) = product.find(prefix) {
            let rest = &product[idx + prefix.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(major) = digits.parse::<u32>() {
                return Some(major);
            }
        }
    }
    None
}

fn parse_chromium_full(product: &str) -> Option<String> {
    for prefix in ["Chrome/", "Chromium/"] {
        if let Some(idx) = product.find(prefix) {
            let rest = &product[idx + prefix.len()..];
            let ver: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if !ver.is_empty() {
                return Some(ver);
            }
        }
    }
    None
}

pub fn capabilities_for(product: &str, user_agent: &str) -> AppResult<FingerprintCapabilities> {
    let major = parse_chromium_major(product).filter(|&m| m >= 100);
    if major.is_none() || user_agent.is_empty() {
        return Err(AppError::new(
            ErrorCode::FingerprintUnsupported,
            "Não foi possível identificar a versão Chromium do Ungoogled Chromium",
        ));
    }
    let major = major.unwrap();
    let native_user_agent = user_agent.replace("HeadlessChrome/", "Chrome/");
    let ua_suffix = user_agent_suffix(&native_user_agent);
    Ok(FingerprintCapabilities {
        engine_major: major,
        product: product.to_string(),
        host_os: host_os(),
        native_user_agent,
        browser: Some(BrowserKind::Ungoogled),
        brands: None,
        full_version_list: None,
        ua_suffix: Some(ua_suffix),
        native_noise: Some(true),
    })
}

pub fn fallback_brands(capabilities: &FingerprintCapabilities) -> (Vec<UaBrand>, Vec<UaBrand>) {
    let full = parse_chromium_full(&capabilities.product);
    build_ua_brands(capabilities.engine_major, full.as_deref(), None)
}

pub fn preview_capabilities(engine_major: Option<u32>) -> FingerprintCapabilities {
    let major = engine_major.unwrap_or(PREVIEW_ENGINE_MAJOR);
    let os = host_os();
    let base = create_default_fingerprint(DefaultFingerprintOptions {
        mode: Some(FingerprintMode::Native),
        os,
        engine_major: major,
        timezone: "UTC",
        languages: None,
        screen: None,
        hardware_concurrency: None,
        device: None,
        capabilities: None,
    });
    FingerprintCapabilities {
        engine_major: major,
        product: format!("Chrome/{major}.0.0.0"),
        host_os: os,
        native_user_agent: base.user_agent,
        browser: Some(BrowserKind::Ungoogled),
        brands: None,
        full_version_list: None,
        ua_suffix: Some(String::new()),
        native_noise: Some(true),
    }
}

fn file_stamp(path: &Path) -> AppResult<(i64, i64)> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(AppError::new(
            ErrorCode::BrowserNotFound,
            "Selecione um arquivo executável",
        ));
    }
    let size = meta.len() as i64;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Ok((size, mtime_ms))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawBrandsPayload {
    brands: Vec<UaBrand>,
    full_version_list: Vec<UaBrand>,
}

async fn read_ua_brands_cdp(
    client: &CdpClient,
    timeout_ms: u64,
) -> Option<(Vec<UaBrand>, Vec<UaBrand>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await.ok()?;
    let port = listener.local_addr().ok()?.port();

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break; };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let _ = stream.read(&mut buf).await;
                        let body = "<!doctype html><title>Facet</title>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    });
                }
            }
        }
    });

    let mut target_id: Option<String> = None;
    let result = async {
        let created = client
            .send(
                "Target.createTarget",
                Some(json!({ "url": format!("http://127.0.0.1:{port}/") })),
                None,
                timeout_ms,
            )
            .await
            .ok()?;
        let tid = created.get("targetId")?.as_str()?.to_string();
        target_id = Some(tid.clone());

        let attached = client
            .send(
                "Target.attachToTarget",
                Some(json!({ "targetId": tid, "flatten": true })),
                None,
                timeout_ms,
            )
            .await
            .ok()?;
        let sid = attached.get("sessionId")?.as_str()?.to_string();

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let ready = client
                .send(
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": format!("location.port === '{}' && document.readyState === 'complete' && 'userAgentData' in navigator", port),
                        "returnByValue": true
                    })),
                    Some(&sid),
                    2000,
                )
                .await
                .ok();
            let is_ready = ready
                .as_ref()
                .and_then(|v| v.pointer("/result/value"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if is_ready {
                break;
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }

        let eval = client
            .send(
                "Runtime.evaluate",
                Some(json!({
                    "expression": "navigator.userAgentData.getHighEntropyValues(['fullVersionList']).then((v) => ({ brands: v.brands, fullVersionList: v.fullVersionList }))",
                    "awaitPromise": true,
                    "returnByValue": true
                })),
                Some(&sid),
                timeout_ms,
            )
            .await
            .ok()?;
        let value = eval.pointer("/result/value")?.clone();
        let parsed: RawBrandsPayload = serde_json::from_value(value).ok()?;
        if parsed.brands.is_empty() || parsed.full_version_list.is_empty() {
            return None;
        }
        Some((parsed.brands, parsed.full_version_list))
    }
    .await;

    if let Some(tid) = target_id {
        let _ = client
            .send("Target.closeTarget", Some(json!({ "targetId": tid })), None, 2000)
            .await;
    }
    let _ = shutdown_tx.send(());
    result
}

/// Probes Ungoogled Chromium capabilities using `--headless=new`, checking the persistent
/// `BrowserCacheRepository` (`executable_path`, `file_size`, `mtime_ms`) first so repeated
/// boots do not re-spawn the browser unnecessarily.
pub async fn probe_browser_info(
    executable: &Path,
    source: BrowserSource,
    profiles_dir: &Path,
    probe_dir: &Path,
    cache: Option<&BrowserCacheRepository>,
    logger: &Logger,
) -> AppResult<BrowserInfo> {
    let canonical = fs::canonicalize(executable).unwrap_or_else(|_| executable.to_path_buf());
    let (file_size, mtime_ms) = file_stamp(&canonical)?;
    let exe_str = canonical.to_string_lossy().into_owned();

    if let Some(repo) = cache {
        if let Ok(Some(entry)) = repo.get(&exe_str) {
            if entry.file_size == file_size && entry.mtime_ms == mtime_ms {
                if let Ok(caps) =
                    serde_json::from_str::<FingerprintCapabilities>(&entry.capabilities_json)
                {
                    return Ok(BrowserInfo {
                        kind: BrowserKind::Ungoogled,
                        name: BROWSER_NAME_UNGOOGLED.to_string(),
                        available: true,
                        executable_path: Some(exe_str),
                        source: Some(source),
                        product: Some(caps.product.clone()),
                        user_agent: Some(caps.native_user_agent.clone()),
                        profiles_dir: profiles_dir.to_string_lossy().into_owned(),
                        error: None,
                        checking: false,
                        fingerprint_capabilities: Some(caps),
                    });
                }
            }
        }
    }

    fs::create_dir_all(probe_dir)?;
    let probe_id = Uuid::new_v4().to_string();
    let dir = probe_dir.join(&probe_id);
    fs::create_dir_all(&dir)?;

    prepare_preferences(
        &dir,
        &["en-US".to_string(), "en".to_string()],
        logger,
        &PreferenceOptions::default(),
    )?;

    let mut cmd = tokio::process::Command::new(&canonical);
    cmd.args([
        format!("--user-data-dir={}", dir.display()),
        "--remote-debugging-address=127.0.0.1".to_string(),
        "--remote-debugging-port=0".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-background-mode".to_string(),
        "--hide-crash-restore-bubble".to_string(),
        "--headless=new".to_string(),
        "about:blank".to_string(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|e| {
        AppError::new(
            ErrorCode::BrowserStartFailed,
            format!("Falha ao iniciar sondagem do Ungoogled Chromium: {e}"),
        )
    })?;
    let pid = child.id();

    let probe_result = async {
        let (port, browser_path) =
            wait_for_devtools_port(&dir, Duration::from_secs(20)).await?;
        let endpoint = format!("ws://127.0.0.1:{port}{browser_path}");
        let client = CdpClient::connect(&endpoint, 3000).await?;

        let version = client
            .send("Browser.getVersion", None, None, 5000)
            .await?;
        let product = version
            .get("product")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let user_agent = version
            .get("userAgent")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let mut caps = capabilities_for(&product, &user_agent)?;
        let (brands, full_version_list) = match read_ua_brands_cdp(&client, 5000).await {
            Some(pair) => pair,
            None => fallback_brands(&caps),
        };
        caps.brands = Some(brands);
        caps.full_version_list = Some(full_version_list);

        let _ = client.send("Browser.close", None, None, 2000).await;
        client.close();
        Ok::<FingerprintCapabilities, AppError>(caps)
    }
    .await;

    if let Some(p) = pid {
        if let Ok(Some(identity)) = inspect_process(p).await {
            if !wait_for_exit(&identity, &dir, 3000).await.unwrap_or(false) {
                let _ = terminate_owned_process(&identity, &dir).await;
                let _ = wait_for_exit(&identity, &dir, 3000).await;
            }
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
    let _ = fs::remove_dir_all(&dir);

    let caps = probe_result?;
    if let Some(repo) = cache {
        if let Ok(caps_json) = serde_json::to_string(&caps) {
            let entry = BrowserCapabilitiesCacheEntry {
                executable_path: exe_str.clone(),
                file_size,
                mtime_ms,
                capabilities_json: caps_json,
                updated_at: Utc::now().timestamp_millis(),
            };
            let _ = repo.upsert(&entry);
        }
    }

    Ok(BrowserInfo {
        kind: BrowserKind::Ungoogled,
        name: BROWSER_NAME_UNGOOGLED.to_string(),
        available: true,
        executable_path: Some(exe_str),
        source: Some(source),
        product: Some(caps.product.clone()),
        user_agent: Some(caps.native_user_agent.clone()),
        profiles_dir: profiles_dir.to_string_lossy().into_owned(),
        error: None,
        checking: false,
        fingerprint_capabilities: Some(caps),
    })
}

pub fn validate_fingerprint_config(config: &FingerprintConfig) -> AppResult<()> {
    if !valid_timezone(&config.timezone.id) {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            format!("Fuso horário inválido: {}", config.timezone.id),
        ));
    }
    if config.languages.list.is_empty() || config.languages.list.len() > 10 {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "Lista de idiomas inválida",
        ));
    }
    for lang in &config.languages.list {
        if !valid_language(lang) {
            return Err(AppError::new(
                ErrorCode::ValidationError,
                format!("Idioma inválido: {lang}"),
            ));
        }
    }
    if config.screen.avail_width > config.screen.width
        || config.screen.avail_height > config.screen.height
    {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "Área útil da tela maior que a resolução",
        ));
    }
    if config.geolocation.mode == GeoMode::Manual
        && (config.geolocation.latitude.is_none() || config.geolocation.longitude.is_none())
    {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "Coordenadas obrigatórias no modo manual de geolocalização",
        ));
    }
    if config.noise.canvas != config.noise.webgl || config.noise.canvas != config.noise.audio {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "Configuração de ruído acoplada inválida",
        ));
    }
    if config.os.is_mobile() && fingerprint_device(config.os, config.device.as_deref()).is_none() {
        return Err(AppError::new(
            ErrorCode::ValidationError,
            "Dispositivo móvel inválido",
        ));
    }
    Ok(())
}

pub fn canonical_fingerprint(
    input: &FingerprintConfig,
    capabilities: &FingerprintCapabilities,
) -> AppResult<FingerprintConfig> {
    validate_fingerprint_config(input)?;
    let native = input.mode == FingerprintMode::Native;
    let os = if native {
        capabilities.host_os
    } else {
        input.os
    };
    let device = if native {
        None
    } else {
        fingerprint_device(os, input.device.as_deref())
    };
    let preset = os_preset(os);
    let (brands, full_version_list) = match (&capabilities.brands, &capabilities.full_version_list) {
        (Some(b), Some(f)) if !b.is_empty() && !f.is_empty() => (b.clone(), f.clone()),
        _ => fallback_brands(capabilities),
    };
    let ua_suffix = capabilities.ua_suffix.as_deref().unwrap_or("");

    let mut out = input.clone();
    out.version = 2;
    out.os = os;
    out.engine_major = capabilities.engine_major;
    out.ua_data.brands = brands;
    out.ua_data.full_version_list = full_version_list;
    out.ua_data.platform = preset.ua_platform.to_string();
    out.ua_data.architecture = preset.architecture.to_string();
    out.ua_data.bitness = preset.bitness.to_string();
    out.ua_data.wow64 = false;

    if let Some(dev) = device {
        out.mode = FingerprintMode::Emulated;
        out.device = Some(dev.id.to_string());
        out.user_agent = preset_user_agent(os, capabilities.engine_major, ua_suffix, Some(dev));
        out.ua_data.platform_version = dev.os_version.to_string();
        out.ua_data.model = dev.model.to_string();
        out.ua_data.mobile = true;
        out.navigator.platform = preset.navigator_platform.to_string();
        out.navigator.hardware_concurrency = dev.cores;
        out.navigator.device_memory = dev.memory;
        out.navigator.max_touch_points = 5;
        out.screen = device_screen(dev);
    } else {
        out.device = None;
        out.user_agent = if native {
            capabilities.native_user_agent.clone()
        } else {
            preset_user_agent(os, capabilities.engine_major, ua_suffix, None)
        };
        out.ua_data.platform_version = super::data::preset_platform_version(os, None);
        out.ua_data.model = String::new();
        out.ua_data.mobile = false;
        out.navigator.platform = preset.navigator_platform.to_string();
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct HardwareCandidate {
    pub screen: ScreenConfig,
    pub cores: u32,
    pub memory: Option<f64>,
    pub device: Option<String>,
    pub key: String,
}

pub fn hardware_combinations(os: OsName) -> Vec<HardwareCandidate> {
    match os {
        OsName::Android | OsName::Ios => {
            let mobile_os = match os {
                OsName::Android => crate::models::common::MobileOs::Android,
                _ => crate::models::common::MobileOs::Ios,
            };
            mobile_devices_for(mobile_os)
                .iter()
                .map(|dev| {
                    let screen = device_screen(dev);
                    let dummy = create_default_fingerprint(DefaultFingerprintOptions {
                        mode: Some(FingerprintMode::Emulated),
                        os,
                        engine_major: PREVIEW_ENGINE_MAJOR,
                        timezone: "UTC",
                        languages: None,
                        screen: Some(screen.clone()),
                        hardware_concurrency: Some(dev.cores),
                        device: Some(dev.id),
                        capabilities: None,
                    });
                    let key = fingerprint_key(&dummy).unwrap_or_default();
                    HardwareCandidate {
                        screen,
                        cores: dev.cores,
                        memory: dev.memory,
                        device: Some(dev.id.to_string()),
                        key,
                    }
                })
                .collect()
        }
        OsName::Windows | OsName::Macos | OsName::Linux => {
            let desktop_os = match os {
                OsName::Windows => DesktopOs::Windows,
                OsName::Macos => DesktopOs::Macos,
                _ => DesktopOs::Linux,
            };
            let mut combos = Vec::new();
            for scr in screen_presets(desktop_os) {
                for &cores in hardware_concurrency_presets(desktop_os) {
                    for &mem in DEVICE_MEMORY_PRESETS {
                        if !plausible_hardware(cores, mem) {
                            continue;
                        }
                        let mut dummy = create_default_fingerprint(DefaultFingerprintOptions {
                            mode: Some(FingerprintMode::Emulated),
                            os,
                            engine_major: PREVIEW_ENGINE_MAJOR,
                            timezone: "UTC",
                            languages: None,
                            screen: Some(scr.clone()),
                            hardware_concurrency: Some(cores),
                            device: None,
                            capabilities: None,
                        });
                        dummy.navigator.device_memory = Some(mem);
                        let key = fingerprint_key(&dummy).unwrap_or_default();
                        combos.push(HardwareCandidate {
                            screen: scr.clone(),
                            cores,
                            memory: Some(mem),
                            device: None,
                            key,
                        });
                    }
                }
            }
            combos
        }
    }
}

pub fn track_fingerprint(usage: &mut FingerprintUsage, config: &FingerprintConfig) {
    if let Some(key) = fingerprint_key(config) {
        usage.used.insert(key.clone());
        *usage.in_use.entry(key).or_insert(0) += 1;
    }
}

fn preferred_candidates<'a>(
    candidates: &'a [HardwareCandidate],
    usage: &FingerprintUsage,
) -> Vec<&'a HardwareCandidate> {
    let fresh: Vec<_> = candidates
        .iter()
        .filter(|h| !usage.used.contains(&h.key))
        .collect();
    if !fresh.is_empty() {
        return fresh;
    }
    let free: Vec<_> = candidates
        .iter()
        .filter(|h| !usage.in_use.contains_key(&h.key))
        .collect();
    if !free.is_empty() {
        return free;
    }
    let least = candidates
        .iter()
        .map(|h| usage.in_use.get(&h.key).copied().unwrap_or(0))
        .min()
        .unwrap_or(0);
    candidates
        .iter()
        .filter(|h| usage.in_use.get(&h.key).copied().unwrap_or(0) == least)
        .collect()
}

pub fn generate_fingerprint(
    os: OsName,
    capabilities: &FingerprintCapabilities,
    current: Option<&FingerprintConfig>,
    base: Option<&FingerprintConfig>,
    usage: Option<&FingerprintUsage>,
) -> AppResult<FingerprintConfig> {
    let default_usage = FingerprintUsage::default();
    let usage_ref = usage.unwrap_or(&default_usage);
    let mut start = current.or(base).cloned().unwrap_or_else(|| {
        create_default_fingerprint(DefaultFingerprintOptions {
            mode: Some(FingerprintMode::Emulated),
            os,
            engine_major: capabilities.engine_major,
            timezone: "UTC",
            languages: None,
            screen: None,
            hardware_concurrency: None,
            device: None,
            capabilities: Some(capabilities),
        })
    });

    let all = hardware_combinations(os);
    let others: Vec<HardwareCandidate> = if let Some(cur) = current {
        all.iter()
            .filter(|h| match (&h.device, &cur.device) {
                (Some(hd), Some(cd)) => hd != cd,
                (Some(_), None) => true,
                _ => !same_screen(&h.screen, &cur.screen),
            })
            .cloned()
            .collect()
    } else {
        all.clone()
    };
    let source = if others.is_empty() { &all } else { &others };
    let pool = preferred_candidates(source, usage_ref);
    let idx = if pool.len() <= 1 {
        0
    } else {
        rand::thread_rng().gen_range(0..pool.len())
    };
    let chosen = pool[idx];

    start.version = 2;
    start.mode = FingerprintMode::Emulated;
    start.os = os;
    start.screen = chosen.screen.clone();
    start.navigator.hardware_concurrency = chosen.cores;
    start.navigator.device_memory = chosen.memory;
    start.navigator.max_touch_points = if chosen.device.is_some() { 5 } else { 0 };
    start.device = chosen.device.clone();

    canonical_fingerprint(&start, capabilities)
}

pub fn sync_fingerprint(
    fingerprint: &FingerprintConfig,
    proxy: Option<&ProxyGeo>,
    host: &HostLocale,
) -> FingerprintConfig {
    let mut next = fingerprint.clone();
    let Some(proxy) = proxy else {
        if next.timezone.mode == ValueMode::Auto {
            next.timezone.id = host.timezone.clone();
        }
        if next.languages.mode == ValueMode::Auto && !host.languages.is_empty() {
            next.languages.list = host.languages.clone();
        }
        if next.geolocation.mode == GeoMode::Auto {
            next.geolocation.latitude = None;
            next.geolocation.longitude = None;
        }
        return next;
    };

    if next.timezone.mode == ValueMode::Auto {
        if let Some(ref tz) = proxy.timezone {
            next.timezone.id = tz.clone();
        }
    }
    if next.languages.mode == ValueMode::Auto {
        if let Some(langs) = super::data::languages_for_country(proxy.country_code.as_deref()) {
            next.languages.list = langs;
        }
    }
    if next.geolocation.mode == GeoMode::Auto {
        next.geolocation.latitude = proxy.latitude;
        next.geolocation.longitude = proxy.longitude;
        next.geolocation.accuracy = IP_GEO_ACCURACY;
    }
    next
}

pub fn resolve_fingerprint(
    configured: &FingerprintConfig,
    capabilities: &FingerprintCapabilities,
    proxy: Option<&ProxyGeo>,
    host: &HostLocale,
    now: i64,
) -> AppResult<FingerprintSnapshot> {
    let canonical = canonical_fingerprint(configured, capabilities)?;
    if let Some(p) = proxy {
        let missing_tz = canonical.timezone.mode == ValueMode::Auto && p.timezone.is_none();
        let missing_langs = canonical.languages.mode == ValueMode::Auto
            && super::data::languages_for_country(p.country_code.as_deref()).is_none();
        if missing_tz || missing_langs {
            return Err(AppError::new(
                ErrorCode::FingerprintGeoRequired,
                "O proxy não tem fuso/idiomas disponíveis. Verifique o geo-IP ou configure esses campos manualmente.",
            ));
        }
    }

    let mut effective = sync_fingerprint(&canonical, proxy, host);
    validate_fingerprint_config(&effective)?;
    if effective.geolocation.mode == GeoMode::Auto
        && proxy
            .map(|p| p.latitude.is_none() || p.longitude.is_none())
            .unwrap_or(true)
    {
        effective.geolocation.latitude = None;
        effective.geolocation.longitude = None;
    }

    Ok(FingerprintSnapshot {
        configured: canonical,
        effective,
        engine_product: capabilities.product.clone(),
        created_at: now,
    })
}

pub fn same_fingerprint(a: &FingerprintConfig, b: &FingerprintConfig) -> bool {
    serde_json::to_value(a).ok() == serde_json::to_value(b).ok()
}

pub fn geo_permission(config: &FingerprintConfig) -> &'static str {
    if config.geolocation.mode == GeoMode::Prompt {
        return "prompt";
    }
    if config.geolocation.mode == GeoMode::Block
        || config.geolocation.latitude.is_none()
        || config.geolocation.longitude.is_none()
    {
        "denied"
    } else {
        "granted"
    }
}

pub fn fingerprint_target_filter() -> Value {
    json!([
        { "type": "page" },
        { "type": "iframe" },
        { "type": "worker" },
        { "type": "shared_worker" },
        { "type": "service_worker" },
        { "exclude": true }
    ])
}

#[derive(Debug, Clone)]
struct PreparedTarget {
    session_id: String,
    target_type: String,
    url: String,
    ready: Arc<tokio::sync::RwLock<Option<AppResult<()>>>>,
    notify: Arc<Notify>,
}

pub struct FingerprintController {
    client: Arc<CdpClient>,
    config: FingerprintConfig,
    logger: Logger,
    view_scale: Option<f64>,
    targets: Arc<Mutex<HashMap<String, PreparedTarget>>>,
    failures: Arc<Mutex<HashMap<String, AppError>>>,
    warnings: Arc<Mutex<HashSet<String>>>,
    target_notify: Arc<Notify>,
    closed: Arc<AtomicBool>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl FingerprintController {
    pub fn new(
        client: Arc<CdpClient>,
        config: FingerprintConfig,
        logger: Logger,
        view_scale: Option<f64>,
    ) -> Self {
        let mut warn_set = HashSet::new();
        warn_set.insert("externalNavigation".to_string());
        if config.mode == FingerprintMode::Emulated {
            warn_set.insert("partialEmulation".to_string());
        }
        if config.mode == FingerprintMode::Emulated && config.os == OsName::Ios {
            warn_set.insert("iosEngine".to_string());
        }
        if config.webrtc.mode == WebrtcMode::Disabled {
            warn_set.insert("pageWebrtc".to_string());
        }

        Self {
            client,
            config,
            logger,
            view_scale,
            targets: Arc::new(Mutex::new(HashMap::new())),
            failures: Arc::new(Mutex::new(HashMap::new())),
            warnings: Arc::new(Mutex::new(warn_set)),
            target_notify: Arc::new(Notify::new()),
            closed: Arc::new(AtomicBool::new(false)),
            tasks: Mutex::new(Vec::new()),
        }
    }

    pub async fn start(&self, on_fatal: impl Fn(AppError) + Send + Sync + 'static) -> AppResult<()> {
        let perm = geo_permission(&self.config);
        self.client
            .send(
                "Browser.setPermission",
                Some(json!({
                    "permission": { "name": "geolocation" },
                    "setting": perm
                })),
                None,
                5000,
            )
            .await?;

        let mut attached_rx = self.client.on("Target.attachedToTarget");
        let mut detached_rx = self.client.on("Target.detachedFromTarget");

        self.client
            .send(
                "Target.setAutoAttach",
                Some(json!({
                    "autoAttach": true,
                    "waitForDebuggerOnStart": true,
                    "flatten": true,
                    "filter": fingerprint_target_filter(),
                })),
                None,
                5000,
            )
            .await?;

        let client_a = self.client.clone();
        let config_a = self.config.clone();
        let logger_a = self.logger.clone();
        let view_scale_a = self.view_scale;
        let targets_a = self.targets.clone();
        let failures_a = self.failures.clone();
        let warnings_a = self.warnings.clone();
        let notify_a = self.target_notify.clone();
        let closed_a = self.closed.clone();
        let fatal_cb = Arc::new(on_fatal);

        let h_attach = tokio::spawn(async move {
            while let Some(ev) = attached_rx.recv().await {
                if closed_a.load(Ordering::Acquire) {
                    break;
                }
                let Some(sid) = ev
                    .params
                    .get("sessionId")
                    .and_then(|s| s.as_str())
                    .map(str::to_string)
                else {
                    continue;
                };
                let Some(info) = ev.params.get("targetInfo") else {
                    continue;
                };
                let target_id = info
                    .get("targetId")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                let target_type = info
                    .get("type")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                let target_url = info
                    .get("url")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();

                let ready_cell = Arc::new(tokio::sync::RwLock::new(None));
                let target_notif = Arc::new(Notify::new());
                if !target_id.is_empty() {
                    if let Ok(mut map) = targets_a.lock() {
                        map.insert(
                            target_id.clone(),
                            PreparedTarget {
                                session_id: sid.clone(),
                                target_type: target_type.clone(),
                                url: target_url.clone(),
                                ready: ready_cell.clone(),
                                notify: target_notif.clone(),
                            },
                        );
                    }
                    notify_a.notify_waiters();
                }

                let client_t = client_a.clone();
                let cfg_t = config_a.clone();
                let log_t = logger_a.clone();
                let fail_t = failures_a.clone();
                let warn_t = warnings_a.clone();
                let notify_t = notify_a.clone();
                let closed_t = closed_a.clone();
                let fatal_t = fatal_cb.clone();

                tokio::spawn(async move {
                    let res = async {
                        if matches!(target_type.as_str(), "page" | "iframe" | "worker") {
                            client_t
                                .send(
                                    "Target.setAutoAttach",
                                    Some(json!({
                                        "autoAttach": true,
                                        "waitForDebuggerOnStart": true,
                                        "flatten": true,
                                        "filter": fingerprint_target_filter(),
                                    })),
                                    Some(&sid),
                                    5000,
                                )
                                .await?;
                        }
                        apply_fingerprint_to_target(
                            &client_t,
                            &sid,
                            &target_type,
                            &target_url,
                            &cfg_t,
                            view_scale_a,
                            &warn_t,
                        )
                        .await
                    }
                    .await;

                    let _ = client_t
                        .send("Runtime.runIfWaitingForDebugger", None, Some(&sid), 5000)
                        .await;

                    let err_opt = res.as_ref().err().cloned();
                    {
                        let mut guard = ready_cell.write().await;
                        *guard = Some(res);
                    }
                    target_notif.notify_waiters();
                    notify_t.notify_waiters();

                    if let Some(err) = err_opt {
                        log_t.warn(format!(
                            "Não foi possível aplicar fingerprint no target {target_type}: {}",
                            err.message
                        ));
                        let gone = vanished(&client_t, &closed_t, &target_id).await;
                        if let Ok(mut fm) = fail_t.lock() {
                            fm.insert(
                                target_id,
                                if gone {
                                    AppError::new(
                                        ErrorCode::Cancelled,
                                        "A aba fechou durante a preparação do fingerprint",
                                    )
                                } else {
                                    err.clone()
                                },
                            );
                            if fm.len() > 100 {
                                if let Some(first_key) = fm.keys().next().cloned() {
                                    fm.remove(&first_key);
                                }
                            }
                        }
                        notify_t.notify_waiters();
                        if !gone && !closed_t.load(Ordering::Acquire) {
                            fatal_t(err);
                        }
                    }
                });
            }
        });

        let targets_d = self.targets.clone();
        let notify_d = self.target_notify.clone();
        let closed_d = self.closed.clone();
        let h_detach = tokio::spawn(async move {
            while let Some(ev) = detached_rx.recv().await {
                if closed_d.load(Ordering::Acquire) {
                    break;
                }
                if let Some(sid) = ev.params.get("sessionId").and_then(|s| s.as_str()) {
                    if let Ok(mut map) = targets_d.lock() {
                        map.retain(|_, v| v.session_id != sid);
                    }
                    notify_d.notify_waiters();
                }
            }
        });

        if let Ok(mut tasks) = self.tasks.lock() {
            tasks.push(h_attach);
            tasks.push(h_detach);
        }
        Ok(())
    }

    pub fn stop(&self) {
        self.closed.store(true, Ordering::Release);
        self.target_notify.notify_waiters();
        if let Ok(mut tasks) = self.tasks.lock() {
            for h in tasks.drain(..) {
                h.abort();
            }
        }
    }

    pub fn warnings(&self) -> Vec<String> {
        self.warnings
            .lock()
            .map(|w| w.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub async fn ready(&self, target_id: &str) -> AppResult<String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(AppError::new(
                    ErrorCode::Cancelled,
                    "Preparação do fingerprint interrompida",
                ));
            }
            if let Ok(fm) = self.failures.lock() {
                if let Some(err) = fm.get(target_id) {
                    return Err(err.clone());
                }
            }
            let entry_opt = self
                .targets
                .lock()
                .ok()
                .and_then(|m| m.get(target_id).cloned());
            if let Some(entry) = entry_opt {
                loop {
                    let notified = entry.notify.notified();
                    {
                        let guard = entry.ready.read().await;
                        if let Some(ref res) = *guard {
                            res.clone()?;
                            return Ok(entry.session_id.clone());
                        }
                    }
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(AppError::new(
                            ErrorCode::FingerprintFailed,
                            "O navegador não preparou a aba a tempo",
                        ));
                    }
                    let _ = tokio::time::timeout(rem, notified).await;
                }
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(AppError::new(
                    ErrorCode::FingerprintFailed,
                    "O navegador não preparou a aba a tempo",
                ));
            }
            let notified = self.target_notify.notified();
            let _ = tokio::time::timeout(
                deadline.saturating_duration_since(now).min(Duration::from_millis(100)),
                notified,
            )
            .await;
        }
    }

    pub async fn create_page(&self) -> AppResult<String> {
        let created = self
            .client
            .send(
                "Target.createTarget",
                Some(json!({ "url": "about:blank" })),
                None,
                5000,
            )
            .await?;
        let target_id = created
            .get("targetId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AppError::new(ErrorCode::BrowserStartFailed, "Target sem ID"))?
            .to_string();
        self.ready(&target_id).await?;
        Ok(target_id)
    }

    pub async fn navigate(&self, target_id: &str, url: &str) -> AppResult<()> {
        let session_id = self.ready(target_id).await?;
        let client = self.client.clone();
        let logger = self.logger.clone();
        let url_owned = url.to_string();
        let handle = tokio::spawn(async move {
            client
                .send(
                    "Page.navigate",
                    Some(json!({ "url": url_owned })),
                    Some(&session_id),
                    NAVIGATION_REQUEST_MS,
                )
                .await
        });

        // Give the navigation command up to NAVIGATION_WAIT_MS to detect immediate invalid-URL errors.
        let mut handle = handle;
        tokio::select! {
            res = &mut handle => {
                match res {
                    Ok(Ok(val)) => {
                        if let Some(err_text) = val.get("errorText").and_then(|v| v.as_str()) {
                            if !err_text.is_empty() {
                                logger.warn(format!("Navegação inicial não terminou: {err_text}"));
                            }
                        }
                        Ok(())
                    }
                    Ok(Err(err)) => Err(err),
                    Err(join_err) => Err(AppError::internal(format!("Erro na tarefa de navegação: {join_err}"))),
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(NAVIGATION_WAIT_MS)) => {
                self.logger.debug("O site ainda não respondeu; o perfil abre com a aba carregando");
                tokio::spawn(async move {
                    if let Ok(Ok(val)) = handle.await {
                        if let Some(err_text) = val.get("errorText").and_then(|v| v.as_str()) {
                            if !err_text.is_empty() {
                                logger.warn(format!("Navegação inicial não terminou: {err_text}"));
                            }
                        }
                    }
                });
                Ok(())
            }
        }
    }

    pub async fn observe(&self) -> Vec<FingerprintObservation> {
        let entries: Vec<PreparedTarget> = self
            .targets
            .lock()
            .map(|m| {
                m.values()
                    .filter(|e| {
                        !e.url.starts_with("chrome-extension:")
                            && matches!(
                                e.target_type.as_str(),
                                "page" | "iframe" | "worker" | "shared_worker" | "service_worker"
                            )
                    })
                    .take(12)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let mut observations = Vec::new();
        for entry in entries {
            let ready_ok = {
                let guard = entry.ready.read().await;
                matches!(&*guard, Some(Ok(())))
            };
            if !ready_ok {
                continue;
            }
            let Ok(eval) = self
                .client
                .send(
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": OBSERVE_FINGERPRINT,
                        "returnByValue": true
                    })),
                    Some(&entry.session_id),
                    2000,
                )
                .await
            else {
                continue;
            };
            if eval.get("exceptionDetails").is_some() {
                continue;
            }
            let Some(val) = eval.pointer("/result/value") else {
                continue;
            };
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct RawObs {
                user_agent: String,
                platform: String,
                languages: Vec<String>,
                timezone: String,
                hardware_concurrency: u32,
                device_memory: Option<f64>,
                max_touch_points: Option<u32>,
                screen: Option<ScreenObservation>,
            }
            if let Ok(raw) = serde_json::from_value::<RawObs>(val.clone()) {
                observations.push(FingerprintObservation {
                    target_type: entry.target_type,
                    user_agent: raw.user_agent,
                    platform: raw.platform,
                    languages: raw.languages,
                    timezone: raw.timezone,
                    hardware_concurrency: raw.hardware_concurrency,
                    device_memory: raw.device_memory,
                    max_touch_points: raw.max_touch_points,
                    screen: raw.screen,
                });
            }
        }
        observations
    }
}

async fn vanished(client: &CdpClient, closed: &AtomicBool, target_id: &str) -> bool {
    let deadline = Instant::now() + Duration::from_millis(VANISH_WAIT_MS);
    loop {
        let alive = client
            .send(
                "Target.getTargetInfo",
                Some(json!({ "targetId": target_id })),
                None,
                2000,
            )
            .await
            .is_ok();
        if !alive {
            return true;
        }
        if closed.load(Ordering::Acquire) || Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub async fn apply_fingerprint_to_target(
    client: &CdpClient,
    session_id: &str,
    target_type: &str,
    target_url: &str,
    config: &FingerprintConfig,
    view_scale: Option<f64>,
    warnings: &Mutex<HashSet<String>>,
) -> AppResult<()> {
    if target_url.starts_with("chrome-extension:") {
        return Ok(());
    }
    let page = matches!(target_type, "page" | "iframe");
    let worker = matches!(target_type, "worker" | "shared_worker" | "service_worker");
    if !page && !worker {
        return Ok(());
    }

    let mut futs = Vec::new();
    futs.push(Box::pin(client.send(
        "Emulation.setTimezoneOverride",
        Some(json!({ "timezoneId": config.timezone.id })),
        Some(session_id),
        PREPARE_TIMEOUT_MS,
    )) as std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<Value>> + Send>>);

    if page {
        let locale = config
            .languages
            .list
            .first()
            .cloned()
            .unwrap_or_else(|| "en-US".to_string());
        let client_l = client;
        futs.push(Box::pin(async move {
            match client_l
                .send(
                    "Emulation.setLocaleOverride",
                    Some(json!({ "locale": locale })),
                    Some(session_id),
                    PREPARE_TIMEOUT_MS,
                )
                .await
            {
                Ok(v) => Ok(v),
                Err(err)
                    if err
                        .message
                        .to_ascii_lowercase()
                        .contains("locale override is already in effect") =>
                {
                    Ok(Value::Null)
                }
                Err(err) => Err(err),
            }
        }));

        if geo_permission(config) == "granted" {
            futs.push(Box::pin(client.send(
                "Emulation.setGeolocationOverride",
                Some(json!({
                    "latitude": config.geolocation.latitude,
                    "longitude": config.geolocation.longitude,
                    "accuracy": config.geolocation.accuracy,
                })),
                Some(session_id),
                PREPARE_TIMEOUT_MS,
            )));
        } else {
            futs.push(Box::pin(client.send(
                "Emulation.setGeolocationOverride",
                Some(json!({})),
                Some(session_id),
                PREPARE_TIMEOUT_MS,
            )));
        }
    }

    if config.mode == FingerprintMode::Emulated {
        let device = fingerprint_device(config.os, config.device.as_deref());
        let mut ua_params = json!({
            "userAgent": config.user_agent,
            "acceptLanguage": config.languages.list.join(","),
            "platform": config.navigator.platform,
        });
        if config.os != OsName::Ios {
            let form_factor = if config.ua_data.mobile {
                "Mobile"
            } else {
                "Desktop"
            };
            let mut meta = serde_json::to_value(&config.ua_data)?;
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("formFactors".to_string(), json!([form_factor]));
            }
            if let Some(obj) = ua_params.as_object_mut() {
                obj.insert("userAgentMetadata".to_string(), meta);
            }
        }
        // Set both Emulation.setUserAgentOverride and Network.setUserAgentOverride compatible call
        futs.push(Box::pin(client.send(
            "Emulation.setUserAgentOverride",
            Some(ua_params),
            Some(session_id),
            PREPARE_TIMEOUT_MS,
        )));

        futs.push(Box::pin(client.send(
            "Emulation.setHardwareConcurrencyOverride",
            Some(json!({ "hardwareConcurrency": config.navigator.hardware_concurrency })),
            Some(session_id),
            PREPARE_TIMEOUT_MS,
        )));

        if target_type == "page" {
            let metrics = if let Some(dev) = device {
                let mut obj = json!({
                    "width": dev.screen.width,
                    "height": dev.viewport_height,
                    "deviceScaleFactor": dev.screen.pixel_ratio,
                    "mobile": true,
                    "screenWidth": dev.screen.width,
                    "screenHeight": dev.screen.height,
                    "screenOrientation": { "type": "portraitPrimary", "angle": 0 }
                });
                if let Some(scale) = view_scale {
                    if scale < 1.0 {
                        if let Some(map) = obj.as_object_mut() {
                            map.insert("scale".to_string(), json!(scale));
                        }
                    }
                }
                obj
            } else {
                json!({
                    "width": 0,
                    "height": 0,
                    "deviceScaleFactor": config.screen.pixel_ratio,
                    "mobile": false,
                    "screenWidth": config.screen.width,
                    "screenHeight": config.screen.height,
                })
            };
            futs.push(Box::pin(client.send(
                "Emulation.setDeviceMetricsOverride",
                Some(metrics),
                Some(session_id),
                PREPARE_TIMEOUT_MS,
            )));
        }

        if device.is_some() && page {
            let is_page = target_type == "page";
            futs.push(Box::pin(async move {
                let r = client
                    .send(
                        "Emulation.setTouchEmulationEnabled",
                        Some(json!({ "enabled": true, "maxTouchPoints": 5 })),
                        Some(session_id),
                        PREPARE_TIMEOUT_MS,
                    )
                    .await;
                if r.is_err() && !is_page {
                    if let Ok(mut w) = warnings.lock() {
                        w.insert("iframeTouch".to_string());
                    }
                    return Ok(Value::Null);
                }
                r
            }));
            if is_page {
                futs.push(Box::pin(client.send(
                    "Emulation.setEmitTouchEventsForMouse",
                    Some(json!({ "enabled": true, "configuration": "mobile" })),
                    Some(session_id),
                    PREPARE_TIMEOUT_MS,
                )));
            }
        }

        if worker && device.is_some() {
            futs.push(Box::pin(client.send(
                "Runtime.evaluate",
                Some(json!({
                    "expression": worker_script(config),
                    "silent": true,
                })),
                Some(session_id),
                PREPARE_TIMEOUT_MS,
            )));
        }
    }

    if page {
        futs.push(Box::pin(client.send(
            "Page.enable",
            None,
            Some(session_id),
            PREPARE_TIMEOUT_MS,
        )));
        futs.push(Box::pin(client.send(
            "Page.addScriptToEvaluateOnNewDocument",
            Some(json!({
                "source": document_script(config),
                "runImmediately": true,
            })),
            Some(session_id),
            PREPARE_TIMEOUT_MS,
        )));
    }

    let joined = futures_util::future::join_all(futs);
    let results = if target_type == "service_worker" {
        let (_, res) = tokio::join!(
            client.send("Runtime.runIfWaitingForDebugger", None, Some(session_id), PREPARE_TIMEOUT_MS),
            joined
        );
        res
    } else {
        joined.await
    };

    if let Some(Err(err)) = results.into_iter().find(|r| r.is_err()) {
        if worker {
            if let Ok(mut w) = warnings.lock() {
                w.insert("workerCoverage".to_string());
            }
            return Ok(());
        }
        return Err(AppError::new(
            ErrorCode::FingerprintFailed,
            format!("Falha ao preparar {target_type}: {}", err.message),
        ));
    }

    Ok(())
}
