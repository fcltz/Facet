use chrono::Local;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use tempfile::TempDir;

use facet_core::constants::{APP_DATA_DIRECTORY, DEFAULT_COLOR};
use facet_core::db::extensions::{ExtensionConfigOutcome, ExtensionConfigWrite, ExtensionPackage};
use facet_core::db::migrations::apply_migrations;
use facet_core::db::profiles::ProfileDbPatch;
use facet_core::db::proxies::{NewProxy, ProxyEndpoint, ProxyRepoPatch};
use facet_core::db::secret_settings::SecretSettingKey;
use facet_core::db::{Database, Repositories};
use facet_core::error::{AppError, ErrorCode, IpcResult};
use facet_core::logger::{LogLevel, Logger, LoggerOptions};
use facet_core::models::browser::BrowserCapabilitiesCacheEntry;
use facet_core::models::cloud::CloudProfileRecord;
use facet_core::models::common::{BrowserKind, Language, OsName, Theme};
use facet_core::models::cookies::{BrowserCookie, CookiePartitionKey, CookieSameSite};
use facet_core::models::extension::{
    ExtensionConfigMode, ExtensionSource, ExtensionStorageArea,
};
use facet_core::models::fingerprint::{
    fingerprint_key, FingerprintConfig, FingerprintMode, FingerprintSnapshot, GeoMode,
    GeolocationConfig, LanguagesConfig, NavigatorConfig, NoiseConfig, NoiseMode, ScreenConfig,
    TimezoneConfig, UaBrand, UaDataConfig, ValueMode, WebrtcConfig, WebrtcMode,
};
use facet_core::models::group_tag::{Group, GroupPatch, Tag, TagPatch};
use facet_core::models::profile::{
    LaunchOptions, NewProfile, ProfileScope, ProfileSession, SessionPhase,
};
use facet_core::models::proxy::{ProxyCheckOutcome, ProxyCheckStatus, ProxyType};
use facet_core::models::settings::{AppSettings, SettingsPatch};
use facet_core::paths::AppPaths;
use facet_core::secrets::{default_secret_box, SecretBox, TestSecretBox};

fn sample_fingerprint(mode: FingerprintMode) -> FingerprintConfig {
    FingerprintConfig {
        version: 2,
        mode,
        os: OsName::Windows,
        engine_major: 158,
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36".to_string(),
        ua_data: UaDataConfig {
            brands: vec![UaBrand {
                brand: "Chromium".to_string(),
                version: "158".to_string(),
            }],
            full_version_list: vec![UaBrand {
                brand: "Chromium".to_string(),
                version: "158.0.0.0".to_string(),
            }],
            platform: "Windows".to_string(),
            platform_version: "10.0.0".to_string(),
            architecture: "x86".to_string(),
            bitness: "64".to_string(),
            model: String::new(),
            mobile: false,
            wow64: false,
        },
        navigator: NavigatorConfig {
            platform: "Win32".to_string(),
            hardware_concurrency: 8,
            device_memory: Some(8.0),
            max_touch_points: 0,
        },
        screen: ScreenConfig {
            width: 1920,
            height: 1080,
            avail_width: 1920,
            avail_height: 1032,
            color_depth: 24,
            pixel_ratio: 1.0,
        },
        device: None,
        languages: LanguagesConfig {
            mode: ValueMode::Auto,
            list: vec!["en-US".to_string(), "en".to_string()],
        },
        timezone: TimezoneConfig {
            mode: ValueMode::Auto,
            id: "America/Sao_Paulo".to_string(),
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

fn sha256_hex(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    hex::encode(h.finalize())
}

#[test]
fn migrations_apply_cleanly_on_empty_database() {
    let (db, broken) = Database::open_in_memory().expect("open in-memory db");
    assert_eq!(broken, 0);

    db.with_conn(|conn| {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM \"__drizzle_migrations\"",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(count, 12);

        let tables: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
            )?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        for required in [
            "profiles",
            "groups",
            "tags",
            "profile_tags",
            "proxies",
            "extensions",
            "profile_extensions",
            "pending_cookies",
            "settings",
            "counters",
            "fingerprint_history",
            "profile_sessions",
            "browser_capabilities_cache",
            "cloud_profiles",
        ] {
            assert!(
                tables.contains(&required.to_string()),
                "Missing table {required}"
            );
        }

        // Verify CHECK constraint enforces ungoogled-only on profiles
        let fp_json = serde_json::to_string(&sample_fingerprint(FingerprintMode::Native))?;
        let launch_json = serde_json::to_string(&LaunchOptions::default())?;
        let err = conn
            .execute(
                "INSERT INTO profiles (id, serial, name, notes, browser, os, user_agent, fingerprint, launch_options, created_at, updated_at) VALUES ('p1', 1, 'Test', '', 'brave', 'windows', 'ua', ?1, ?2, 1, 1)",
                rusqlite::params![fp_json, launch_json],
            )
            .unwrap_err();
        assert!(err.to_string().contains("CHECK constraint failed"));

        Ok(())
    })
    .expect("verify schema");
}

#[test]
fn migration_0011_upgrades_existing_drizzle_0010_database() {
    let conn = Connection::open_in_memory().expect("open raw sqlite");
    conn.execute_batch(
        r#"
        CREATE TABLE "__drizzle_migrations" (
            id SERIAL PRIMARY KEY,
            hash text NOT NULL,
            created_at numeric
        );
        "#,
    )
    .expect("create drizzle migrations table");

    let legacy_migrations: &[(&str, i64)] = &[
        (include_str!("../../../drizzle/0000_initial.sql"), 1795565838401),
        (include_str!("../../../drizzle/0001_proxy_secrets_and_session_proxy.sql"), 1795587326630),
        (include_str!("../../../drizzle/0002_drop_plain_change_ip_url.sql"), 1795587334531),
        (include_str!("../../../drizzle/0003_extensions.sql"), 1795627598533),
        (include_str!("../../../drizzle/0004_fingerprint_sessions.sql"), 1795634433416),
        (include_str!("../../../drizzle/0005_pending_cookies.sql"), 1795653604839),
        (include_str!("../../../drizzle/0006_profile_serial.sql"), 1795667820052),
        (include_str!("../../../drizzle/0007_reset_proxy_checks.sql"), 1795690000000),
        (include_str!("../../../drizzle/0008_fingerprint_history.sql"), 1795709678196),
        (include_str!("../../../drizzle/0009_builtin_extension.sql"), 1795727648816),
        (include_str!("../../../drizzle/0010_profile_browser.sql"), 1795740924034),
    ];

    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    for (sql, when) in legacy_migrations {
        for chunk in sql.split("--> statement-breakpoint") {
            let trimmed = chunk.trim();
            if !trimmed.is_empty() && !trimmed.to_ascii_lowercase().starts_with("pragma foreign_keys") {
                conn.execute_batch(trimmed).unwrap();
            }
        }
        conn.execute(
            "INSERT INTO \"__drizzle_migrations\" (\"hash\", \"created_at\") VALUES (?1, ?2)",
            rusqlite::params![sha256_hex(sql), when],
        )
        .unwrap();
    }
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();

    // Seed legacy data with 'brave' and 'chrome' profiles + child rows
    let fp_json = serde_json::to_string(&sample_fingerprint(FingerprintMode::Emulated)).unwrap();
    let launch_json = serde_json::to_string(&LaunchOptions::default()).unwrap();
    conn.execute(
        "INSERT INTO groups (id, name, name_key, color, sort_order, created_at, updated_at) VALUES ('g1', 'Ads', 'ads', '#5B5BF7', 0, 100, 100)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tags (id, name, name_key, color, created_at) VALUES ('t1', 'VIP', 'vip', '#5B5BF7', 100)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO profiles (id, serial, name, group_id, color, notes, browser, os, user_agent, fingerprint, launch_options, created_at, updated_at) VALUES ('p1', 1, 'Brave Profile', 'g1', '#5B5BF7', '', 'brave', 'windows', 'ua', ?1, ?2, 100, 100)",
        rusqlite::params![fp_json, launch_json],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO profiles (id, serial, name, group_id, color, notes, browser, os, user_agent, fingerprint, launch_options, created_at, updated_at) VALUES ('p2', 2, 'Chrome Profile', NULL, NULL, '', 'chrome', 'linux', 'ua', ?1, ?2, 101, 101)",
        rusqlite::params![fp_json, launch_json],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO profile_tags (profile_id, tag_id) VALUES ('p1', 't1')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pending_cookies (profile_id, cookies_enc, count, created_at) VALUES ('p1', X'010203', 1, 100)",
        [],
    )
    .unwrap();

    // Now apply Rust migrations (should skip 0000..0010 and run only 0011)
    let broken = apply_migrations(&conn).expect("apply migration 0011");
    assert_eq!(broken, 0);

    let total_migrations: i64 = conn
        .query_row("SELECT COUNT(*) FROM \"__drizzle_migrations\"", [], |r| r.get(0))
        .unwrap();
    assert_eq!(total_migrations, 12);

    let b1: String = conn
        .query_row("SELECT browser FROM profiles WHERE id = 'p1'", [], |r| r.get(0))
        .unwrap();
    let b2: String = conn
        .query_row("SELECT browser FROM profiles WHERE id = 'p2'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(b1, "ungoogled");
    assert_eq!(b2, "ungoogled");

    // Child rows must be preserved (foreign_keys = OFF during table rebuild!)
    let tag_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM profile_tags WHERE profile_id = 'p1'", [], |r| r.get(0))
        .unwrap();
    let cookie_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM pending_cookies WHERE profile_id = 'p1'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tag_count, 1);
    assert_eq!(cookie_count, 1);
}

#[test]
fn secret_box_roundtrip_and_tamper_detection() {
    let test_box = TestSecretBox;
    assert!(test_box.available());
    let enc = test_box.encrypt("super-secret-pass").unwrap();
    assert!(enc.starts_with(b"facet-test:"));
    assert_eq!(test_box.decrypt(&enc).unwrap(), "super-secret-pass");
    assert!(test_box.decrypt(b"invalid").is_err());

    let dir = TempDir::new().unwrap();
    let paths = AppPaths::from_user_data(dir.path());
    paths.ensure_base_dirs().unwrap();
    std::env::remove_var("FACET_TEST_SECRETS");
    let platform_box = default_secret_box(&paths);
    assert!(platform_box.available());
    let cipher = platform_box.encrypt("token-abc-123").unwrap();
    assert_ne!(cipher, b"token-abc-123");
    assert_eq!(platform_box.decrypt(&cipher).unwrap(), "token-abc-123");

    let mut tampered = cipher.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0xff;
    assert!(platform_box.decrypt(&tampered).is_err());
}

#[test]
fn repositories_full_crud_roundtrip() {
    let dir = TempDir::new().unwrap();
    let paths = AppPaths::from_user_data(dir.path());
    paths.ensure_base_dirs().unwrap();

    // Seed legacy settings.json to test one-time import
    std::fs::write(
        &paths.settings_file,
        r#"{"theme":"dark","language":"en","defaultBrowser":"brave","browserPaths":{"ungoogled":"/opt/ug","chrome":"/usr/bin/chrome"}}"#,
    )
    .unwrap();

    let (db, broken) = Database::open(&paths.database_file).unwrap();
    assert_eq!(broken, 0);
    let secrets: Arc<dyn SecretBox> = Arc::new(TestSecretBox);
    let repos = Repositories::new(db, secrets, Some(&paths.settings_file), None).unwrap();

    // Settings imported from legacy JSON
    let loaded_settings = repos.settings.load().unwrap();
    assert_eq!(loaded_settings.theme, Theme::Dark);
    assert_eq!(loaded_settings.language, Language::En);
    assert_eq!(loaded_settings.default_browser, BrowserKind::Ungoogled);
    assert_eq!(loaded_settings.browser_paths.ungoogled, "/opt/ug");
    assert!(loaded_settings.onboarding_completed);
    assert!(loaded_settings.browser_auto_update);
    assert!(!loaded_settings.cloud.enabled);

    let patched_settings = repos
        .settings
        .patch(&SettingsPatch {
            browser_auto_update: Some(false),
            ..Default::default()
        })
        .unwrap();
    assert!(!patched_settings.browser_auto_update);

    // SecretSettings
    assert!(!repos.secret_settings.has(SecretSettingKey::GeoIpToken).unwrap());
    repos
        .secret_settings
        .set(SecretSettingKey::GeoIpToken, Some("geo-secret"))
        .unwrap();
    assert!(repos.secret_settings.has(SecretSettingKey::GeoIpToken).unwrap());
    assert_eq!(
        repos
            .secret_settings
            .get(SecretSettingKey::GeoIpToken)
            .unwrap()
            .as_deref(),
        Some("geo-secret")
    );
    repos
        .secret_settings
        .set(SecretSettingKey::GeoIpToken, None)
        .unwrap();
    assert!(!repos.secret_settings.has(SecretSettingKey::GeoIpToken).unwrap());

    // Groups CRUD
    let group = Group {
        id: "g-1".to_string(),
        name: "E-commerce".to_string(),
        color: DEFAULT_COLOR.to_string(),
        sort_order: 1,
        created_at: 1000,
        updated_at: 1000,
    };
    repos.groups.insert(&group).unwrap();
    assert!(repos.groups.find_by_name(" e-commerce ").unwrap().is_some());
    let updated_group = repos
        .groups
        .update(
            "g-1",
            &GroupPatch {
                name: Some("Marketplace".to_string()),
                ..Default::default()
            },
            2000,
        )
        .unwrap();
    assert_eq!(updated_group.name, "Marketplace");

    // Tags CRUD
    let tag = Tag {
        id: "t-1".to_string(),
        name: "Warm".to_string(),
        color: "#22C55E".to_string(),
        created_at: 1000,
    };
    repos.tags.insert(&tag).unwrap();
    assert!(repos.tags.find_by_name("WARM").unwrap().is_some());
    let updated_tag = repos
        .tags
        .update(
            "t-1",
            &TagPatch {
                name: Some("Hot".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated_tag.name, "Hot");

    // Proxies CRUD
    let created_proxies = repos
        .proxies
        .insert_many(&[NewProxy {
            id: "px-1".to_string(),
            name: Some("Residential".to_string()),
            proxy_type: ProxyType::Socks5,
            host: "PROXY.Example.COM".to_string(),
            port: 1080,
            username: "user1".to_string(),
            password: Some("pass123".to_string()),
            change_ip_url: Some("https://api.proxy.test/rotate?key=secret".to_string()),
            notes: "BR".to_string(),
            created_at: 1000,
            updated_at: 1000,
        }])
        .unwrap();
    assert_eq!(created_proxies.len(), 1);
    assert_eq!(created_proxies[0].host, "proxy.example.com");
    assert!(created_proxies[0].has_password);
    assert!(created_proxies[0].rotating);
    assert_eq!(
        created_proxies[0].change_ip_host.as_deref(),
        Some("api.proxy.test")
    );

    let px_secrets = repos.proxies.secrets("px-1").unwrap().unwrap();
    assert_eq!(px_secrets.password.as_deref(), Some("pass123"));
    assert_eq!(
        px_secrets.change_ip_url.as_deref(),
        Some("https://api.proxy.test/rotate?key=secret")
    );

    assert!(repos
        .proxies
        .find_by_endpoint(&ProxyEndpoint {
            proxy_type: ProxyType::Socks5,
            host: "proxy.example.com".to_string(),
            port: 1080,
            username: "user1".to_string(),
        })
        .unwrap()
        .is_some());

    let checked_px = repos
        .proxies
        .save_check(
            "px-1",
            &ProxyCheckOutcome {
                status: ProxyCheckStatus::Online,
                latency_ms: Some(42),
                exit_ip: Some("1.2.3.4".to_string()),
                country_code: Some("BR".to_string()),
                country_name: Some("Brazil".to_string()),
                region: Some("SP".to_string()),
                city: Some("Sao Paulo".to_string()),
                timezone: Some("America/Sao_Paulo".to_string()),
                latitude: Some(-23.55),
                longitude: Some(-46.63),
                error: None,
                checked_at: 1500,
            },
        )
        .unwrap();
    assert_eq!(checked_px.check_status, ProxyCheckStatus::Online);
    assert_eq!(checked_px.exit_ip.as_deref(), Some("1.2.3.4"));

    // Updating proxy host resets check status & geo
    let updated_px = repos
        .proxies
        .update(
            "px-1",
            &ProxyRepoPatch {
                host: Some("proxy2.example.com".to_string()),
                updated_at: 2000,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated_px.check_status, ProxyCheckStatus::Unknown);
    assert!(updated_px.exit_ip.is_none());

    // Extensions CRUD
    let ext_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let (ext_summary, prev) = repos
        .extensions
        .save_package(
            &ExtensionPackage {
                id: ext_id.to_string(),
                name: "Test Ext".to_string(),
                version: "1.0.0".to_string(),
                description: "Desc".to_string(),
                manifest_version: 3,
                source: ExtensionSource::Zip,
                public_key: "PUBKEY".to_string(),
                dir_name: "1.0.0".to_string(),
                icon: None,
                permissions: vec!["storage".to_string()],
                size_bytes: 1024,
            },
            1000,
        )
        .unwrap();
    assert!(prev.is_none());
    assert!(ext_summary.has_storage);
    repos
        .extensions
        .set_default(&[ext_id.to_string()], true, 1100)
        .unwrap();
    assert_eq!(repos.extensions.default_ids().unwrap(), vec![ext_id]);

    let cfg_summary = repos
        .extensions
        .set_config(
            ext_id,
            Some(&ExtensionConfigWrite {
                area: ExtensionStorageArea::Local,
                mode: ExtensionConfigMode::Always,
                json: "{\"apiKey\":\"123\"}".to_string(),
                keys: 1,
            }),
            true,
            1200,
        )
        .unwrap();
    assert_eq!(cfg_summary.config.as_ref().unwrap().revision, 1);
    assert_eq!(
        repos.extensions.config(ext_id).unwrap().unwrap().json,
        "{\"apiKey\":\"123\"}"
    );

    // Profiles CRUD
    let fp = sample_fingerprint(FingerprintMode::Emulated);
    let created_profiles = repos
        .profiles
        .insert_many(&[
            NewProfile {
                id: "prof-1".to_string(),
                name: "Account 1".to_string(),
                group_id: Some("g-1".to_string()),
                proxy_id: Some("px-1".to_string()),
                tag_ids: vec!["t-1".to_string()],
                extension_ids: vec![ext_id.to_string()],
                color: Some(DEFAULT_COLOR.to_string()),
                notes: "notes".to_string(),
                browser: BrowserKind::Ungoogled,
                os: OsName::Windows,
                user_agent: fp.user_agent.clone(),
                fingerprint: fp.clone(),
                launch_options: LaunchOptions::default(),
                last_opened_at: None,
                last_closed_at: None,
                open_count: 0,
                deleted_at: None,
                created_at: 1000,
                updated_at: 1000,
            },
            NewProfile {
                id: "prof-2".to_string(),
                name: "Account 2".to_string(),
                group_id: Some("g-1".to_string()),
                proxy_id: None,
                tag_ids: vec![],
                extension_ids: vec![],
                color: None,
                notes: String::new(),
                browser: BrowserKind::Ungoogled,
                os: OsName::Windows,
                user_agent: fp.user_agent.clone(),
                fingerprint: fp.clone(),
                launch_options: LaunchOptions::default(),
                last_opened_at: None,
                last_closed_at: None,
                open_count: 0,
                deleted_at: Some(1500),
                created_at: 1001,
                updated_at: 1500,
            },
        ])
        .unwrap();
    assert_eq!(created_profiles[0].serial, 1);
    assert_eq!(created_profiles[1].serial, 2);

    assert_eq!(repos.profiles.list(ProfileScope::Active).unwrap().len(), 1);
    assert_eq!(repos.profiles.list(ProfileScope::Trash).unwrap().len(), 1);
    assert_eq!(repos.profiles.list(ProfileScope::All).unwrap().len(), 2);

    let fp_usage = repos.profiles.fingerprint_usage().unwrap();
    let expected_key = fingerprint_key(&fp).unwrap();
    assert_eq!(fp_usage.in_use.get(&expected_key), Some(&2));
    assert!(fp_usage.used.contains(&expected_key));

    // Extension state on profile
    repos
        .extensions
        .mark_loaded("prof-1", &[ext_id.to_string()], 1600)
        .unwrap();
    repos
        .extensions
        .mark_config_result(
            "prof-1",
            ext_id,
            &ExtensionConfigOutcome::Success {
                revision: 1,
                at: 1601,
            },
        )
        .unwrap();
    let ext_state = repos.extensions.profile_state("prof-1").unwrap();
    assert_eq!(ext_state[0].first_loaded_at, Some(1600));
    assert_eq!(ext_state[0].config_revision, Some(1));

    // Pending cookies CRUD
    let c1 = BrowserCookie {
        name: "sid".to_string(),
        value: "v1".to_string(),
        domain: ".example.com".to_string(),
        path: "/".to_string(),
        expires: Some(2_000_000_000.0),
        http_only: true,
        secure: true,
        same_site: Some(CookieSameSite::Lax),
        partition_key: Some(CookiePartitionKey {
            top_level_site: "https://example.com".to_string(),
            has_cross_site_ancestor: false,
        }),
    };
    let c2 = BrowserCookie {
        value: "v2".to_string(),
        ..c1.clone()
    };
    assert_eq!(repos.pending_cookies.add("prof-1", &[c1], 1700).unwrap(), 1);
    assert_eq!(repos.pending_cookies.add("prof-1", &[c2], 1701).unwrap(), 1);
    assert_eq!(repos.pending_cookies.status("prof-1").unwrap(), Some((1, 1701)));
    assert_eq!(
        repos.pending_cookies.get("prof-1").unwrap().unwrap()[0].value,
        "v2"
    );
    repos.pending_cookies.clear("prof-1").unwrap();
    assert!(repos.pending_cookies.status("prof-1").unwrap().is_none());

    // Sessions CRUD
    let session = ProfileSession {
        profile_id: "prof-1".to_string(),
        phase: SessionPhase::Running,
        pid: Some(12345),
        process_started_at: Some("2026-01-01T00:00:00Z".to_string()),
        executable_path: "/opt/chromium".to_string(),
        user_data_dir: "/tmp/p1".to_string(),
        cdp_port: Some(9222),
        ws_endpoint: Some("ws://127.0.0.1:9222/devtools/browser/1".to_string()),
        engine_version: Some("158.0.0.0".to_string()),
        proxy_id: Some("px-1".to_string()),
        local_proxy_port: Some(40000),
        extension_dirs: Some(vec![format!("{ext_id}/1.0.0")]),
        fingerprint_snapshot: Some(FingerprintSnapshot {
            configured: fp.clone(),
            effective: fp.clone(),
            engine_product: "Chrome/158.0.0.0".to_string(),
            created_at: 1800,
        }),
        started_at: 1800,
    };
    repos.sessions.save(&session).unwrap();
    assert_eq!(repos.sessions.list().unwrap().len(), 1);
    assert_eq!(
        repos.sessions.get("prof-1").unwrap().unwrap().cdp_port,
        Some(9222)
    );
    repos
        .sessions
        .save_urls("prof-1", &["https://example.com".to_string()])
        .unwrap();
    assert_eq!(
        repos.sessions.get_urls("prof-1").unwrap(),
        vec!["https://example.com"]
    );
    repos.sessions.delete("prof-1").unwrap();
    assert!(repos.sessions.get("prof-1").unwrap().is_none());

    // Browser capabilities cache CRUD
    let cache_entry = BrowserCapabilitiesCacheEntry {
        executable_path: "/opt/ungoogled/chrome".to_string(),
        file_size: 123_456,
        mtime_ms: 999_000,
        capabilities_json: "{\"engineMajor\":158}".to_string(),
        updated_at: 1900,
    };
    repos.browser_cache.upsert(&cache_entry).unwrap();
    assert_eq!(
        repos
            .browser_cache
            .get("/opt/ungoogled/chrome")
            .unwrap()
            .as_ref(),
        Some(&cache_entry)
    );
    repos.browser_cache.delete("/opt/ungoogled/chrome").unwrap();
    assert!(repos
        .browser_cache
        .get("/opt/ungoogled/chrome")
        .unwrap()
        .is_none());

    // Cloud profiles CRUD
    let cloud_rec = CloudProfileRecord {
        profile_id: "prof-1".to_string(),
        remote_key: "profiles/prof-1.tar.zst".to_string(),
        content_sha256: "abc123".to_string(),
        size_bytes: 4096,
        encrypted: true,
        last_synced_at: 2000,
        remote_updated_at: 1999,
    };
    repos.cloud_profiles.upsert(&cloud_rec).unwrap();
    assert_eq!(repos.cloud_profiles.list().unwrap().len(), 1);
    assert_eq!(
        repos.cloud_profiles.get("prof-1").unwrap().as_ref(),
        Some(&cloud_rec)
    );

    // Clear group & tag, update, delete
    let cleared_g = repos.profiles.clear_group("g-1", 2100).unwrap();
    assert_eq!(cleared_g.len(), 2);
    let cleared_t = repos.profiles.clear_tag("t-1", 2101).unwrap();
    assert_eq!(cleared_t.len(), 1);
    assert!(cleared_t[0].tag_ids.is_empty());

    let renamed = repos
        .profiles
        .update(
            "prof-1",
            &ProfileDbPatch {
                name: Some("Renamed".to_string()),
                updated_at: Some(2200),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(renamed.name, "Renamed");

    assert_eq!(
        repos
            .profiles
            .delete_many(&["prof-1".to_string(), "prof-2".to_string()])
            .unwrap(),
        2
    );
    // Cascade delete cleaned cloud_profiles
    assert!(repos.cloud_profiles.get("prof-1").unwrap().is_none());
    // fingerprint_history survives permanent profile deletion
    assert!(repos
        .profiles
        .fingerprint_usage()
        .unwrap()
        .used
        .contains(&expected_key));

    assert_eq!(repos.proxies.delete_many(&["px-1".to_string()]).unwrap(), 1);
    assert_eq!(repos.extensions.delete_many(&[ext_id.to_string()]).unwrap(), 1);
    assert!(repos.groups.delete("g-1").unwrap());
    assert!(repos.tags.delete("t-1").unwrap());
}

#[test]
fn models_serialization_and_legacy_tolerance() {
    // IpcResult envelope
    let ok_res: IpcResult<i32> = IpcResult::ok(42);
    let ok_json = serde_json::to_string(&ok_res).unwrap();
    assert_eq!(ok_json, r#"{"ok":true,"data":42}"#);
    assert_eq!(
        serde_json::from_str::<IpcResult<i32>>(&ok_json).unwrap(),
        ok_res
    );

    let err_res: IpcResult<i32> =
        IpcResult::from_result(Err(AppError::new(ErrorCode::CloudSyncFailed, "fail")));
    let err_json = serde_json::to_string(&err_res).unwrap();
    let v: serde_json::Value = serde_json::from_str(&err_json).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "CLOUD_SYNC_FAILED");
    assert_eq!(v["error"]["message"], "fail");

    // BrowserKind accepts legacy browsers and always serializes as "ungoogled"
    for legacy in ["\"ungoogled\"", "\"chrome\"", "\"brave\"", "\"opera\""] {
        let parsed: BrowserKind = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed, BrowserKind::Ungoogled);
        assert_eq!(serde_json::to_string(&parsed).unwrap(), "\"ungoogled\"");
    }

    // NoiseMode accepts "brave", "on", "off"
    assert_eq!(
        serde_json::from_str::<NoiseMode>("\"brave\"").unwrap(),
        NoiseMode::Brave
    );
    assert_eq!(
        serde_json::from_str::<NoiseMode>("\"on\"").unwrap(),
        NoiseMode::Brave
    );
    assert_eq!(
        serde_json::from_str::<NoiseMode>("\"off\"").unwrap(),
        NoiseMode::Off
    );

    // Fingerprint v1 deserializes as v2 Emulated
    let mut v1_val = serde_json::to_value(sample_fingerprint(FingerprintMode::Native)).unwrap();
    v1_val["version"] = serde_json::json!(1);
    v1_val.as_object_mut().unwrap().remove("mode");
    let upgraded: FingerprintConfig = serde_json::from_value(v1_val).unwrap();
    assert_eq!(upgraded.version, 2);
    assert_eq!(upgraded.mode, FingerprintMode::Emulated);

    // AppSettings tolerates legacy browserPaths and defaults cloud & browserAutoUpdate
    let settings: AppSettings = serde_json::from_str(
        r#"{"defaultBrowser":"brave","browserPaths":{"ungoogled":"/bin/ug","brave":"/bin/brave"}}"#,
    )
    .unwrap();
    assert_eq!(settings.default_browser, BrowserKind::Ungoogled);
    assert_eq!(settings.browser_paths.ungoogled, "/bin/ug");
    assert!(settings.browser_auto_update);
    assert!(!settings.cloud.enabled);
}

#[test]
fn paths_and_logger_work() {
    let dir = TempDir::new().unwrap();
    let paths = AppPaths::from_user_data(dir.path());
    assert_eq!(paths.database_file, dir.path().join("data").join("facet.sqlite"));
    assert_eq!(paths.browsers_dir, dir.path().join("browsers"));
    assert!(AppPaths::resolve_default()
        .unwrap()
        .user_data
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| name == APP_DATA_DIRECTORY || name == "facet")
        || std::env::var("FACET_USER_DATA_DIR").is_ok());

    let logger = Logger::new(LoggerOptions {
        dir: paths.logs_dir.clone(),
        max_bytes: 1024 * 1024,
        mirror_to_console: false,
        min_level: LogLevel::Info,
    })
    .unwrap();
    logger.info("facet-core initialized");
    logger.debug("should be filtered out");

    let today = Local::now().format("%Y-%m-%d").to_string();
    let log_file = paths.logs_dir.join(format!("facet-{today}.log"));
    let contents = std::fs::read_to_string(log_file).unwrap();
    assert!(contents.contains("[INFO] facet-core initialized"));
    assert!(!contents.contains("should be filtered out"));
    let _ = HashMap::<String, String>::new();
}

#[test]
fn migration_upgrades_legacy_database_without_drizzle_migrations_table() {
    let conn = Connection::open_in_memory().expect("open raw sqlite");
    // Simulate a legacy 0.3.3 database (tables 0000..0010 + browser = 'ungoogled' CHECK, no __drizzle_migrations)
    conn.execute_batch(
        r#"
        CREATE TABLE groups (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            name_key TEXT NOT NULL UNIQUE,
            color TEXT NOT NULL,
            sort_order INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE tags (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            name_key TEXT NOT NULL UNIQUE,
            color TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE proxies (
            id TEXT PRIMARY KEY,
            name TEXT,
            type TEXT NOT NULL CHECK (type IN ('http','https','socks5')),
            host TEXT NOT NULL,
            port INTEGER NOT NULL CHECK (port BETWEEN 1 AND 65535),
            username TEXT NOT NULL DEFAULT '',
            password_enc BLOB,
            change_ip_url_enc BLOB,
            change_ip_host TEXT,
            notes TEXT NOT NULL DEFAULT '',
            check_status TEXT NOT NULL DEFAULT 'unknown' CHECK (check_status IN ('unknown','online','offline')),
            checked_at INTEGER,
            latency_ms INTEGER,
            exit_ip TEXT,
            country_code TEXT,
            country_name TEXT,
            region TEXT,
            city TEXT,
            timezone TEXT,
            latitude REAL,
            longitude REAL,
            last_error TEXT,
            last_error_code TEXT,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            UNIQUE (type, host, port, username)
        );
        CREATE TABLE profiles (
            id TEXT PRIMARY KEY,
            serial INTEGER NOT NULL UNIQUE,
            name TEXT NOT NULL,
            group_id TEXT REFERENCES groups(id) ON DELETE SET NULL,
            proxy_id TEXT REFERENCES proxies(id) ON DELETE SET NULL,
            color TEXT,
            notes TEXT NOT NULL DEFAULT '',
            browser TEXT NOT NULL DEFAULT 'ungoogled' CHECK (browser = 'ungoogled'),
            os TEXT NOT NULL CHECK (os IN ('windows','macos','linux','android','ios')),
            user_agent TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            launch_options TEXT NOT NULL,
            last_urls TEXT NOT NULL DEFAULT '[]',
            last_opened_at INTEGER,
            last_closed_at INTEGER,
            open_count INTEGER NOT NULL DEFAULT 0,
            deleted_at INTEGER,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE profile_tags (
            profile_id TEXT NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
            tag_id TEXT NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
            PRIMARY KEY (profile_id, tag_id)
        );
        CREATE TABLE extensions (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            version TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            manifest_version INTEGER NOT NULL DEFAULT 3,
            source TEXT NOT NULL CHECK (source IN ('webstore','crx','zip','folder')),
            public_key TEXT NOT NULL DEFAULT '',
            dir_name TEXT NOT NULL,
            icon_data_url TEXT,
            permissions TEXT NOT NULL DEFAULT '[]',
            is_default INTEGER NOT NULL DEFAULT 0,
            size_bytes INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            config_enc BLOB,
            config_area TEXT,
            config_mode TEXT,
            config_keys INTEGER,
            config_revision INTEGER NOT NULL DEFAULT 0,
            config_updated_at INTEGER
        );
        CREATE TABLE profile_extensions (
            profile_id TEXT NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
            extension_id TEXT NOT NULL REFERENCES extensions(id) ON DELETE CASCADE,
            added_at INTEGER NOT NULL,
            first_loaded_at INTEGER,
            config_revision INTEGER,
            config_applied_at INTEGER,
            config_error TEXT,
            PRIMARY KEY (profile_id, extension_id)
        );
        CREATE TABLE pending_cookies (
            profile_id TEXT PRIMARY KEY REFERENCES profiles(id) ON DELETE CASCADE,
            cookies_enc BLOB NOT NULL,
            count INTEGER NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE counters (
            name TEXT PRIMARY KEY,
            value INTEGER NOT NULL
        );
        CREATE TABLE fingerprint_history (
            key TEXT PRIMARY KEY,
            first_used_at INTEGER NOT NULL
        );
        CREATE TABLE profile_sessions (
            profile_id TEXT PRIMARY KEY REFERENCES profiles(id) ON DELETE CASCADE,
            phase TEXT NOT NULL CHECK (phase IN ('starting','running','disconnected')),
            pid INTEGER,
            process_started_at TEXT,
            executable_path TEXT NOT NULL,
            user_data_dir TEXT NOT NULL,
            cdp_port INTEGER,
            ws_endpoint TEXT,
            engine_version TEXT,
            proxy_id TEXT,
            local_proxy_port INTEGER,
            extension_dirs TEXT,
            fingerprint_snapshot TEXT,
            started_at INTEGER NOT NULL
        );
        "#,
    )
    .unwrap();

    let fp_json = serde_json::to_string(&sample_fingerprint(FingerprintMode::Emulated)).unwrap();
    let launch_json = serde_json::to_string(&LaunchOptions::default()).unwrap();
    conn.execute(
        "INSERT INTO groups (id, name, name_key, color, sort_order, created_at, updated_at) VALUES ('g1', 'Ads', 'ads', '#5B5BF7', 0, 100, 100)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tags (id, name, name_key, color, created_at) VALUES ('t1', 'VIP', 'vip', '#5B5BF7', 100)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO profiles (id, serial, name, group_id, color, notes, browser, os, user_agent, fingerprint, launch_options, created_at, updated_at) VALUES ('p1', 1, 'Perfil Legacy', 'g1', '#5B5BF7', '', 'ungoogled', 'windows', 'ua', ?1, ?2, 100, 100)",
        rusqlite::params![fp_json, launch_json],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO profile_tags (profile_id, tag_id) VALUES ('p1', 't1')",
        [],
    )
    .unwrap();

    let broken = apply_migrations(&conn).expect("upgrade legacy db without __drizzle_migrations");
    assert_eq!(broken, 0);

    // Idempotent second call
    let broken2 = apply_migrations(&conn).expect("idempotent second apply_migrations");
    assert_eq!(broken2, 0);

    let mig_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM \"__drizzle_migrations\"", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mig_count, 12);

    let prof_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM profiles", [], |r| r.get(0))
        .unwrap();
    assert_eq!(prof_count, 1);

    let tag_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM profile_tags WHERE profile_id = 'p1'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tag_count, 1);

    for new_tbl in ["browser_capabilities_cache", "cloud_profiles"] {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [new_tbl],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "missing table {new_tbl}");
    }
}

#[cfg(not(windows))]
#[test]
fn linux_secret_box_supports_raw_secret_key_and_legacy_payloads() {
    use aes_gcm::aead::{Aead, KeyInit, Payload};
    use aes_gcm::{Aes256Gcm, Key, Nonce};
    use facet_core::secrets::LinuxSecretBox;

    let dir = TempDir::new().unwrap();
    let paths = AppPaths::from_user_data(dir.path());
    paths.ensure_base_dirs().unwrap();

    let raw_key = [0x42u8; 32];
    std::fs::write(paths.data_dir.join("secret.key"), raw_key).unwrap();
    // Write a different key in .facet.key to prove secret.key takes priority
    std::fs::write(
        paths.data_dir.join(".facet.key"),
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
    )
    .unwrap();

    let secret_box = LinuxSecretBox::new(&paths.data_dir);
    assert!(secret_box.available());

    // 1. FCT1 roundtrip
    let fct1 = secret_box.encrypt("fct1-password").unwrap();
    assert!(fct1.starts_with(b"FCT1"));
    assert_eq!(secret_box.decrypt(&fct1).unwrap(), "fct1-password");

    // 2. Legacy 0.3.3 raw format without AAD
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&raw_key));
    let nonce_bytes = [0x11u8; 12];
    let ct_no_aad = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), b"legacy-plain".as_slice())
        .unwrap();
    let mut legacy_no_aad = nonce_bytes.to_vec();
    legacy_no_aad.extend_from_slice(&ct_no_aad);
    assert_eq!(secret_box.decrypt(&legacy_no_aad).unwrap(), "legacy-plain");

    // 3. Legacy 0.3.3 raw format with AAD (as used by proxies/cookies/extensions/settings)
    let aad = b"proxy-password:px-123";
    let ct_with_aad = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: b"legacy-proxy-pass",
                aad,
            },
        )
        .unwrap();
    let mut legacy_with_aad = nonce_bytes.to_vec();
    legacy_with_aad.extend_from_slice(&ct_with_aad);
    assert_eq!(
        secret_box.decrypt_with_aad(&legacy_with_aad, aad).unwrap(),
        "legacy-proxy-pass"
    );
    // Wrong AAD must fail authentication
    assert!(secret_box
        .decrypt_with_aad(&legacy_with_aad, b"proxy-password:other")
        .is_err());
}
