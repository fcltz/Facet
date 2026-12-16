use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Instant, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, head};
use axum::Router;
use serde::Deserialize;
use serde_json::{json, Value};
use tempfile::TempDir;
use uuid::Uuid;

use facet_core::browser::fingerprint::probe_browser_info;
use facet_core::browser::process::assert_directory_idle;
use facet_core::container::{ContainerOptions, FacetContainer};
use facet_core::error::IpcResult;
use facet_core::models::browser::{BrowserCapabilitiesCacheEntry, BrowserSource};
use facet_core::models::common::{BrowserKind, OsName};
use facet_core::models::fingerprint::{FingerprintCapabilities, UaBrand};
use facet_core::paths::AppPaths;
use facet_core::secrets::TestSecretBox;

fn unwrap_ipc(res: IpcResult<Value>) -> Value {
    match res {
        IpcResult::Ok(v) => v,
        IpcResult::Err(err) => panic!("IPC error ({:?}): {}", err.code, err.message),
    }
}

fn build_test_container(user_data: &std::path::Path) -> (AppPaths, Arc<FacetContainer>) {
    let paths = AppPaths::from_user_data(user_data);
    paths.ensure_base_dirs().expect("ensure base dirs");
    let emit = Arc::new(|_ch: &str, _payload: Value| {});
    let mut opts = ContainerOptions::headless(paths.clone(), emit);
    opts.secrets = Some(Arc::new(TestSecretBox));
    let container = FacetContainer::build(opts).expect("build FacetContainer");
    (paths, container)
}

#[tokio::test]
async fn benchmark_1_sqlite_bulk_create_500_and_list_under_30ms() {
    let dir = TempDir::new().unwrap();
    let (_paths, container) = build_test_container(dir.path());

    let bulk_started = Instant::now();
    let created = unwrap_ipc(
        container
            .dispatch_invoke(
                "profiles.bulkCreate",
                json!({
                    "count": 500,
                    "namePrefix": "Perf",
                    "os": "windows",
                    "groupId": null,
                    "proxyId": null,
                    "tagIds": []
                }),
            )
            .await,
    );
    let bulk_ms = bulk_started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(created.as_array().unwrap().len(), 500);

    let list_started = Instant::now();
    let listed = unwrap_ipc(
        container
            .dispatch_invoke("profiles.list", json!({ "scope": "active" }))
            .await,
    );
    let list_ms = list_started.elapsed().as_secs_f64() * 1000.0;

    println!("[perf] profiles.bulkCreate(500) = {bulk_ms:.2} ms | profiles.list(500) = {list_ms:.2} ms");
    assert_eq!(listed.as_array().unwrap().len(), 500);
    assert!(
        list_ms < 30.0,
        "profiles.list(500) took {list_ms:.2} ms (limit < 30 ms)"
    );
}

#[tokio::test]
async fn benchmark_2_cold_start_browser_cache_under_5ms() {
    let dir = TempDir::new().unwrap();
    let (paths, container) = build_test_container(dir.path());

    let fake_exe = dir.path().join("ungoogled-chrome");
    fs::write(&fake_exe, b"#!/bin/sh\nexit 1\n").unwrap();
    let canonical = fs::canonicalize(&fake_exe).unwrap();
    let meta = fs::metadata(&canonical).unwrap();
    let file_size = meta.len() as i64;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let caps = FingerprintCapabilities {
        engine_major: 158,
        product: "Chrome/158.0.8127.92".to_string(),
        host_os: OsName::Linux,
        native_user_agent: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36".to_string(),
        browser: Some(BrowserKind::Ungoogled),
        brands: Some(vec![
            UaBrand {
                brand: "Not.A/Brand".to_string(),
                version: "24".to_string(),
            },
            UaBrand {
                brand: "Chromium".to_string(),
                version: "158".to_string(),
            },
        ]),
        full_version_list: Some(vec![
            UaBrand {
                brand: "Not.A/Brand".to_string(),
                version: "24.0.0.0".to_string(),
            },
            UaBrand {
                brand: "Chromium".to_string(),
                version: "158.0.8127.92".to_string(),
            },
        ]),
        ua_suffix: Some(String::new()),
        native_noise: Some(true),
    };

    container
        .repos
        .browser_cache
        .upsert(&BrowserCapabilitiesCacheEntry {
            executable_path: canonical.to_string_lossy().into_owned(),
            file_size,
            mtime_ms,
            capabilities_json: serde_json::to_string(&caps).unwrap(),
            updated_at: 1_700_000_000_000,
        })
        .unwrap();

    let started = Instant::now();
    let info = probe_browser_info(
        &canonical,
        BrowserSource::Bundled,
        &paths.profiles_dir,
        &paths.temp_dir,
        Some(&container.repos.browser_cache),
        &container.logger,
    )
    .await
    .expect("probe_browser_info from cache");
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

    println!("[perf] probe_browser_info (cached) = {elapsed_ms:.3} ms");
    assert!(info.available);
    assert_eq!(info.fingerprint_capabilities, Some(caps));
    assert!(
        elapsed_ms < 5.0,
        "probe_browser_info cached took {elapsed_ms:.3} ms (limit < 5 ms)"
    );
}

#[tokio::test]
async fn benchmark_3_singleton_lock_idle_check_100x_under_20ms() {
    let dir = TempDir::new().unwrap();
    let profile_dir = dir.path().join("profile-idle");
    fs::create_dir_all(&profile_dir).unwrap();

    let started = Instant::now();
    for _ in 0..100 {
        assert_directory_idle(&profile_dir)
            .await
            .expect("directory should be idle");
    }
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

    println!("[perf] assert_directory_idle x100 = {elapsed_ms:.3} ms");
    assert!(
        elapsed_ms < 20.0,
        "100 assert_directory_idle calls took {elapsed_ms:.3} ms (limit < 20 ms)"
    );
}

#[derive(Clone, Default)]
struct MockS3State {
    objects: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    prefix: String,
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

async fn s3_head_bucket(AxumPath(_bucket): AxumPath<String>) -> StatusCode {
    StatusCode::OK
}

async fn s3_list_bucket(
    State(state): State<MockS3State>,
    AxumPath(bucket): AxumPath<String>,
    Query(query): Query<ListQuery>,
) -> Response {
    let map = state.objects.lock().unwrap();
    let bucket_prefix = format!("{bucket}/");
    let mut contents = String::new();
    for (full_key, data) in map.iter() {
        if let Some(key) = full_key.strip_prefix(&bucket_prefix) {
            if key.starts_with(&query.prefix) {
                contents.push_str(&format!(
                    "<Contents><Key>{}</Key><LastModified>2026-12-15T00:00:00Z</LastModified><ETag>&quot;mock&quot;</ETag><Size>{}</Size></Contents>",
                    xml_escape(key),
                    data.len()
                ));
            }
        }
    }
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><Name>{}</Name><IsTruncated>false</IsTruncated>{}</ListBucketResult>",
        xml_escape(&bucket),
        contents
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/xml")],
        xml,
    )
        .into_response()
}

async fn s3_put_object(
    State(state): State<MockS3State>,
    AxumPath((bucket, key)): AxumPath<(String, String)>,
    body: Bytes,
) -> Response {
    let clean_key = key.trim_start_matches('/');
    state
        .objects
        .lock()
        .unwrap()
        .insert(format!("{bucket}/{clean_key}"), body.to_vec());
    (StatusCode::OK, [(header::ETAG, "\"mock-etag\"")]).into_response()
}

async fn s3_get_object(
    State(state): State<MockS3State>,
    AxumPath((bucket, key)): AxumPath<(String, String)>,
) -> Response {
    let clean_key = key.trim_start_matches('/');
    let full = format!("{bucket}/{clean_key}");
    match state.objects.lock().unwrap().get(&full).cloned() {
        Some(bytes) => (StatusCode::OK, bytes).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn s3_head_object(
    State(state): State<MockS3State>,
    AxumPath((bucket, key)): AxumPath<(String, String)>,
) -> Response {
    let clean_key = key.trim_start_matches('/');
    let full = format!("{bucket}/{clean_key}");
    match state.objects.lock().unwrap().get(&full) {
        Some(bytes) => (
            StatusCode::OK,
            [(header::CONTENT_LENGTH, bytes.len().to_string())],
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn s3_delete_object(
    State(state): State<MockS3State>,
    AxumPath((bucket, key)): AxumPath<(String, String)>,
) -> StatusCode {
    let clean_key = key.trim_start_matches('/');
    state
        .objects
        .lock()
        .unwrap()
        .remove(&format!("{bucket}/{clean_key}"));
    StatusCode::NO_CONTENT
}

async fn start_mock_s3() -> (String, MockS3State, tokio::task::JoinHandle<()>) {
    let state = MockS3State::default();
    let app = Router::new()
        .route("/:bucket", head(s3_head_bucket).get(s3_list_bucket))
        .route(
            "/:bucket/*key",
            head(s3_head_object)
                .get(s3_get_object)
                .put(s3_put_object)
                .delete(s3_delete_object),
        )
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), state, handle)
}

async fn start_mock_github() -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().route(
        "/repos/:owner/:repo/releases/latest",
        get(|| async {
            let asset_name = if cfg!(target_os = "windows") {
                "ungoogled-chromium_159.0.8200.10_windows_x64.zip"
            } else if cfg!(target_arch = "aarch64") {
                "ungoogled-chromium-159.0.8200.10-1_arm64_linux.tar.xz"
            } else {
                "ungoogled-chromium-159.0.8200.10-1_x86_64_linux.tar.xz"
            };
            axum::Json(json!({
                "tag_name": "v159.0.8200.10",
                "assets": [
                    {
                        "name": asset_name,
                        "browser_download_url": "http://127.0.0.1:9/download",
                        "size": 1024,
                        "digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                    }
                ]
            }))
        }),
    );

    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn rpc_e2e_cloud_sync_s3_and_browser_updater() {
    let (s3_url, s3_state, s3_handle) = start_mock_s3().await;
    let (gh_url, gh_handle) = start_mock_github().await;

    std::env::set_var("FACET_TEST_GITHUB_API_URL", &gh_url);
    let dir = TempDir::new().unwrap();
    let (_paths, container) = build_test_container(dir.path());
    std::env::remove_var("FACET_TEST_GITHUB_API_URL");

    // 1. Browser updater RPC checks against mock GitHub Releases API
    let initial_upd = unwrap_ipc(
        container
            .dispatch_invoke("browser.updateStatus", Value::Null)
            .await,
    );
    assert_eq!(initial_upd["updating"], false);

    let checked_upd = unwrap_ipc(
        container
            .dispatch_invoke("browser.checkUpdate", Value::Null)
            .await,
    );
    assert_eq!(checked_upd["latestVersion"], "159.0.8200.10");
    assert_eq!(checked_upd["updateAvailable"], true);
    assert!(checked_upd["lastCheckedAt"].as_i64().is_some());

    // 2. Create a profile for Cloud Sync E2E
    let created = unwrap_ipc(
        container
            .dispatch_invoke(
                "profiles.create",
                json!({
                    "name": "Cloud E2E Profile",
                    "os": "linux",
                    "groupId": null,
                    "proxyId": null,
                    "tagIds": [],
                    "color": "#5B5BF7",
                    "notes": "e2e cloud sync",
                    "launchOptions": {
                        "startupUrls": [],
                        "window": null,
                        "restoreTabs": false,
                        "extraArgs": []
                    }
                }),
            )
            .await,
    );
    let profile_id = created["id"].as_str().unwrap().to_string();

    // 3. cloud.configure (encrypt: true)
    let configured = unwrap_ipc(
        container
            .dispatch_invoke(
                "cloud.configure",
                json!({
                    "config": {
                        "enabled": true,
                        "endpoint": s3_url,
                        "bucket": "facet-bucket",
                        "region": "us-east-1",
                        "prefix": "team-a",
                        "accessKeyId": "AKIA_TEST",
                        "autoSync": false,
                        "syncBrowserData": true,
                        "encrypt": true
                    },
                    "secretAccessKey": { "mode": "set", "value": "secret-test-key" },
                    "encryptionPassword": { "mode": "set", "value": "e2e-strong-passphrase" }
                }),
            )
            .await,
    );
    assert_eq!(configured["config"]["enabled"], true);
    assert_eq!(configured["config"]["encrypt"], true);
    assert_eq!(configured["hasSecretKey"], true);
    assert_eq!(configured["hasEncryptionPassword"], true);

    // 4. cloud.test
    let test_res = unwrap_ipc(container.dispatch_invoke("cloud.test", Value::Null).await);
    assert_eq!(test_res["ok"], true);
    assert!(test_res["latencyMs"].as_u64().is_some());

    // 5. cloud.push
    let push_res = unwrap_ipc(
        container
            .dispatch_invoke(
                "cloud.push",
                json!({ "jobId": Uuid::new_v4().to_string(), "ids": [profile_id] }),
            )
            .await,
    );
    assert_eq!(push_res["uploaded"], 1);
    assert_eq!(push_res["failed"], 0);

    // Ensure remote bundle is actually encrypted (starts with FCLD magic)
    {
        let map = s3_state.objects.lock().unwrap();
        let bundle = map
            .get(&format!("facet-bucket/team-a/profiles/{profile_id}/bundle.facet"))
            .expect("remote encrypted bundle must exist");
        assert!(bundle.starts_with(b"FCLD"), "bundle must be E2E encrypted");
    }

    // 6. cloud.listRemote
    let remotes = unwrap_ipc(
        container
            .dispatch_invoke("cloud.listRemote", Value::Null)
            .await,
    );
    let remote_arr = remotes.as_array().unwrap();
    assert_eq!(remote_arr.len(), 1);
    assert_eq!(remote_arr[0]["profileId"], profile_id);
    assert_eq!(remote_arr[0]["name"], "Cloud E2E Profile");
    assert_eq!(remote_arr[0]["encrypted"], true);

    // 7. Delete local profile, then cloud.pull to restore it from encrypted remote bundle
    unwrap_ipc(
        container
            .dispatch_invoke("profiles.trash", json!({ "ids": [profile_id] }))
            .await,
    );
    unwrap_ipc(
        container
            .dispatch_invoke(
                "profiles.deletePermanently",
                json!({ "ids": [profile_id] }),
            )
            .await,
    );
    let after_del = unwrap_ipc(
        container
            .dispatch_invoke("profiles.list", json!({ "scope": "active" }))
            .await,
    );
    assert_eq!(after_del.as_array().unwrap().len(), 0);

    let pull_res = unwrap_ipc(
        container
            .dispatch_invoke(
                "cloud.pull",
                json!({ "jobId": Uuid::new_v4().to_string(), "ids": [profile_id] }),
            )
            .await,
    );
    assert_eq!(pull_res["downloaded"], 1);
    assert_eq!(pull_res["failed"], 0);

    let restored_list = unwrap_ipc(
        container
            .dispatch_invoke("profiles.list", json!({ "scope": "active" }))
            .await,
    );
    let restored_arr = restored_list.as_array().unwrap();
    assert_eq!(restored_arr.len(), 1);
    assert_eq!(restored_arr[0]["id"], profile_id);
    assert_eq!(restored_arr[0]["name"], "Cloud E2E Profile");

    // 8. cloud.deleteRemote
    let del_remote = unwrap_ipc(
        container
            .dispatch_invoke("cloud.deleteRemote", json!({ "ids": [profile_id] }))
            .await,
    );
    assert_eq!(del_remote["count"], 1);

    let remotes_after = unwrap_ipc(
        container
            .dispatch_invoke("cloud.listRemote", Value::Null)
            .await,
    );
    assert_eq!(remotes_after.as_array().unwrap().len(), 0);

    s3_handle.abort();
    gh_handle.abort();
}
