use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::net::TcpListener;

use crate::constants::FACET_EXTENSION_ID;
use crate::db::{BrowserCacheRepository, Database, SessionRepository};
use crate::error::ErrorCode;
use crate::logger::Logger;
use crate::models::browser::{BrowserCapabilitiesCacheEntry, BrowserSource};
use crate::models::common::{BrowserKind, OsName};
use crate::models::cookies::{
    BrowserCookie, CookieFormat, CookieParseError, CookieParseOutcome, CookieRejectReason,
    CookieSameSite, CookieSourceFormat,
};
use crate::models::extension::ExtensionSource;
use crate::models::fingerprint::{
    fingerprint_key, FingerprintCapabilities, FingerprintMode, FingerprintUsage, GeoMode,
    NoiseMode, ValueMode, WebrtcMode,
};
use crate::models::profile::{LaunchOptions, WindowSize};
use crate::models::proxy::ProxyGeo;
use crate::models::settings::AppSettings;
use crate::paths::AppPaths;

use super::cdp::{parse_devtools_active_port, wait_for_devtools_port};
use super::cookies::{parse_cookies, serialize_cookies, validate_cookie};
use super::data::{
    accept_languages_from, build_ua_brands, create_default_fingerprint, languages_for_country,
    DefaultFingerprintOptions,
};
use super::extensions::{
    extension_id_from_key_base64, is_crx, parse_crx, unpack_zip, ExtensionInstaller,
    ExtensionStore, InstallRequest, UnpackLimits, WebStoreClient,
};
use super::fingerprint::{
    canonical_fingerprint, generate_fingerprint, probe_browser_info, resolve_fingerprint,
    HostLocale,
};
use super::fingerprint_scripts::{document_script, worker_script};
use super::identity::{
    badge_ico, badge_png, IDENTITY_EXTENSION_ID, IDENTITY_EXTENSION_KEY,
};
use super::launcher::{build_ungoogled_launch_args, UNGOOGLED_NOISE_FLAGS};
use super::preferences::{
    clear_native_session, pin_extensions, prepare_preferences, PreferenceOptions, WebrtcPolicy,
};
use super::process::{
    assert_directory_idle, parse_singleton_lock_pid, process_uses_directory, ProcessIdentity,
};
use super::updater::{
    parse_sha256_digest, resolve_executable, select_release_asset, BrowserUpdater,
    GithubRelease, GithubReleaseAsset, TargetPlatform,
};

// ============================================================================
// 1. SQLite capability cache avoids re-spawning browser probe
// ============================================================================

#[tokio::test]
async fn probe_uses_sqlite_cache_when_size_and_mtime_match() {
    let tmp = TempDir::new().unwrap();
    let fake_exe = tmp.path().join("ungoogled-chrome");
    fs::write(&fake_exe, b"not-an-executable-binary").unwrap();
    let canonical = fs::canonicalize(&fake_exe).unwrap();
    let meta = fs::metadata(&canonical).unwrap();
    let mtime_ms = meta
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;

    let (db, _) = Database::open_in_memory().unwrap();
    let cache = BrowserCacheRepository::new(db);

    let (brands, full) = build_ua_brands(158, Some("158.0.0.0"), None);
    let cached_caps = FingerprintCapabilities {
        engine_major: 158,
        product: "Chrome/158.0.0.0".to_string(),
        host_os: OsName::Linux,
        native_user_agent: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36".to_string(),
        browser: Some(BrowserKind::Ungoogled),
        brands: Some(brands),
        full_version_list: Some(full),
        ua_suffix: Some(String::new()),
        native_noise: Some(true),
    };

    cache
        .upsert(&BrowserCapabilitiesCacheEntry {
            executable_path: canonical.to_string_lossy().into_owned(),
            file_size: meta.len() as i64,
            mtime_ms,
            capabilities_json: serde_json::to_string(&cached_caps).unwrap(),
            updated_at: 1_700_000_000_000,
        })
        .unwrap();

    // If cache was NOT hit, spawning `fake_exe` would fail immediately!
    let info = probe_browser_info(
        &fake_exe,
        BrowserSource::Bundled,
        &tmp.path().join("profiles"),
        &tmp.path().join("probe"),
        Some(&cache),
        &Logger::silent(),
    )
    .await
    .expect("cache hit should avoid spawning fake binary");

    assert!(info.available);
    assert_eq!(info.kind, BrowserKind::Ungoogled);
    assert_eq!(info.product.as_deref(), Some("Chrome/158.0.0.0"));
    assert_eq!(
        info.fingerprint_capabilities.as_ref().map(|c| c.engine_major),
        Some(158)
    );
}

// ============================================================================
// 2. O(1) SingletonLock / process detection
// ============================================================================

#[test]
fn singleton_lock_pid_parsing_and_process_dir_matching() {
    assert_eq!(
        parse_singleton_lock_pid(Path::new("workstation-4219")),
        Some(4219)
    );
    assert_eq!(
        parse_singleton_lock_pid(Path::new("my-host-name-98765")),
        Some(98765)
    );
    assert_eq!(parse_singleton_lock_pid(Path::new("invalid-0")), None);
    assert_eq!(parse_singleton_lock_pid(Path::new("nohyphen")), None);

    let dir = TempDir::new().unwrap();
    let main_proc = ProcessIdentity {
        pid: 123,
        started_at: "999".to_string(),
        executable_path: "/opt/chrome".to_string(),
        args: vec![
            "/opt/chrome".to_string(),
            format!("--user-data-dir={}", dir.path().display()),
        ],
    };
    assert!(process_uses_directory(&main_proc, dir.path()));

    let renderer_proc = ProcessIdentity {
        pid: 124,
        started_at: "1000".to_string(),
        executable_path: "/opt/chrome".to_string(),
        args: vec![
            "/opt/chrome".to_string(),
            format!("--user-data-dir={}", dir.path().display()),
            "--type=renderer".to_string(),
        ],
    };
    assert!(!process_uses_directory(&renderer_proc, dir.path()));
}

#[cfg(unix)]
#[tokio::test]
async fn singleton_lock_fast_path_detects_stale_and_idle_directories() {
    let tmp = TempDir::new().unwrap();
    let lock = tmp.path().join("SingletonLock");
    // Dead PID unlikely to exist
    std::os::unix::fs::symlink("localhost-99999999", &lock).unwrap();
    assert!(assert_directory_idle(tmp.path()).await.is_ok());
}

// ============================================================================
// 3. Cookies Netscape & JSON parse / validation / serialization
// ============================================================================

#[test]
fn parse_and_validate_netscape_and_json_cookies() {
    let now_ms = 1_700_000_000_000i64;
    let future_exp = 1_900_000_000i64;
    let netscape = format!(
        "# Netscape HTTP Cookie File\n\
         #HttpOnly_.example.com\tTRUE\t/\tTRUE\t{future_exp}\tsid\tabc123\n\
         api.example.com\tFALSE\t/v1\tFALSE\t0\tprefs\tdark\n\
         .expired.com\tTRUE\t/\tFALSE\t1000\told\tx\n"
    );

    let out = parse_cookies(&netscape, now_ms);
    match out {
        CookieParseOutcome::Ok {
            ok,
            format,
            cookies,
            rejected,
            expired,
            duplicates,
        } => {
            assert!(ok);
            assert_eq!(format, CookieSourceFormat::Netscape);
            assert_eq!(cookies.len(), 2);
            assert!(rejected.is_empty());
            assert_eq!(expired, 1);
            assert_eq!(duplicates, 0);
            assert!(cookies[0].http_only);
            assert_eq!(cookies[0].domain, ".example.com");
            assert_eq!(cookies[1].expires, None);
        }
        other => panic!("Expected Ok, got {other:?}"),
    }

    let edit_this = json!([
        {
            "domain": "example.com",
            "hostOnly": false,
            "httpOnly": true,
            "name": "__Host-id",
            "path": "/",
            "sameSite": "no_restriction",
            "secure": true,
            "session": false,
            "expirationDate": future_exp,
            "storeId": "0",
            "value": "v1"
        },
        {
            "domain": "app.example.com",
            "hostOnly": true,
            "httpOnly": false,
            "name": "__Host-ok",
            "path": "/",
            "sameSite": "lax",
            "secure": true,
            "session": true,
            "value": "v2"
        }
    ]);
    let json_out = parse_cookies(&edit_this.to_string(), now_ms);
    match json_out {
        CookieParseOutcome::Ok {
            format,
            cookies,
            rejected,
            ..
        } => {
            assert_eq!(format, CookieSourceFormat::EditThisCookie);
            assert_eq!(cookies.len(), 1);
            assert_eq!(cookies[0].name, "__Host-ok");
            assert_eq!(rejected.len(), 1);
            assert_eq!(rejected[0].reason, CookieRejectReason::HostPrefix);
        }
        other => panic!("Expected Ok, got {other:?}"),
    }

    // Playwright format
    let pw = json!({
        "cookies": [{
            "name": "pw",
            "value": "val",
            "domain": ".site.org",
            "path": "/",
            "expires": future_exp,
            "httpOnly": false,
            "secure": true,
            "sameSite": "None"
        }],
        "origins": []
    });
    match parse_cookies(&pw.to_string(), now_ms) {
        CookieParseOutcome::Ok {
            format, cookies, ..
        } => {
            assert_eq!(format, CookieSourceFormat::Playwright);
            assert_eq!(cookies.len(), 1);
            assert_eq!(cookies[0].same_site, Some(CookieSameSite::None));
        }
        other => panic!("Expected Ok, got {other:?}"),
    }

    // Roundtrip serialize
    let round = vec![BrowserCookie {
        name: "tok".to_string(),
        value: "xyz".to_string(),
        domain: ".example.com".to_string(),
        path: "/".to_string(),
        expires: Some(future_exp as f64),
        http_only: true,
        secure: true,
        same_site: Some(CookieSameSite::Strict),
        partition_key: None,
    }];
    let net_txt = serialize_cookies(&round, CookieFormat::Netscape);
    assert!(net_txt.contains("#HttpOnly_.example.com\tTRUE\t/\tTRUE"));
    let json_txt = serialize_cookies(&round, CookieFormat::Json);
    assert!(json_txt.contains("\"expirationDate\""));

    // Invalid JSON error
    assert!(matches!(
        parse_cookies("{bad json", now_ms),
        CookieParseOutcome::Err {
            error: CookieParseError::InvalidJson,
            ..
        }
    ));

    // Secure prefix check
    assert_eq!(
        validate_cookie(&BrowserCookie {
            name: "__Secure-a".to_string(),
            value: "1".to_string(),
            domain: "example.com".to_string(),
            path: "/".to_string(),
            expires: None,
            http_only: false,
            secure: false,
            same_site: None,
            partition_key: None,
        }),
        Some(CookieRejectReason::SecurePrefix)
    );
}

// ============================================================================
// 4. Extension ID derivation, CRX3 & ZIP unpacking
// ============================================================================

fn build_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, data) in entries {
            writer.start_file(*name, opts).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
    }
    cursor.into_inner()
}

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn encode_proto_bytes(field: u64, data: &[u8], out: &mut Vec<u8>) {
    encode_varint((field << 3) | 2, out);
    encode_varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

#[test]
fn extension_id_derivation_zip_slip_and_crx3_handling() {
    // Verify deterministic derivation of built-in Identity extension ID
    let derived_identity = extension_id_from_key_base64(IDENTITY_EXTENSION_KEY).unwrap();
    assert_eq!(derived_identity, IDENTITY_EXTENSION_ID);

    // Check real bundled resources/facet-extension manifest key derives FACET_EXTENSION_ID!
    let builtin_manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../resources/facet-extension/manifest.json");
    if builtin_manifest.is_file() {
        let raw: Value =
            serde_json::from_str(&fs::read_to_string(&builtin_manifest).unwrap()).unwrap();
        let key = raw.get("key").and_then(|v| v.as_str()).unwrap();
        assert_eq!(extension_id_from_key_base64(key).unwrap(), FACET_EXTENSION_ID);
    }

    // ZIP install + stable ID generation
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(ExtensionStore::new(tmp.path().join("ext"), Logger::silent()).unwrap());
    let installer = ExtensionInstaller::new(store.clone(), WebStoreClient::new(None));

    let manifest_json = json!({
        "manifest_version": 3,
        "name": "Test Ext",
        "version": "1.2.3",
        "permissions": ["storage"],
        "background": { "service_worker": "bg.js" }
    })
    .to_string();
    let zip_bytes = build_zip_bytes(&[
        ("manifest.json", manifest_json.as_bytes()),
        ("bg.js", b"console.log('ok');"),
    ]);

    let pkg = installer
        .from_buffer(&zip_bytes, ExtensionSource::Zip, &InstallRequest::default())
        .unwrap();
    assert_eq!(pkg.name, "Test Ext");
    assert_eq!(pkg.version, "1.2.3");
    assert_eq!(
        extension_id_from_key_base64(&pkg.public_key).unwrap(),
        pkg.id
    );
    let installed_dir = store.directory(&pkg.id, &pkg.dir_name).unwrap();
    assert!(installed_dir.join("manifest.json").is_file());
    // Unique service worker copy created
    let sw_name = format!("bg.facet-{}.js", pkg.dir_name);
    assert!(installed_dir.join(sw_name).is_file());

    // Zip-slip rejection
    let evil_zip = build_zip_bytes(&[("../evil.txt", b"pwn")]);
    let unpack_dir = tmp.path().join("evil-unpack");
    fs::create_dir_all(&unpack_dir).unwrap();
    let err = unpack_zip(
        &evil_zip,
        &unpack_dir,
        &UnpackLimits {
            max_entries: 100,
            max_total_bytes: 1024 * 1024,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::ExtensionInvalid);

    // Tampered CRX3 signature rejection
    let key_der = B64.decode(IDENTITY_EXTENSION_KEY).unwrap();
    let crx_id = &Sha256::digest(&key_der)[..16];
    let mut signed_header = Vec::new();
    encode_proto_bytes(1, crx_id, &mut signed_header);

    let mut proof = Vec::new();
    encode_proto_bytes(1, &key_der, &mut proof);
    encode_proto_bytes(2, &[0x11u8; 256], &mut proof); // bogus signature

    let mut header = Vec::new();
    encode_proto_bytes(2, &proof, &mut header);
    encode_proto_bytes(10000, &signed_header, &mut header);

    let mut crx3 = Vec::new();
    crx3.extend_from_slice(b"Cr24");
    crx3.extend_from_slice(&3u32.to_le_bytes());
    crx3.extend_from_slice(&(header.len() as u32).to_le_bytes());
    crx3.extend_from_slice(&header);
    crx3.extend_from_slice(&zip_bytes);

    assert!(is_crx(&crx3));
    let crx_err = parse_crx(&crx3).unwrap_err();
    assert_eq!(crx_err.code, ErrorCode::ExtensionInvalid);
}

// ============================================================================
// 5. Ungoogled preferences (cookie_controls_mode, pin_extensions, clear_native_session)
// ============================================================================

#[test]
fn ungoogled_preferences_and_clear_native_session() {
    let tmp = TempDir::new().unwrap();
    let profile_dir = tmp.path().join("profile-1");
    let logger = Logger::silent();

    prepare_preferences(
        &profile_dir,
        &["pt-BR".to_string(), "pt".to_string()],
        &logger,
        &PreferenceOptions {
            webrtc_policy: Some(WebrtcPolicy::DisableNonProxiedUdp),
            block_geolocation: Some(true),
            identity_extension_id: Some(IDENTITY_EXTENSION_ID.to_string()),
            facet_extension: true,
            pdf_viewer: Some(false),
        },
    )
    .unwrap();

    let local_state: Value =
        serde_json::from_str(&fs::read_to_string(profile_dir.join("Local State")).unwrap())
            .unwrap();
    assert_eq!(local_state["background_mode"]["enabled"], json!(false));

    let prefs_path = profile_dir.join("Default").join("Preferences");
    let prefs: Value = serde_json::from_str(&fs::read_to_string(&prefs_path).unwrap()).unwrap();
    assert_eq!(prefs["browser"]["check_default_browser"], json!(false));
    assert_eq!(prefs["bookmark_bar"]["show_tab_groups"], json!(false));
    assert_eq!(prefs["intl"]["accept_languages"], json!("pt-BR,pt"));
    assert_eq!(
        prefs["webrtc"]["ip_handling_policy"],
        json!("disable_non_proxied_udp")
    );
    assert_eq!(prefs["profile"]["cookie_controls_mode"], json!(2));
    assert_eq!(
        prefs["profile"]["default_content_setting_values"]["geolocation"],
        json!(2)
    );
    assert_eq!(prefs["plugins"]["always_open_pdf_externally"], json!(true));
    assert_eq!(
        prefs["extensions"]["pinned_extensions"],
        json!([IDENTITY_EXTENSION_ID, FACET_EXTENSION_ID])
    );

    // User-pinned extension stays after managed pins; user cookie_controls_mode is preserved
    let mut map = prefs.as_object().unwrap().clone();
    map.get_mut("profile")
        .and_then(|v| v.as_object_mut())
        .unwrap()
        .insert("cookie_controls_mode".to_string(), json!(1));
    pin_extensions(
        &mut map,
        &[IDENTITY_EXTENSION_ID.to_string()],
        &[FACET_EXTENSION_ID.to_string()],
    );
    assert_eq!(
        map["extensions"]["pinned_extensions"],
        json!([IDENTITY_EXTENSION_ID])
    );
    fs::write(&prefs_path, serde_json::to_string(&map).unwrap()).unwrap();
    prepare_preferences(
        &profile_dir,
        &["en-US".to_string()],
        &logger,
        &PreferenceOptions {
            pdf_viewer: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    let prefs_after: Value =
        serde_json::from_str(&fs::read_to_string(&prefs_path).unwrap()).unwrap();
    assert_eq!(prefs_after["profile"]["cookie_controls_mode"], json!(1));
    assert_eq!(
        prefs_after["plugins"]["always_open_pdf_externally"],
        json!(false)
    );

    // clear_native_session removes regular files but preserves symlinks untouched
    let default_dir = profile_dir.join("Default");
    let sessions_dir = default_dir.join("Sessions");
    fs::create_dir_all(&sessions_dir).unwrap();
    fs::write(sessions_dir.join("Session_123"), b"data").unwrap();
    fs::write(default_dir.join("Current Tabs"), b"tabs").unwrap();
    let outside_target = tmp.path().join("do-not-delete.txt");
    fs::write(&outside_target, b"keep").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_target, sessions_dir.join("SymlinkEntry")).unwrap();

    clear_native_session(&profile_dir).unwrap();
    assert!(!sessions_dir.join("Session_123").exists());
    assert!(!default_dir.join("Current Tabs").exists());
    assert!(outside_target.exists());
}

// ============================================================================
// 6. Fingerprint generator / resolver (mobile, desktop, geo-sync)
// ============================================================================

#[test]
fn fingerprint_generator_and_resolver_mobile_desktop_and_geosync() {
    let caps = super::fingerprint::preview_capabilities(Some(158));
    // Ungoogled Chromium has no extra brand: only GREASE + Chromium (2 brands)
    let (brands, _) = build_ua_brands(158, None, None);
    assert_eq!(brands.len(), 2);
    assert!(brands.iter().any(|b| b.brand == "Chromium"));

    let mut usage = FingerprintUsage::default();
    let d1 = generate_fingerprint(OsName::Windows, &caps, None, None, Some(&usage)).unwrap();
    assert_eq!(d1.mode, FingerprintMode::Emulated);
    assert_eq!(d1.os, OsName::Windows);
    assert!(d1.device.is_none());
    assert!(d1.user_agent.contains("Windows NT 10.0"));
    super::fingerprint::track_fingerprint(&mut usage, &d1);

    let d2 =
        generate_fingerprint(OsName::Windows, &caps, Some(&d1), None, Some(&usage)).unwrap();
    assert_ne!(fingerprint_key(&d1), fingerprint_key(&d2));

    // Mobile Android generation & scripts
    let android = generate_fingerprint(OsName::Android, &caps, None, None, None).unwrap();
    assert_eq!(android.mode, FingerprintMode::Emulated);
    assert_eq!(android.navigator.max_touch_points, 5);
    assert!(android.device.is_some());
    assert!(android.ua_data.mobile);
    let doc_js = document_script(&android);
    assert!(doc_js.contains("WebGLRenderingContext"));
    let wrk_js = worker_script(&android);
    assert!(wrk_js.contains("WorkerNavigator"));

    // Mobile iOS omits userAgentData / deviceMemory / chrome in document_script
    let ios = generate_fingerprint(OsName::Ios, &caps, None, None, None).unwrap();
    assert_eq!(ios.navigator.device_memory, None);
    assert!(ios.user_agent.contains("iPhone"));
    let ios_js = document_script(&ios);
    assert!(ios_js.contains("Apple Computer, Inc."));

    // Geo-sync with ProxyGeo
    let host = HostLocale {
        timezone: "UTC".to_string(),
        languages: vec!["en-US".to_string(), "en".to_string()],
    };
    let mut cfg = create_default_fingerprint(DefaultFingerprintOptions {
        mode: Some(FingerprintMode::Emulated),
        os: OsName::Linux,
        engine_major: 158,
        timezone: "UTC",
        languages: None,
        screen: None,
        hardware_concurrency: None,
        device: None,
        capabilities: Some(&caps),
    });
    cfg.timezone.mode = ValueMode::Auto;
    cfg.languages.mode = ValueMode::Auto;
    cfg.geolocation.mode = GeoMode::Auto;
    cfg.webrtc.mode = WebrtcMode::ProxyOnly;
    cfg.noise.canvas = NoiseMode::Brave;
    cfg.noise.webgl = NoiseMode::Brave;
    cfg.noise.audio = NoiseMode::Brave;

    let br_proxy = ProxyGeo {
        country_code: Some("BR".to_string()),
        country_name: Some("Brazil".to_string()),
        region: None,
        city: Some("São Paulo".to_string()),
        timezone: Some("America/Sao_Paulo".to_string()),
        latitude: Some(-23.5505),
        longitude: Some(-46.6333),
    };
    let snap = resolve_fingerprint(&cfg, &caps, Some(&br_proxy), &host, 1000).unwrap();
    assert_eq!(snap.effective.timezone.id, "America/Sao_Paulo");
    assert_eq!(
        snap.effective.languages.list,
        vec!["pt-BR", "pt", "en-US", "en"]
    );
    assert_eq!(snap.effective.geolocation.latitude, Some(-23.5505));

    // Missing geo on proxy triggers FingerprintGeoRequired
    let empty_proxy = ProxyGeo::default();
    let geo_err = resolve_fingerprint(&cfg, &caps, Some(&empty_proxy), &host, 1000).unwrap_err();
    assert_eq!(geo_err.code, ErrorCode::FingerprintGeoRequired);

    // Language helpers
    assert_eq!(
        languages_for_country(Some("IN")),
        Some(vec!["en-IN".to_string(), "en".to_string()])
    );
    assert_eq!(
        accept_languages_from(&["pt_BR", "en_US"]),
        vec![
            "pt-BR".to_string(),
            "pt".to_string(),
            "en-US".to_string(),
            "en".to_string()
        ]
    );

    // Canonical fingerprint validates
    assert!(canonical_fingerprint(&cfg, &caps).is_ok());
}

// ============================================================================
// 7. Ungoogled Chromium Updater with mock HTTP server (SHA-256 check + extraction)
// ============================================================================

fn build_tar_xz_archive(exe_name: &str, exe_content: &[u8]) -> Vec<u8> {
    let mut tar_buf = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_buf);
        let mut header = tar::Header::new_gnu();
        header.set_size(exe_content.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(
                &mut header,
                format!("ungoogled-chromium_158.0.0.0-1_x86_64_linux/{exe_name}"),
                exe_content,
            )
            .unwrap();
        builder.finish().unwrap();
    }
    let mut xz_buf = Vec::new();
    {
        let mut encoder = xz2::write::XzEncoder::new(&mut xz_buf, 1);
        encoder.write_all(&tar_buf).unwrap();
        encoder.finish().unwrap();
    }
    xz_buf
}

#[tokio::test]
async fn updater_rejects_invalid_sha256_and_installs_valid_archive() {
    let tmp = TempDir::new().unwrap();
    let paths = AppPaths::from_user_data(tmp.path());
    paths.ensure_all_dirs().unwrap();
    let (db, _) = Database::open_in_memory().unwrap();
    let sessions = Arc::new(SessionRepository::new(db));

    let payload = Arc::new(build_tar_xz_archive("chrome", b"#!/bin/sh\necho ok\n"));
    let real_sha = hex::encode(Sha256::digest(&*payload));
    let bad_sha = "0".repeat(64);

    let use_bad_sha = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let use_bad_sha_handler = use_bad_sha.clone();
    let payload_handler = payload.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}");

    let app = Router::new()
        .route(
            "/repos/ungoogled-software/ungoogled-chromium-portablelinux/releases/latest",
            get(move || {
                let bad = use_bad_sha_handler.load(std::sync::atomic::Ordering::Acquire);
                let digest = if bad { bad_sha.clone() } else { real_sha.clone() };
                let url = format!("http://127.0.0.1:{port}/download/ungoogled.tar.xz");
                async move {
                    axum::Json(json!({
                        "tag_name": "158.0.0.0-1.1",
                        "assets": [{
                            "name": "ungoogled-chromium_158.0.0.0-1.1-x86_64_linux.tar.xz",
                            "browser_download_url": url,
                            "size": 1024,
                            "digest": format!("sha256:{digest}")
                        }]
                    }))
                }
            }),
        )
        .route(
            "/download/ungoogled.tar.xz",
            get(move || {
                let bytes = payload_handler.clone();
                async move {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/octet-stream")
                        .body(Body::from((*bytes).clone()))
                        .unwrap()
                }
            }),
        );

    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let updater = BrowserUpdater::with_api_base(
        paths.clone(),
        sessions,
        Logger::silent(),
        true,
        Vec::new(),
        base_url,
    );

    // 1. Invalid SHA-256 MUST fail and MUST NOT extract!
    let err = updater
        .install_latest(TargetPlatform::LinuxX64)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::BrowserNotFound);
    assert!(
        err.message.contains("SHA-256"),
        "unexpected error: {:?}",
        err
    );
    assert!(!paths
        .browsers_dir
        .join("ungoogled-chromium")
        .join("158.0.0.0-1.1")
        .exists());

    // 2. Valid SHA-256 succeeds, extracts with 0755 permissions, writes facet-browser.json & current.json
    use_bad_sha.store(false, std::sync::atomic::Ordering::Release);
    let resolved = updater
        .install_latest(TargetPlatform::LinuxX64)
        .await
        .expect("valid sha256 should install cleanly");
    assert!(resolved.executable_path.is_file());
    assert_eq!(resolved.managed_version.as_deref(), Some("158.0.0.0-1.1"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&resolved.executable_path)
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "chrome binary must be executable");
    }

    let version_dir = resolved.executable_path.parent().unwrap();
    assert!(version_dir.join("facet-browser.json").is_file());
    assert!(paths
        .browsers_dir
        .join("ungoogled-chromium")
        .join("current.json")
        .is_file());

    // 3. Resolution picks up managed version when settings manual path is empty
    let settings = AppSettings::default();
    let found = resolve_executable(&paths, &settings, &[]);
    assert_eq!(
        found.as_ref().map(|r| &r.executable_path),
        Some(&resolved.executable_path)
    );

    server_handle.abort();
}

#[test]
fn updater_platform_asset_matching_and_digest_validation() {
    let win_release = GithubRelease {
        tag_name: "158.0.0.0-1.1".to_string(),
        assets: vec![
            GithubReleaseAsset {
                name: "ungoogled-chromium_158.0.0.0-1.1_windows_x64.zip".to_string(),
                browser_download_url: "https://example.com/win64.zip".to_string(),
                size: 100,
                digest: Some(format!("sha256:{}", "a".repeat(64))),
            },
            GithubReleaseAsset {
                name: "ungoogled-chromium_158.0.0.0-1.1_windows_arm64.zip".to_string(),
                browser_download_url: "https://example.com/winarm.zip".to_string(),
                size: 100,
                digest: None,
            },
        ],
    };
    let picked = select_release_asset(&win_release, TargetPlatform::WindowsX64).unwrap();
    assert!(picked.name.ends_with("_windows_x64.zip"));
    assert!(parse_sha256_digest(picked.digest.as_deref()).is_ok());
    assert!(parse_sha256_digest(None).is_err());
    assert!(parse_sha256_digest(Some("md5:1234")).is_err());
}

// ============================================================================
// 8. Additional unit tests: DevToolsActivePort watcher, Identity icons, Launch args
// ============================================================================

#[tokio::test]
async fn devtools_active_port_notify_watcher_and_parser() {
    assert_eq!(
        parse_devtools_active_port("9222\n/devtools/browser/abc-123\n"),
        Some((9222, "/devtools/browser/abc-123".to_string()))
    );
    assert_eq!(parse_devtools_active_port("0\n/devtools/browser/abc\n"), None);

    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().to_path_buf();
    let dir_writer = dir.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = fs::write(
            dir_writer.join("DevToolsActivePort"),
            "41234\n/devtools/browser/1111-2222-3333\n",
        );
    });

    let (port, path) = wait_for_devtools_port(&dir, Duration::from_secs(3))
        .await
        .expect("notify watcher should detect DevToolsActivePort");
    assert_eq!(port, 41234);
    assert_eq!(path, "/devtools/browser/1111-2222-3333");
}

#[test]
fn identity_png_ico_and_launch_args() {
    let png = badge_png(32, "01").unwrap();
    assert_eq!(&png[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);

    let ico = badge_ico("01", &[16, 32]).unwrap();
    assert_eq!(&ico[..6], &[0, 0, 1, 0, 2, 0]);

    let caps = super::fingerprint::preview_capabilities(Some(158));
    let fp = create_default_fingerprint(DefaultFingerprintOptions {
        mode: Some(FingerprintMode::Emulated),
        os: OsName::Windows,
        engine_major: 158,
        timezone: "UTC",
        languages: Some(vec!["en-US".to_string()]),
        screen: None,
        hardware_concurrency: None,
        device: None,
        capabilities: Some(&caps),
    });

    let args = build_ungoogled_launch_args(
        Path::new("/tmp/prof1"),
        7,
        &fp,
        &WindowSize {
            width: 1280,
            height: 800,
        },
        Some(19000),
        &["/tmp/ext1".to_string()],
        &[
            "--user-data-dir=/evil".to_string(),
            "--mute-audio".to_string(),
        ],
    );
    assert!(args.contains(&"--disable-blink-features=AutomationControlled".to_string()));
    assert!(args.contains(&"--test-type".to_string()));
    assert!(args.contains(&"--restore-last-session".to_string()));
    assert!(args.contains(&"--proxy-server=http://127.0.0.1:19000".to_string()));
    assert!(args.contains(&"--proxy-bypass-list=<-loopback>".to_string()));
    assert!(args.contains(&"--load-extension=/tmp/ext1".to_string()));
    assert!(args.contains(&"--mute-audio".to_string()));
    assert!(!args.contains(&"--user-data-dir=/evil".to_string()));
    for flag in UNGOOGLED_NOISE_FLAGS {
        assert!(args.contains(&(*flag).to_string()));
    }
    let _ = LaunchOptions::default();
}

#[test]
fn resolve_executable_picks_latest_legacy_browser_dir_when_current_json_missing() {
    let dir = TempDir::new().unwrap();
    let paths = AppPaths::from_user_data(dir.path());
    paths.ensure_all_dirs().unwrap();

    let exe_name = if cfg!(target_os = "windows") {
        "chrome.exe"
    } else {
        "chrome"
    };
    let old_ver = paths.user_data.join("browser").join("156.0.0.1-1");
    let new_ver = paths.user_data.join("browser").join("158.0.8127.107-1");
    fs::create_dir_all(&old_ver).unwrap();
    fs::create_dir_all(&new_ver).unwrap();
    fs::write(old_ver.join(exe_name), b"old").unwrap();
    fs::write(new_ver.join(exe_name), b"new").unwrap();

    let prev = std::env::var_os("FACET_TEST_BUNDLED_BROWSER");
    std::env::remove_var("FACET_TEST_BUNDLED_BROWSER");
    let resolved = resolve_executable(&paths, &AppSettings::default(), &[]);
    if let Some(val) = prev {
        std::env::set_var("FACET_TEST_BUNDLED_BROWSER", val);
    }

    let resolved = resolved.expect("should resolve legacy browser dir");
    assert_eq!(resolved.executable_path, new_ver.join(exe_name));
    assert_eq!(
        resolved.managed_version.as_deref(),
        Some("158.0.8127.107-1")
    );
}
