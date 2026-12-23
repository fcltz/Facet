use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures_util::future::join_all;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::archive::jobs::JobContext;
use crate::browser::cookies::{
    filter_valid_cookies, is_expired, merge_cookie_lists, read_cookies_cdp, serialize_cookies,
    write_cookies_cdp,
};
use crate::browser::data::create_default_fingerprint;
use crate::browser::extensions::{
    capture_extension_config, is_extension_id, validate_extension_config_json, InstallRequest,
};
use crate::browser::fingerprint::{
    canonical_fingerprint, generate_fingerprint, sync_fingerprint, validate_fingerprint_config,
};
use crate::browser::launcher::{filter_extra_args, is_reserved_arg, is_web_url};
use crate::browser::updater::{resolve_executable, TargetPlatform};
use crate::cloud::CloudConfigureInput;
use crate::constants::{
    APP_NAME, APP_VERSION, BROWSER_NAME_UNGOOGLED, CURRENT_STAGE, FACET_EXTENSION_ID, LIMITS,
    PREVIEW_ENGINE_MAJOR,
};
use crate::container::{arch_name, platform_name, FacetContainer};
use crate::db::{NewProxy, ProfileDbPatch, ProxyEndpoint, ProxyRepoPatch, SecretSettingKey};
use crate::error::{AppError, AppErrorPayload, AppResult, ErrorCode, IpcResult, ValidationIssue};
use crate::models::backup::{BackupRunInput, BackupState, RestoreTokenInput};
use crate::models::browser::{BrowserInfo, BrowserKindInput, BrowserPathInput, BrowserSource, BrowsersInfo};
use crate::models::common::{BrowserKind, BulkCountResult, IdInput, IdsInput, Language, OsName};
use crate::models::cookies::{
    BrowserCookie, CookieApplyMode, CookieExportInput, CookieExportResult, CookieExportTarget,
    CookieImportInput, CookieImportResult, CookieStatus, PickedCookieFile,
};
use crate::models::events::{
    CatalogChangedEvent, CatalogEntity, ExtensionsChangedEvent, FingerprintChangedEvent,
    ProfilesChangedEvent, ProxiesChangedEvent,
};
use crate::models::extension::{
    ExtensionAssignInput, ExtensionAssignResult, ExtensionAssignTarget, ExtensionCaptureInput,
    ExtensionCaptureResult, ExtensionConfigData, ExtensionDeleteInput, ExtensionDeleteResult,
    ExtensionFileKind, ExtensionIdInput, ExtensionImportFileInput, ExtensionImportResult,
    ExtensionImportStatus, ExtensionImportWebStoreInput, ExtensionPreferencesInput,
    ExtensionProfileStateInput, ExtensionReapplyInput, ExtensionReplaceInput,
    ExtensionSetConfigInput, ExtensionSetDefaultInput, ExtensionSource, ExtensionStorageArea,
};
use crate::models::fingerprint::{FingerprintConfig, FingerprintGenerateInput};
use crate::models::group_tag::{
    DeleteCatalogResult, Group, GroupInput, GroupPatch, GroupUpdateInput, Tag, TagInput, TagPatch,
    TagUpdateInput,
};
use crate::models::jobs::{JobCancelInput, JobKind};
use crate::models::profile::{
    AssignProxyInput, AssignProxyResult, BulkCreateInput, LaunchOptions, MoveToGroupInput,
    NewProfile, Profile, ProfileCreateInput, ProfileListInput, ProfileListItem, ProfileScope,
    ProfileUpdateInput, RuntimeActionFailure, RuntimeActionResult,
};
use crate::models::proxy::{
    ChangeIpUrlChange, PasswordChange, ProxyCheckOutcome, ProxyCheckProgress, ProxyCheckResult,
    ProxyCheckStatus, ProxyCreateInput, ProxyDeleteInput, ProxyDeleteResult, ProxyGeo,
    ProxyImportInput, ProxyImportLine, ProxyImportLineStatus, ProxyImportPreview,
    ProxyImportResult, ProxyLineError, ProxyParseImportInput, ProxyPassword, ProxyTestDraftInput,
    ProxyUpdateInput,
};
use crate::models::settings::{
    AppInfo, AppVersions, GeoIpTokenInput, GeoIpTokenStatus, ProfilesRootMoveInput,
    ProfilesRootPickInput, ProfilesRootPickTarget, SettingsPatch,
};
use crate::models::transfer::{
    TransferExportInput, TransferExportResult, TransferImportInput, TransferTokenInput,
    TransferUnlockInput,
};
use crate::proxy::checker::CancelToken;
use crate::proxy::forwarder::UpstreamProxy;
use crate::proxy::parser::{
    display_proxy, is_http_url, is_valid_proxy_host, parse_proxy_import_with_limit,
    proxy_endpoint, proxy_key,
};
use crate::proxy::rotate::{build_rotate_result, rotate_ip, RotateOptions};

const PROGRESS_INTERVAL_MS: u64 = 250;
const SYNC_QUOTA_BYTES: usize = 102_400;
const SYNC_QUOTA_BYTES_PER_ITEM: usize = 8_192;
const SYNC_MAX_ITEMS: usize = 512;

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CloudIdsOptionalInput {
    job_id: String,
    #[serde(default)]
    ids: Option<Vec<String>>,
}

fn validation_err(issues: Vec<ValidationIssue>) -> AppError {
    AppError::validation("Dados inválidos", issues)
}

fn single_issue(path: impl Into<String>, message: impl Into<String>) -> AppError {
    validation_err(vec![ValidationIssue {
        path: path.into(),
        message: message.into(),
    }])
}

fn parse_input<T: DeserializeOwned>(input: Value) -> AppResult<T> {
    serde_json::from_value(input).map_err(|err| {
        let msg = err.to_string();
        single_issue("", format!("invalidInput: {msg}"))
    })
}

fn validate_uuid(id: &str, path: &str) -> AppResult<()> {
    if Uuid::parse_str(id).is_err() {
        return Err(single_issue(path, "invalidId"));
    }
    Ok(())
}

fn validate_ids(ids: &[String]) -> AppResult<()> {
    if ids.is_empty() {
        return Err(single_issue("ids", "required"));
    }
    if ids.len() > LIMITS.ids_per_call_max {
        return Err(single_issue("ids", "tooMany"));
    }
    for (idx, id) in ids.iter().enumerate() {
        validate_uuid(id, &format!("ids.{idx}"))?;
    }
    Ok(())
}

fn validate_extension_id(id: &str, path: &str) -> AppResult<()> {
    if !is_extension_id(id) {
        return Err(single_issue(path, "invalidExtensionId"));
    }
    Ok(())
}

fn validate_color(color: &str, path: &str) -> AppResult<()> {
    let bytes = color.as_bytes();
    if bytes.len() != 7 || bytes[0] != b'#' || !bytes[1..].iter().all(u8::is_ascii_hexdigit) {
        return Err(single_issue(path, "invalidColor"));
    }
    Ok(())
}

fn validate_extra_arg(arg: &str, path: &str) -> AppResult<String> {
    let trimmed = arg.trim();
    let Some(rest) = trimmed.strip_prefix("--") else {
        return Err(single_issue(path, "invalidArg"));
    };
    let name_part = rest.split('=').next().unwrap_or("");
    let mut chars = name_part.chars();
    let valid_first = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let valid_rest = chars.all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !valid_first || !valid_rest {
        return Err(single_issue(path, "invalidArg"));
    }
    if is_reserved_arg(trimmed) {
        return Err(single_issue(path, "reservedArg"));
    }
    Ok(trimmed.to_string())
}

fn validate_launch_options(opts: &mut LaunchOptions) -> AppResult<()> {
    if opts.startup_urls.len() > LIMITS.startup_urls_max {
        return Err(single_issue("launchOptions.startupUrls", "tooMany"));
    }
    for (idx, url) in opts.startup_urls.iter().enumerate() {
        if !is_web_url(url) {
            return Err(single_issue(
                format!("launchOptions.startupUrls.{idx}"),
                "invalidUrl",
            ));
        }
    }
    if let Some(win) = &opts.window {
        if !(400..=7680).contains(&win.width) {
            return Err(single_issue("launchOptions.window.width", "outOfRange"));
        }
        if !(300..=4320).contains(&win.height) {
            return Err(single_issue("launchOptions.window.height", "outOfRange"));
        }
    }
    if opts.extra_args.len() > LIMITS.extra_args_max {
        return Err(single_issue("launchOptions.extraArgs", "tooMany"));
    }
    let mut cleaned = Vec::with_capacity(opts.extra_args.len());
    for (idx, arg) in opts.extra_args.iter().enumerate() {
        cleaned.push(validate_extra_arg(
            arg,
            &format!("launchOptions.extraArgs.{idx}"),
        )?);
    }
    opts.extra_args = filter_extra_args(&cleaned);
    Ok(())
}

fn normalize_host(raw: &str, path: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(single_issue(path, "required"));
    }
    if trimmed.chars().count() > 253 {
        return Err(single_issue(path, "tooLong"));
    }
    let unwrapped = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if !is_valid_proxy_host(unwrapped) {
        return Err(single_issue(path, "invalidHost"));
    }
    Ok(unwrapped.to_lowercase())
}

fn validate_proxy_port_raw(raw: &Value, path: &str) -> AppResult<u16> {
    let Some(num) = raw.get("port") else {
        return Err(single_issue(path, "invalidNumber"));
    };
    let Some(n) = num.as_i64() else {
        return Err(single_issue(path, "invalidNumber"));
    };
    if !(1..=65535).contains(&n) {
        return Err(single_issue(path, "outOfRange"));
    }
    Ok(n as u16)
}

fn parse_webstore_input(input: &str) -> Option<String> {
    let value = input.trim();
    if is_extension_id(&value.to_ascii_lowercase()) {
        return Some(value.to_ascii_lowercase());
    }
    let url = url::Url::parse(value).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if host != "chromewebstore.google.com" && host != "chrome.google.com" {
        return None;
    }
    if host == "chrome.google.com" && !url.pathname_or_empty().starts_with("/webstore/") {
        return None;
    }
    url.path_segments()?
        .find(|part| is_extension_id(part))
        .map(str::to_string)
}

trait UrlPathExt {
    fn pathname_or_empty(&self) -> &str;
}

impl UrlPathExt for url::Url {
    fn pathname_or_empty(&self) -> &str {
        self.path()
    }
}

fn parse_extension_config_json(
    text: &str,
    area: ExtensionStorageArea,
) -> Result<serde_json::Map<String, Value>, &'static str> {
    let val: Value = serde_json::from_str(text).map_err(|_| "invalidJson")?;
    let Some(obj) = val.as_object() else {
        return Err("jsonNotObject");
    };
    if obj.is_empty() {
        return Err("jsonEmpty");
    }
    if area == ExtensionStorageArea::Sync {
        if obj.len() > SYNC_MAX_ITEMS {
            return Err("syncQuota");
        }
        let mut total = 0usize;
        for (k, v) in obj {
            let v_str = serde_json::to_string(v).unwrap_or_default();
            let item_bytes = k.len() + v_str.len();
            if item_bytes > SYNC_QUOTA_BYTES_PER_ITEM {
                return Err("syncQuota");
            }
            total += item_bytes;
        }
        if total > SYNC_QUOTA_BYTES {
            return Err("syncQuota");
        }
    }
    Ok(obj.clone())
}

fn duplicate_name_error(entity: &str) -> AppError {
    AppError::with_details(
        ErrorCode::Conflict,
        format!("Nome já usado ({entity})"),
        json!({
            "field": "name",
            "reason": "duplicateName",
            "entity": entity,
        }),
    )
}

fn duplicate_endpoint_error() -> AppError {
    AppError::with_details(
        ErrorCode::Conflict,
        "Proxy já cadastrado",
        json!({
            "reason": "duplicateEndpoint",
            "entity": "proxy",
        }),
    )
}

fn trashed_error(id: &str) -> AppError {
    AppError::with_details(
        ErrorCode::Conflict,
        format!("Perfil está na lixeira: {id}"),
        json!({
            "reason": "trashed",
            "id": id,
        }),
    )
}

fn builtin_conflict() -> AppError {
    AppError::with_details(
        ErrorCode::Conflict,
        "A extensão Facet vem com o app e não pode ser excluída nem substituída",
        json!({ "reason": "builtinExtension" }),
    )
}

fn safe_file_name(name: &str, fallback: &str) -> String {
    let mut cleaned = String::new();
    for ch in name.chars() {
        if (ch as u32) < 32 || "<>:\"/\\|?*".contains(ch) {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    let sliced: String = trimmed.chars().take(80).collect();
    if sliced.is_empty() {
        fallback.to_string()
    } else {
        sliced
    }
}

fn write_file_atomic(path: &Path, data: &[u8]) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = PathBuf::from(format!("{}.{}.tmp", path.display(), Uuid::new_v4()));
    let res = (|| {
        fs::write(&tmp, data)?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn sequential_names(prefix: &str, count: usize, existing: &[String]) -> Vec<String> {
    let escaped = regex::escape(prefix);
    let re = regex::Regex::new(&format!(r"^{escaped} (\d+)$")).ok();
    let mut max = 0usize;
    if let Some(ref pattern) = re {
        for name in existing {
            if let Some(caps) = pattern.captures(name) {
                if let Some(m) = caps.get(1) {
                    if let Ok(num) = m.as_str().parse::<usize>() {
                        max = max.max(num);
                    }
                }
            }
        }
    }
    let width = (max + count).to_string().len().max(2);
    (0..count)
        .map(|i| format!("{prefix} {:0width$}", max + 1 + i, width = width))
        .collect()
}

fn clone_name(name: &str, existing: &HashSet<String>, language: Language) -> String {
    let re = regex::Regex::new(r"^(.*) \((?:cópia|copy|copia)(?: \d+)?\)$").unwrap();
    let root = re
        .captures(name)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        .unwrap_or(name);
    let suffix = match language {
        Language::PtBr => "cópia",
        Language::En => "copy",
        Language::Es => "copia",
    };
    let mut candidate = format!("{root} ({suffix})");
    let mut n = 2usize;
    while existing.contains(&candidate) {
        candidate = format!("{root} ({suffix} {n})");
        n += 1;
    }
    candidate
}

fn to_error_payload(err: AppError) -> AppErrorPayload {
    err.to_payload()
}

impl FacetContainer {
    pub async fn dispatch_invoke(&self, channel: &str, input: Value) -> IpcResult<Value> {
        let result = self.dispatch_inner(channel, input).await;
        IpcResult::from_result(result)
    }

    async fn dispatch_inner(&self, channel: &str, input: Value) -> AppResult<Value> {
        match channel {
            "app.getInfo" => {
                let info = AppInfo {
                    name: APP_NAME.to_string(),
                    version: APP_VERSION.to_string(),
                    stage: CURRENT_STAGE,
                    platform: platform_name().to_string(),
                    arch: arch_name().to_string(),
                    versions: AppVersions {
                        electron: "Tauri 2 (Rust)".to_string(),
                        chrome: self
                            .engine_product()
                            .unwrap_or_else(|| BROWSER_NAME_UNGOOGLED.to_string()),
                        node: "Rust Native".to_string(),
                        v8: "WebView".to_string(),
                    },
                    user_data_dir: self.paths.user_data.to_string_lossy().into_owned(),
                    is_packaged: self.is_packaged,
                    host_timezone: self.host_timezone.clone(),
                    preview_engine_major: PREVIEW_ENGINE_MAJOR,
                };
                Ok(serde_json::to_value(info)?)
            }

            "fingerprint.generate" => {
                let req: FingerprintGenerateInput = parse_input(input)?;
                if let Some(ref cur) = req.current {
                    validate_fingerprint_config(cur)?;
                }
                let caps = self.capabilities_or_preview();
                let usage = self.repos.profiles.fingerprint_usage()?;
                let fp = if req.fresh == Some(true) {
                    generate_fingerprint(req.os, &caps, None, req.current.as_ref(), Some(&usage))?
                } else {
                    generate_fingerprint(req.os, &caps, req.current.as_ref(), None, Some(&usage))?
                };
                Ok(serde_json::to_value(fp)?)
            }

            "fingerprint.session" => {
                let req: IdInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                let state = self.runtime.fingerprint_state(&req.id).await?;
                Ok(serde_json::to_value(state)?)
            }

            "browser.getInfo" => {
                let settings = self.repos.settings.load()?;
                let infos = BrowsersInfo {
                    default_browser: settings.default_browser,
                    browsers: vec![self.browser_info()],
                };
                Ok(serde_json::to_value(infos)?)
            }

            "browser.detect" => {
                let _req: BrowserKindInput = parse_input(input)?;
                let mut settings = self.repos.settings.load()?;
                if !settings.browser_paths.ungoogled.is_empty() {
                    settings.browser_paths.ungoogled.clear();
                    self.save_and_emit_settings(&settings)?;
                }
                let skip_download = std::env::var("FACET_TEST_BUNDLED_BROWSER")
                    .ok()
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("none"));
                let info = if resolve_executable(&self.paths, &settings, &self.resource_dirs).is_some() {
                    self.refresh_browser_detection().await
                } else if !skip_download {
                    match self.updater.ensure_installed(&settings).await {
                        Ok(resolved) => {
                            let info = self
                                .probe_resolved(&resolved.executable_path, resolved.source)
                                .await;
                            self.set_browser_info(info.clone());
                            self.emit_browsers_changed();
                            info
                        }
                        Err(err) => {
                            let info = BrowserInfo {
                                kind: BrowserKind::Ungoogled,
                                name: BROWSER_NAME_UNGOOGLED.to_string(),
                                available: false,
                                executable_path: None,
                                source: None,
                                product: None,
                                user_agent: None,
                                profiles_dir: self.current_root().to_string_lossy().into_owned(),
                                error: Some(err.message),
                                checking: false,
                                fingerprint_capabilities: None,
                            };
                            self.set_browser_info(info.clone());
                            self.emit_browsers_changed();
                            info
                        }
                    }
                } else {
                    self.refresh_browser_detection().await
                };
                Ok(serde_json::to_value(info)?)
            }

            "browser.validate" => {
                let req: BrowserPathInput = parse_input(input)?;
                let trimmed = req.path.trim();
                if trimmed.is_empty() {
                    return Err(single_issue("path", "required"));
                }
                if trimmed.chars().count() > 4096 {
                    return Err(single_issue("path", "tooLong"));
                }
                let info = self
                    .validate_custom_browser_path(trimmed)
                    .await?;
                Ok(serde_json::to_value(info)?)
            }

            "browser.selectExecutable" => {
                let _req: BrowserKindInput = parse_input(input)?;
                let exts: &[&str] = if cfg!(target_os = "windows") {
                    &["exe"]
                } else {
                    &[]
                };
                let Some(path) = self.dialogs.pick_open_file("Selecionar executável", exts) else {
                    return Ok(Value::Null);
                };
                let path_str = path.to_string_lossy().into_owned();
                let info = self.validate_custom_browser_path(&path_str).await?;
                Ok(serde_json::to_value(info)?)
            }

            "browser.openProfileFolder" => {
                let req: IdInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                let _ = self.require_profile(&req.id)?;
                let dir = self.files.lock().unwrap().directory(&req.id)?;
                if !dir.exists() {
                    return Err(AppError::not_found(
                        "A pasta será criada na primeira abertura",
                    ));
                }
                self.dialogs.open_in_file_manager(&dir)?;
                Ok(Value::Null)
            }

            "browser.updateStatus" => {
                Ok(serde_json::to_value(self.updater.status())?)
            }

            "browser.checkUpdate" => {
                let platform = TargetPlatform::current()?;
                let status = self.updater.check_for_updates(platform).await?;
                self.emit_update_progress();
                Ok(serde_json::to_value(status)?)
            }

            "browser.installUpdate" => {
                let platform = TargetPlatform::current()?;
                self.emit_update_progress();
                let resolved = self.updater.install_latest(platform).await?;
                let info = self
                    .probe_resolved(&resolved.executable_path, resolved.source)
                    .await;
                self.set_browser_info(info);
                self.emit_update_progress();
                self.emit_browsers_changed();
                Ok(serde_json::to_value(self.updater.status())?)
            }

            "settings.get" => {
                let settings = self.repos.settings.load()?;
                Ok(serde_json::to_value(settings)?)
            }

            "settings.update" => {
                let patch: SettingsPatch = parse_input(input)?;
                if let Some(ref start_page) = patch.start_page {
                    let trimmed = start_page.trim();
                    if trimmed.chars().count() > 2048 {
                        return Err(single_issue("startPage", "tooLong"));
                    }
                    if !trimmed.is_empty() && !is_http_url(trimmed) {
                        return Err(single_issue("startPage", "invalidUrl"));
                    }
                }
                if let Some(ref cloud) = patch.cloud {
                    validate_cloud_config(cloud)?;
                }
                if let Some(ref bp) = patch.browser_paths {
                    if bp.ungoogled.chars().count() > 4096 {
                        return Err(single_issue("browserPaths.ungoogled", "tooLong"));
                    }
                }
                if let Some(ref backup) = patch.backup {
                    if !(1..=LIMITS.backup_keep_max as u32).contains(&backup.keep) {
                        return Err(single_issue("backup.keep", "outOfRange"));
                    }
                }

                let before = self.repos.settings.load()?;
                let path_changed = patch
                    .browser_paths
                    .as_ref()
                    .is_some_and(|bp| bp.ungoogled != before.browser_paths.ungoogled);

                if path_changed {
                    let new_path = patch
                        .browser_paths
                        .as_ref()
                        .map(|bp| bp.ungoogled.trim())
                        .unwrap_or("");
                    if !new_path.is_empty() {
                        let info = self.probe_resolved(Path::new(new_path), BrowserSource::Custom).await;
                        if !info.available {
                            return Err(AppError::new(
                                ErrorCode::BrowserNotFound,
                                info.error.unwrap_or_else(|| "Executável inválido".to_string()),
                            ));
                        }
                    }
                }

                let next = self.repos.settings.patch(&patch)?;
                self.updater.set_auto_update(next.browser_auto_update);
                self.emit_event("settings.changed", &next);
                if path_changed {
                    let _ = self.refresh_browser_detection().await;
                }
                Ok(serde_json::to_value(next)?)
            }

            "settings.getGeoIpToken" => {
                let configured = self
                    .repos
                    .secret_settings
                    .has(SecretSettingKey::GeoIpToken)?;
                Ok(serde_json::to_value(GeoIpTokenStatus { configured })?)
            }

            "settings.setGeoIpToken" => {
                let req: GeoIpTokenInput = parse_input(input)?;
                let cleaned = req
                    .token
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty());
                if let Some(ref t) = cleaned {
                    if t.chars().count() > 200 {
                        return Err(single_issue("token", "tooLong"));
                    }
                }
                self.repos
                    .secret_settings
                    .set(SecretSettingKey::GeoIpToken, cleaned.as_deref())?;
                if let Ok(mut guard) = self.geo_ip_token_cache.lock() {
                    *guard = Some(cleaned);
                }
                let configured = self
                    .repos
                    .secret_settings
                    .has(SecretSettingKey::GeoIpToken)?;
                Ok(serde_json::to_value(GeoIpTokenStatus { configured })?)
            }

            "profiles.list" => {
                let req: ProfileListInput = parse_input(input)?;
                let items = self.list_profile_items(req.scope)?;
                Ok(serde_json::to_value(items)?)
            }

            "profiles.get" => {
                let req: IdInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                let profile = self.require_profile(&req.id)?;
                Ok(serde_json::to_value(profile)?)
            }

            "profiles.create" => {
                let mut req: ProfileCreateInput = parse_input(input)?;
                req.name = req.name.trim().to_string();
                if req.name.is_empty() {
                    return Err(single_issue("name", "required"));
                }
                if req.name.chars().count() > LIMITS.name_max {
                    return Err(single_issue("name", "tooLong"));
                }
                if req.notes.chars().count() > LIMITS.notes_max {
                    return Err(single_issue("notes", "tooLong"));
                }
                if let Some(ref gid) = req.group_id {
                    validate_uuid(gid, "groupId")?;
                }
                if let Some(ref pid) = req.proxy_id {
                    validate_uuid(pid, "proxyId")?;
                }
                if req.tag_ids.len() > LIMITS.tags_per_profile_max {
                    return Err(single_issue("tagIds", "tooMany"));
                }
                for (i, tid) in req.tag_ids.iter().enumerate() {
                    validate_uuid(tid, &format!("tagIds.{i}"))?;
                }
                if let Some(ref color) = req.color {
                    validate_color(color, "color")?;
                }
                validate_launch_options(&mut req.launch_options)?;

                let extension_ids = match req.extension_ids {
                    Some(ids) => {
                        if ids.len() > LIMITS.extensions_per_profile_max {
                            return Err(single_issue("extensionIds", "tooMany"));
                        }
                        for (i, eid) in ids.iter().enumerate() {
                            validate_extension_id(eid, &format!("extensionIds.{i}"))?;
                        }
                        unique_strings(&ids)
                    }
                    None => self.repos.extensions.default_ids()?,
                };

                self.assert_profile_references(
                    req.group_id.as_deref(),
                    req.proxy_id.as_deref(),
                    &req.tag_ids,
                    &extension_ids,
                )?;

                let settings = self.repos.settings.load()?;
                let browser = req.browser.unwrap_or(settings.default_browser);
                let now = Utc::now().timestamp_millis();
                let usage = self.repos.profiles.fingerprint_usage()?;

                let fp = match req.fingerprint {
                    Some(fp) => {
                        validate_fingerprint_config(&fp)?;
                        self.normalize_profile_fp(&fp, req.proxy_id.as_deref())?
                    }
                    None => self.default_profile_fp(req.os, req.proxy_id.as_deref(), &usage)?,
                };

                let new_profile = NewProfile {
                    id: Uuid::new_v4().to_string(),
                    name: req.name,
                    group_id: req.group_id,
                    proxy_id: req.proxy_id,
                    tag_ids: unique_strings(&req.tag_ids),
                    extension_ids,
                    color: req.color,
                    notes: req.notes,
                    browser,
                    os: fp.os,
                    user_agent: fp.user_agent.clone(),
                    fingerprint: fp,
                    launch_options: req.launch_options,
                    last_opened_at: None,
                    last_closed_at: None,
                    open_count: 0,
                    deleted_at: None,
                    created_at: now,
                    updated_at: now,
                };
                let created = self
                    .repos
                    .profiles
                    .insert_many(&[new_profile])?
                    .into_iter()
                    .next()
                    .ok_or_else(|| AppError::internal("Perfil não foi gravado"))?;
                self.emit_profiles_and_fp(&[created.clone()]);
                Ok(serde_json::to_value(created)?)
            }

            "profiles.bulkCreate" => {
                let mut req: BulkCreateInput = parse_input(input)?;
                if req.count < 1 || req.count > LIMITS.bulk_create_max {
                    return Err(single_issue("count", "outOfRange"));
                }
                req.name_prefix = req.name_prefix.trim().to_string();
                if req.name_prefix.is_empty() {
                    return Err(single_issue("namePrefix", "required"));
                }
                if req.name_prefix.chars().count() > LIMITS.bulk_prefix_max {
                    return Err(single_issue("namePrefix", "tooLong"));
                }
                if let Some(ref gid) = req.group_id {
                    validate_uuid(gid, "groupId")?;
                }
                if let Some(ref pid) = req.proxy_id {
                    validate_uuid(pid, "proxyId")?;
                }
                if req.tag_ids.len() > LIMITS.tags_per_profile_max {
                    return Err(single_issue("tagIds", "tooMany"));
                }
                for (i, tid) in req.tag_ids.iter().enumerate() {
                    validate_uuid(tid, &format!("tagIds.{i}"))?;
                }
                if let Some(ref urls) = req.startup_urls {
                    if urls.len() > LIMITS.startup_urls_max {
                        return Err(single_issue("startupUrls", "tooMany"));
                    }
                    for (i, u) in urls.iter().enumerate() {
                        if !is_web_url(u) {
                            return Err(single_issue(format!("startupUrls.{i}"), "invalidUrl"));
                        }
                    }
                }

                self.assert_profile_references(
                    req.group_id.as_deref(),
                    req.proxy_id.as_deref(),
                    &req.tag_ids,
                    &[],
                )?;

                let existing_names: Vec<String> = self
                    .repos
                    .profiles
                    .list(ProfileScope::Active)?
                    .into_iter()
                    .map(|p| p.name)
                    .collect();
                let names = sequential_names(&req.name_prefix, req.count, &existing_names);
                let now = Utc::now().timestamp_millis();
                let extension_ids = self.repos.extensions.default_ids()?;
                let mut usage = self.repos.profiles.fingerprint_usage()?;
                let settings = self.repos.settings.load()?;
                let browser = req.browser.unwrap_or(settings.default_browser);
                let startup_urls = req.startup_urls.unwrap_or_default();
                let unique_tags = unique_strings(&req.tag_ids);

                let mut drafts = Vec::with_capacity(names.len());
                for name in names {
                    let fp = self.default_profile_fp(req.os, req.proxy_id.as_deref(), &usage)?;
                    crate::browser::fingerprint::track_fingerprint(&mut usage, &fp);
                    drafts.push(NewProfile {
                        id: Uuid::new_v4().to_string(),
                        name,
                        group_id: req.group_id.clone(),
                        proxy_id: req.proxy_id.clone(),
                        tag_ids: unique_tags.clone(),
                        extension_ids: extension_ids.clone(),
                        color: None,
                        notes: String::new(),
                        browser,
                        os: fp.os,
                        user_agent: fp.user_agent.clone(),
                        fingerprint: fp,
                        launch_options: LaunchOptions {
                            startup_urls: startup_urls.clone(),
                            window: None,
                            restore_tabs: false,
                            extra_args: Vec::new(),
                        },
                        last_opened_at: None,
                        last_closed_at: None,
                        open_count: 0,
                        deleted_at: None,
                        created_at: now,
                        updated_at: now,
                    });
                }

                let created = self.repos.profiles.insert_many(&drafts)?;
                self.emit_profiles_and_fp(&created);
                let items: Vec<ProfileListItem> =
                    created.into_iter().map(|p| p.to_list_item()).collect();
                Ok(serde_json::to_value(items)?)
            }

            "profiles.update" => {
                let mut req: ProfileUpdateInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                let current = self.require_active_profile(&req.id)?;

                if let Some(ref mut name) = req.patch.name {
                    *name = name.trim().to_string();
                    if name.is_empty() {
                        return Err(single_issue("patch.name", "required"));
                    }
                    if name.chars().count() > LIMITS.name_max {
                        return Err(single_issue("patch.name", "tooLong"));
                    }
                }
                if let Some(ref notes) = req.patch.notes {
                    if notes.chars().count() > LIMITS.notes_max {
                        return Err(single_issue("patch.notes", "tooLong"));
                    }
                }
                if let Some(Some(ref gid)) = req.patch.group_id {
                    validate_uuid(gid, "patch.groupId")?;
                }
                if let Some(Some(ref pid)) = req.patch.proxy_id {
                    validate_uuid(pid, "patch.proxyId")?;
                }
                if let Some(ref tids) = req.patch.tag_ids {
                    if tids.len() > LIMITS.tags_per_profile_max {
                        return Err(single_issue("patch.tagIds", "tooMany"));
                    }
                    for (i, tid) in tids.iter().enumerate() {
                        validate_uuid(tid, &format!("patch.tagIds.{i}"))?;
                    }
                }
                if let Some(Some(ref color)) = req.patch.color {
                    validate_color(color, "patch.color")?;
                }
                if let Some(ref mut lo) = req.patch.launch_options {
                    validate_launch_options(lo)?;
                }
                if let Some(ref eids) = req.patch.extension_ids {
                    if eids.len() > LIMITS.extensions_per_profile_max {
                        return Err(single_issue("patch.extensionIds", "tooMany"));
                    }
                    for (i, eid) in eids.iter().enumerate() {
                        validate_extension_id(eid, &format!("patch.extensionIds.{i}"))?;
                    }
                }
                if let Some(ref fp) = req.patch.fingerprint {
                    validate_fingerprint_config(fp)?;
                }

                let group_ref = match &req.patch.group_id {
                    Some(Some(gid)) => Some(gid.as_str()),
                    _ => None,
                };
                let proxy_ref = match &req.patch.proxy_id {
                    Some(Some(pid)) => Some(pid.as_str()),
                    _ => None,
                };
                self.assert_profile_references(
                    group_ref,
                    proxy_ref,
                    req.patch.tag_ids.as_deref().unwrap_or(&[]),
                    req.patch.extension_ids.as_deref().unwrap_or(&[]),
                )?;

                let now = Utc::now().timestamp_millis();
                let mut db_patch = ProfileDbPatch {
                    name: req.patch.name.clone(),
                    group_id: req.patch.group_id.clone(),
                    proxy_id: req.patch.proxy_id.clone(),
                    tag_ids: req.patch.tag_ids.as_ref().map(|t| unique_strings(t)),
                    extension_ids: req.patch.extension_ids.as_ref().map(|e| unique_strings(e)),
                    color: req.patch.color.clone(),
                    notes: req.patch.notes.clone(),
                    browser: req.patch.browser,
                    launch_options: req.patch.launch_options.clone(),
                    updated_at: Some(now),
                    ..Default::default()
                };

                let browser_changed = req
                    .patch
                    .browser
                    .is_some_and(|b| b != current.browser);
                let os_changed = req.patch.os.is_some_and(|o| o != current.os);
                if req.patch.fingerprint.is_some()
                    || req.patch.os.is_some()
                    || req.patch.proxy_id.is_some()
                    || browser_changed
                {
                    let caps = self.capabilities_or_preview();
                    let mut fp = req
                        .patch
                        .fingerprint
                        .clone()
                        .unwrap_or_else(|| current.fingerprint.clone());
                    if req.patch.fingerprint.is_none() && os_changed {
                        let target_os = req.patch.os.unwrap();
                        let usage = self.repos.profiles.fingerprint_usage()?;
                        fp = generate_fingerprint(
                            target_os,
                            &caps,
                            None,
                            Some(&fp),
                            Some(&usage),
                        )?;
                    }
                    let effective_proxy = match &req.patch.proxy_id {
                        Some(opt) => opt.as_deref(),
                        None => current.proxy_id.as_deref(),
                    };
                    let normalized = self.normalize_profile_fp(&fp, effective_proxy)?;
                    db_patch.os = Some(normalized.os);
                    db_patch.user_agent = Some(normalized.user_agent.clone());
                    db_patch.fingerprint = Some(normalized);
                }

                let updated = self.repos.profiles.update(&req.id, &db_patch)?;
                self.emit_profiles_and_fp(&[updated.clone()]);
                if req
                    .patch
                    .name
                    .as_ref()
                    .is_some_and(|n| n != &current.name)
                {
                    self.runtime.refresh_identity(&req.id).await;
                }
                Ok(serde_json::to_value(updated)?)
            }

            "profiles.clone" => {
                let req: IdInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                let source = self.require_active_profile(&req.id)?;
                let existing_names: HashSet<String> = self
                    .repos
                    .profiles
                    .list(ProfileScope::Active)?
                    .into_iter()
                    .map(|p| p.name)
                    .collect();
                let settings = self.repos.settings.load()?;
                let caps = self.capabilities_or_preview();
                let fp = if source.fingerprint.mode
                    == crate::models::fingerprint::FingerprintMode::Emulated
                {
                    let usage = self.repos.profiles.fingerprint_usage()?;
                    let gen = generate_fingerprint(
                        source.os,
                        &caps,
                        Some(&source.fingerprint),
                        None,
                        Some(&usage),
                    )?;
                    self.normalize_profile_fp(&gen, source.proxy_id.as_deref())?
                } else {
                    self.normalize_profile_fp(&source.fingerprint, source.proxy_id.as_deref())?
                };
                let now = Utc::now().timestamp_millis();
                let copy = NewProfile {
                    id: Uuid::new_v4().to_string(),
                    name: clone_name(&source.name, &existing_names, settings.language),
                    group_id: source.group_id,
                    proxy_id: source.proxy_id,
                    tag_ids: source.tag_ids,
                    extension_ids: source.extension_ids,
                    color: source.color,
                    notes: source.notes,
                    browser: source.browser,
                    os: fp.os,
                    user_agent: fp.user_agent.clone(),
                    fingerprint: fp,
                    launch_options: source.launch_options,
                    last_opened_at: None,
                    last_closed_at: None,
                    open_count: 0,
                    deleted_at: None,
                    created_at: now,
                    updated_at: now,
                };
                let inserted = self
                    .repos
                    .profiles
                    .insert_many(&[copy])?
                    .into_iter()
                    .next()
                    .ok_or_else(|| AppError::internal("Cópia não foi gravada"))?;
                self.emit_profiles_and_fp(&[inserted.clone()]);
                Ok(serde_json::to_value(inserted)?)
            }

            "profiles.moveToGroup" => {
                let req: MoveToGroupInput = parse_input(input)?;
                validate_ids(&req.ids)?;
                if let Some(ref gid) = req.group_id {
                    validate_uuid(gid, "groupId")?;
                }
                self.assert_profile_references(req.group_id.as_deref(), None, &[], &[])?;
                let active_ids: Vec<String> = self
                    .repos
                    .profiles
                    .get_many(&req.ids)?
                    .into_iter()
                    .filter(|p| p.deleted_at.is_none())
                    .map(|p| p.id)
                    .collect();
                let updated = self.repos.profiles.update_many(
                    &active_ids,
                    &ProfileDbPatch {
                        group_id: Some(req.group_id),
                        updated_at: Some(Utc::now().timestamp_millis()),
                        ..Default::default()
                    },
                )?;
                self.emit_profiles_and_fp(&updated);
                let items: Vec<ProfileListItem> =
                    updated.into_iter().map(|p| p.to_list_item()).collect();
                Ok(serde_json::to_value(items)?)
            }

            "profiles.assignProxy" => {
                let req: AssignProxyInput = parse_input(input)?;
                validate_ids(&req.ids)?;
                if let Some(ref pid) = req.proxy_id {
                    validate_uuid(pid, "proxyId")?;
                }
                self.assert_profile_references(None, req.proxy_id.as_deref(), &[], &[])?;
                let proxy = match req.proxy_id.as_deref() {
                    Some(pid) => self.repos.proxies.get(pid)?,
                    None => None,
                };
                let proxy_geo = proxy.as_ref().map(|p| ProxyGeo {
                    country_code: p.country_code.clone(),
                    country_name: p.country_name.clone(),
                    region: p.region.clone(),
                    city: p.city.clone(),
                    timezone: p.timezone.clone(),
                    latitude: p.latitude,
                    longitude: p.longitude,
                });
                let host = self.host_locale();
                let now = Utc::now().timestamp_millis();
                let targets: Vec<Profile> = self
                    .repos
                    .profiles
                    .get_many(&req.ids)?
                    .into_iter()
                    .filter(|p| p.deleted_at.is_none())
                    .collect();

                let mut updated = Vec::with_capacity(targets.len());
                for profile in targets {
                    let next_fp = sync_fingerprint(&profile.fingerprint, proxy_geo.as_ref(), &host);
                    let saved = self.repos.profiles.update(
                        &profile.id,
                        &ProfileDbPatch {
                            proxy_id: Some(req.proxy_id.clone()),
                            fingerprint: Some(next_fp),
                            updated_at: Some(now),
                            ..Default::default()
                        },
                    )?;
                    updated.push(saved);
                }
                self.emit_profiles_and_fp(&updated);

                if let Some(p) = proxy {
                    if p.country_code.is_none() && !updated.is_empty() {
                        let container = Arc::new(());
                        let _ = container;
                        // Background proxy geo check when unassigned proxy lacks country info
                        let pid_bg = p.id.clone();
                        let repos_bg = self.repos.clone();
                        let checker_bg = self.checker.clone();
                        let limiter_bg = self.limiter.clone();
                        let emit_bg = self.emit.clone();
                        tokio::spawn(async move {
                            if let (Ok(Some(pr)), Ok(Some(sec))) =
                                (repos_bg.proxies.get(&pid_bg), repos_bg.proxies.secrets(&pid_bg))
                            {
                                let up = UpstreamProxy::new(
                                    pr.id,
                                    pr.proxy_type,
                                    pr.host,
                                    pr.port,
                                    pr.username,
                                    sec.password,
                                    sec.change_ip_url,
                                );
                                if let Ok(outcome) =
                                    limiter_bg.run(None, || checker_bg.check(&up, None)).await
                                {
                                    if let Ok(saved) = repos_bg.proxies.save_check(&pid_bg, &outcome) {
                                        if let Ok(val) = serde_json::to_value(&ProxiesChangedEvent {
                                            upserted: vec![saved],
                                            removed_ids: Vec::new(),
                                        }) {
                                            emit_bg("proxies.changed", val);
                                        }
                                    }
                                }
                            }
                        });
                    }
                }

                let running_ids: Vec<String> = updated
                    .iter()
                    .filter(|p| self.runtime.status(&p.id).is_active())
                    .map(|p| p.id.clone())
                    .collect();
                let res = AssignProxyResult {
                    updated: updated.into_iter().map(|p| p.to_list_item()).collect(),
                    running_ids,
                };
                Ok(serde_json::to_value(res)?)
            }

            "profiles.trash" => {
                let req: IdsInput = parse_input(input)?;
                validate_ids(&req.ids)?;
                let mut count = 0usize;
                for id in unique_strings(&req.ids) {
                    let Some(existing) = self.repos.profiles.get(&id)? else {
                        continue;
                    };
                    if existing.deleted_at.is_some() {
                        continue;
                    }
                    self.runtime.stop(&id).await?;
                    if self.runtime.status(&id).is_active() {
                        return Err(AppError::new(
                            ErrorCode::ProfileRunning,
                            "O perfil ainda está aberto",
                        ));
                    }
                    let Some(cur) = self.repos.profiles.get(&id)? else {
                        continue;
                    };
                    if cur.deleted_at.is_some() {
                        continue;
                    }
                    let now = Utc::now().timestamp_millis();
                    let updated = self.repos.profiles.update(
                        &id,
                        &ProfileDbPatch {
                            deleted_at: Some(Some(now)),
                            updated_at: Some(now),
                            ..Default::default()
                        },
                    )?;
                    self.emit_event(
                        "profiles.changed",
                        &ProfilesChangedEvent {
                            upserted: vec![updated.to_list_item()],
                            removed_ids: Vec::new(),
                        },
                    );
                    count += 1;
                }
                Ok(serde_json::to_value(BulkCountResult { count })?)
            }

            "profiles.restore" => {
                let req: IdsInput = parse_input(input)?;
                validate_ids(&req.ids)?;
                let trashed_ids: Vec<String> = self
                    .repos
                    .profiles
                    .get_many(&req.ids)?
                    .into_iter()
                    .filter(|p| p.deleted_at.is_some())
                    .map(|p| p.id)
                    .collect();
                let updated = self.repos.profiles.update_many(
                    &trashed_ids,
                    &ProfileDbPatch {
                        deleted_at: Some(None),
                        updated_at: Some(Utc::now().timestamp_millis()),
                        ..Default::default()
                    },
                )?;
                let count = updated.len();
                self.emit_event(
                    "profiles.changed",
                    &ProfilesChangedEvent {
                        upserted: updated.into_iter().map(|p| p.to_list_item()).collect(),
                        removed_ids: Vec::new(),
                    },
                );
                Ok(serde_json::to_value(BulkCountResult { count })?)
            }

            "profiles.deletePermanently" => {
                let req: IdsInput = parse_input(input)?;
                validate_ids(&req.ids)?;
                let res = self.delete_profiles_permanently(&req.ids).await?;
                Ok(serde_json::to_value(res)?)
            }

            "profiles.emptyTrash" => {
                let trash_ids: Vec<String> = self
                    .repos
                    .profiles
                    .list(ProfileScope::Trash)?
                    .into_iter()
                    .map(|p| p.id)
                    .collect();
                let res = self.delete_profiles_permanently(&trash_ids).await?;
                Ok(serde_json::to_value(res)?)
            }

            "groups.list" => {
                let mut groups = self.repos.groups.list()?;
                groups.sort_by(|a, b| a.sort_order.cmp(&b.sort_order).then_with(|| a.name.cmp(&b.name)));
                Ok(serde_json::to_value(groups)?)
            }

            "groups.create" => {
                let mut req: GroupInput = parse_input(input)?;
                req.name = req.name.trim().to_string();
                if req.name.is_empty() {
                    return Err(single_issue("name", "required"));
                }
                if req.name.chars().count() > LIMITS.group_name_max {
                    return Err(single_issue("name", "tooLong"));
                }
                validate_color(&req.color, "color")?;
                if self.repos.groups.find_by_name(&req.name)?.is_some() {
                    return Err(duplicate_name_error("group"));
                }
                let sort_order = self
                    .repos
                    .groups
                    .list()?
                    .iter()
                    .map(|g| g.sort_order)
                    .max()
                    .unwrap_or(-1)
                    + 1;
                let now = Utc::now().timestamp_millis();
                let group = Group {
                    id: Uuid::new_v4().to_string(),
                    name: req.name,
                    color: req.color,
                    sort_order,
                    created_at: now,
                    updated_at: now,
                };
                self.repos.groups.insert(&group)?;
                self.emit_event(
                    "catalog.changed",
                    &CatalogChangedEvent {
                        entity: CatalogEntity::Groups,
                    },
                );
                Ok(serde_json::to_value(group)?)
            }

            "groups.update" => {
                let mut req: GroupUpdateInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                if self.repos.groups.get(&req.id)?.is_none() {
                    return Err(AppError::not_found(format!(
                        "Grupo não encontrado: {}",
                        req.id
                    )));
                }
                if let Some(ref mut name) = req.patch.name {
                    *name = name.trim().to_string();
                    if name.is_empty() {
                        return Err(single_issue("patch.name", "required"));
                    }
                    if name.chars().count() > LIMITS.group_name_max {
                        return Err(single_issue("patch.name", "tooLong"));
                    }
                    if let Some(other) = self.repos.groups.find_by_name(name)? {
                        if other.id != req.id {
                            return Err(duplicate_name_error("group"));
                        }
                    }
                }
                if let Some(ref color) = req.patch.color {
                    validate_color(color, "patch.color")?;
                }
                let updated = self.repos.groups.update(
                    &req.id,
                    &GroupPatch {
                        name: req.patch.name,
                        color: req.patch.color,
                        sort_order: req.patch.sort_order,
                        updated_at: None,
                    },
                    Utc::now().timestamp_millis(),
                )?;
                self.emit_event(
                    "catalog.changed",
                    &CatalogChangedEvent {
                        entity: CatalogEntity::Groups,
                    },
                );
                Ok(serde_json::to_value(updated)?)
            }

            "groups.delete" => {
                let req: IdInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                if self.repos.groups.get(&req.id)?.is_none() {
                    return Err(AppError::not_found(format!(
                        "Grupo não encontrado: {}",
                        req.id
                    )));
                }
                let affected = self
                    .repos
                    .profiles
                    .clear_group(&req.id, Utc::now().timestamp_millis())?;
                self.repos.groups.delete(&req.id)?;
                self.emit_event(
                    "catalog.changed",
                    &CatalogChangedEvent {
                        entity: CatalogEntity::Groups,
                    },
                );
                if !affected.is_empty() {
                    self.emit_event(
                        "profiles.changed",
                        &ProfilesChangedEvent {
                            upserted: affected.iter().map(|p| p.to_list_item()).collect(),
                            removed_ids: Vec::new(),
                        },
                    );
                }
                Ok(serde_json::to_value(DeleteCatalogResult {
                    affected_profiles: affected.len(),
                })?)
            }

            "tags.list" => {
                let mut tags = self.repos.tags.list()?;
                tags.sort_by(|a, b| a.name.cmp(&b.name));
                Ok(serde_json::to_value(tags)?)
            }

            "tags.create" => {
                let mut req: TagInput = parse_input(input)?;
                req.name = req.name.trim().to_string();
                if req.name.is_empty() {
                    return Err(single_issue("name", "required"));
                }
                if req.name.chars().count() > LIMITS.tag_name_max {
                    return Err(single_issue("name", "tooLong"));
                }
                validate_color(&req.color, "color")?;
                if self.repos.tags.find_by_name(&req.name)?.is_some() {
                    return Err(duplicate_name_error("tag"));
                }
                let tag = Tag {
                    id: Uuid::new_v4().to_string(),
                    name: req.name,
                    color: req.color,
                    created_at: Utc::now().timestamp_millis(),
                };
                self.repos.tags.insert(&tag)?;
                self.emit_event(
                    "catalog.changed",
                    &CatalogChangedEvent {
                        entity: CatalogEntity::Tags,
                    },
                );
                Ok(serde_json::to_value(tag)?)
            }

            "tags.update" => {
                let mut req: TagUpdateInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                if self.repos.tags.get(&req.id)?.is_none() {
                    return Err(AppError::not_found(format!(
                        "Tag não encontrada: {}",
                        req.id
                    )));
                }
                if let Some(ref mut name) = req.patch.name {
                    *name = name.trim().to_string();
                    if name.is_empty() {
                        return Err(single_issue("patch.name", "required"));
                    }
                    if name.chars().count() > LIMITS.tag_name_max {
                        return Err(single_issue("patch.name", "tooLong"));
                    }
                    if let Some(other) = self.repos.tags.find_by_name(name)? {
                        if other.id != req.id {
                            return Err(duplicate_name_error("tag"));
                        }
                    }
                }
                if let Some(ref color) = req.patch.color {
                    validate_color(color, "patch.color")?;
                }
                let updated = self.repos.tags.update(
                    &req.id,
                    &TagPatch {
                        name: req.patch.name,
                        color: req.patch.color,
                    },
                )?;
                self.emit_event(
                    "catalog.changed",
                    &CatalogChangedEvent {
                        entity: CatalogEntity::Tags,
                    },
                );
                Ok(serde_json::to_value(updated)?)
            }

            "tags.delete" => {
                let req: IdInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                if self.repos.tags.get(&req.id)?.is_none() {
                    return Err(AppError::not_found(format!(
                        "Tag não encontrada: {}",
                        req.id
                    )));
                }
                let affected = self
                    .repos
                    .profiles
                    .clear_tag(&req.id, Utc::now().timestamp_millis())?;
                self.repos.tags.delete(&req.id)?;
                self.emit_event(
                    "catalog.changed",
                    &CatalogChangedEvent {
                        entity: CatalogEntity::Tags,
                    },
                );
                if !affected.is_empty() {
                    self.emit_event(
                        "profiles.changed",
                        &ProfilesChangedEvent {
                            upserted: affected.iter().map(|p| p.to_list_item()).collect(),
                            removed_ids: Vec::new(),
                        },
                    );
                }
                Ok(serde_json::to_value(DeleteCatalogResult {
                    affected_profiles: affected.len(),
                })?)
            }

            "proxies.list" => {
                let mut list = self.repos.proxies.list()?;
                list.sort_by(|a, b| {
                    a.country_code
                        .as_deref()
                        .unwrap_or("ZZ")
                        .cmp(b.country_code.as_deref().unwrap_or("ZZ"))
                        .then_with(|| a.host.cmp(&b.host))
                });
                Ok(serde_json::to_value(list)?)
            }

            "proxies.get" => {
                let req: IdInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                let proxy = self.require_proxy(&req.id)?;
                Ok(serde_json::to_value(proxy)?)
            }

            "proxies.getPassword" => {
                let req: IdInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                let _ = self.require_proxy(&req.id)?;
                let password = self
                    .repos
                    .proxies
                    .secrets(&req.id)?
                    .and_then(|s| s.password);
                Ok(serde_json::to_value(ProxyPassword { password })?)
            }

            "proxies.create" => {
                let port = validate_proxy_port_raw(&input, "port")?;
                let mut req: ProxyCreateInput = parse_input(input)?;
                req.port = port;
                req.name = req.name.trim().to_string();
                if req.name.chars().count() > LIMITS.proxy_name_max {
                    return Err(single_issue("name", "tooLong"));
                }
                req.host = normalize_host(&req.host, "host")?;
                if req.username.chars().count() > LIMITS.proxy_credential_max {
                    return Err(single_issue("username", "tooLong"));
                }
                if req.password.chars().count() > LIMITS.proxy_credential_max {
                    return Err(single_issue("password", "tooLong"));
                }
                req.change_ip_url = req.change_ip_url.trim().to_string();
                if req.change_ip_url.chars().count() > LIMITS.proxy_change_url_max {
                    return Err(single_issue("changeIpUrl", "tooLong"));
                }
                if !req.change_ip_url.is_empty() && !is_http_url(&req.change_ip_url) {
                    return Err(single_issue("changeIpUrl", "invalidUrl"));
                }
                if req.notes.chars().count() > LIMITS.notes_max {
                    return Err(single_issue("notes", "tooLong"));
                }
                if !req.password.is_empty() && req.username.is_empty() {
                    return Err(single_issue("password", "passwordWithoutUser"));
                }
                let endpoint = ProxyEndpoint {
                    proxy_type: req.proxy_type,
                    host: req.host.clone(),
                    port: req.port,
                    username: req.username.clone(),
                };
                if self.repos.proxies.find_by_endpoint(&endpoint)?.is_some() {
                    return Err(duplicate_endpoint_error());
                }

                let now = Utc::now().timestamp_millis();
                let created = self
                    .repos
                    .proxies
                    .insert_many(&[NewProxy {
                        id: Uuid::new_v4().to_string(),
                        name: if req.name.is_empty() {
                            None
                        } else {
                            Some(req.name)
                        },
                        proxy_type: req.proxy_type,
                        host: req.host,
                        port: req.port,
                        username: req.username,
                        password: if req.password.is_empty() {
                            None
                        } else {
                            Some(req.password)
                        },
                        change_ip_url: if req.change_ip_url.is_empty() {
                            None
                        } else {
                            Some(req.change_ip_url)
                        },
                        notes: req.notes,
                        created_at: now,
                        updated_at: now,
                    }])?
                    .into_iter()
                    .next()
                    .ok_or_else(|| AppError::internal("Proxy não foi gravado"))?;

                self.emit_event(
                    "proxies.changed",
                    &ProxiesChangedEvent {
                        upserted: vec![created.clone()],
                        removed_ids: Vec::new(),
                    },
                );
                Ok(serde_json::to_value(created)?)
            }

            "proxies.update" => {
                if let Some(patch_obj) = input.get("patch").and_then(Value::as_object) {
                    if patch_obj.contains_key("port") {
                        let _ = validate_proxy_port_raw(
                            input.get("patch").unwrap(),
                            "patch.port",
                        )?;
                    }
                }
                let mut req: ProxyUpdateInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                let current = self.require_proxy(&req.id)?;

                let mut repo_patch = ProxyRepoPatch {
                    updated_at: Utc::now().timestamp_millis(),
                    ..Default::default()
                };
                if let Some(ref mut name) = req.patch.name {
                    let trimmed = name.trim().to_string();
                    if trimmed.chars().count() > LIMITS.proxy_name_max {
                        return Err(single_issue("patch.name", "tooLong"));
                    }
                    repo_patch.name = Some(if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed)
                    });
                }
                if let Some(t) = req.patch.proxy_type {
                    repo_patch.proxy_type = Some(t);
                }
                if let Some(ref h) = req.patch.host {
                    repo_patch.host = Some(normalize_host(h, "patch.host")?);
                }
                if let Some(p) = req.patch.port {
                    repo_patch.port = Some(p);
                }
                if let Some(ref u) = req.patch.username {
                    if u.chars().count() > LIMITS.proxy_credential_max {
                        return Err(single_issue("patch.username", "tooLong"));
                    }
                    repo_patch.username = Some(u.clone());
                }
                if let Some(ref n) = req.patch.notes {
                    if n.chars().count() > LIMITS.notes_max {
                        return Err(single_issue("patch.notes", "tooLong"));
                    }
                    repo_patch.notes = Some(n.clone());
                }
                let password_opt = match req.patch.password {
                    None | Some(PasswordChange::Keep) => None,
                    Some(PasswordChange::Clear) => Some(None),
                    Some(PasswordChange::Set { ref value }) => {
                        if value.is_empty() {
                            return Err(single_issue("patch.password.value", "required"));
                        }
                        if value.chars().count() > LIMITS.proxy_credential_max {
                            return Err(single_issue("patch.password.value", "tooLong"));
                        }
                        Some(Some(value.clone()))
                    }
                };
                if let Some(pw) = &password_opt {
                    repo_patch.password = Some(pw.clone());
                }

                if let Some(ref change_url) = req.patch.change_ip_url {
                    match change_url {
                        ChangeIpUrlChange::Keep => {}
                        ChangeIpUrlChange::Clear => {
                            repo_patch.change_ip_url = Some(None);
                        }
                        ChangeIpUrlChange::Set { value } => {
                            let trimmed = value.trim().to_string();
                            if trimmed.is_empty() {
                                return Err(single_issue("patch.changeIpUrl.value", "required"));
                            }
                            if trimmed.chars().count() > LIMITS.proxy_change_url_max {
                                return Err(single_issue("patch.changeIpUrl.value", "tooLong"));
                            }
                            if !is_http_url(&trimmed) {
                                return Err(single_issue("patch.changeIpUrl.value", "invalidUrl"));
                            }
                            repo_patch.change_ip_url = Some(Some(trimmed));
                        }
                    }
                }

                let eff_username = repo_patch
                    .username
                    .as_deref()
                    .unwrap_or(&current.username);
                let has_pw = match &password_opt {
                    None => current.has_password,
                    Some(None) => false,
                    Some(Some(s)) => !s.is_empty(),
                };
                if has_pw && eff_username.is_empty() {
                    return Err(single_issue("password", "passwordWithoutUser"));
                }

                let endpoint = ProxyEndpoint {
                    proxy_type: repo_patch.proxy_type.unwrap_or(current.proxy_type),
                    host: repo_patch
                        .host
                        .clone()
                        .unwrap_or_else(|| current.host.clone()),
                    port: repo_patch.port.unwrap_or(current.port),
                    username: eff_username.to_string(),
                };
                if let Some(clash) = self.repos.proxies.find_by_endpoint(&endpoint)? {
                    if clash.id != req.id {
                        return Err(duplicate_endpoint_error());
                    }
                }

                let updated = self.repos.proxies.update(&req.id, &repo_patch)?;
                self.emit_event(
                    "proxies.changed",
                    &ProxiesChangedEvent {
                        upserted: vec![updated.clone()],
                        removed_ids: Vec::new(),
                    },
                );
                Ok(serde_json::to_value(updated)?)
            }

            "proxies.delete" => {
                let req: ProxyDeleteInput = parse_input(input)?;
                validate_ids(&req.ids)?;
                let targets: HashSet<String> = self
                    .repos
                    .proxies
                    .get_many(&req.ids)?
                    .into_iter()
                    .map(|p| p.id)
                    .collect();
                let affected: Vec<Profile> = self
                    .repos
                    .profiles
                    .list(ProfileScope::All)?
                    .into_iter()
                    .filter(|p| p.proxy_id.as_ref().is_some_and(|pid| targets.contains(pid)))
                    .collect();
                if !affected.is_empty() && !req.confirm_in_use {
                    return Err(AppError::with_details(
                        ErrorCode::ProxyInUse,
                        format!("{} perfis usam estes proxies", affected.len()),
                        json!({ "profiles": affected.len() }),
                    ));
                }
                let host = self.host_locale();
                let now = Utc::now().timestamp_millis();
                let mut changed_profiles = Vec::with_capacity(affected.len());
                for p in &affected {
                    let next_fp = sync_fingerprint(&p.fingerprint, None, &host);
                    let updated = self.repos.profiles.update(
                        &p.id,
                        &ProfileDbPatch {
                            proxy_id: Some(None),
                            fingerprint: Some(next_fp),
                            updated_at: Some(now),
                            ..Default::default()
                        },
                    )?;
                    changed_profiles.push(updated);
                }
                let target_vec: Vec<String> = targets.into_iter().collect();
                let count = self.repos.proxies.delete_many(&target_vec)?;
                if count > 0 {
                    self.emit_event(
                        "proxies.changed",
                        &ProxiesChangedEvent {
                            upserted: Vec::new(),
                            removed_ids: target_vec,
                        },
                    );
                }
                self.emit_profiles_and_fp(&changed_profiles);
                Ok(serde_json::to_value(ProxyDeleteResult {
                    count,
                    detached_profiles: affected.len(),
                })?)
            }

            "proxies.parseImport" => {
                let req: ProxyParseImportInput = parse_input(input)?;
                if req.text.chars().count() > LIMITS.proxy_import_max_chars {
                    return Err(single_issue("text", "tooLong"));
                }
                let parsed = parse_proxy_import_with_limit(
                    &req.text,
                    req.default_type,
                    &[],
                    LIMITS.proxy_import_max_lines,
                );
                let existing: HashSet<String> = self
                    .repos
                    .proxies
                    .list()?
                    .into_iter()
                    .map(|p| proxy_key(p.proxy_type, &p.host, p.port, &p.username))
                    .collect();

                let mut out_lines = Vec::with_capacity(parsed.lines.len());
                let mut valid = 0usize;
                let mut invalid = 0usize;
                let mut duplicates = 0usize;

                for (line, entry_opt) in parsed.lines.into_iter().zip(parsed.entries.into_iter()) {
                    if let Some(entry) = entry_opt {
                        let key = proxy_key(
                            entry.proxy_type,
                            &entry.host,
                            entry.port,
                            &entry.username,
                        );
                        let exists = existing.contains(&key);
                        if line.status == ProxyImportLineStatus::Duplicate || exists {
                            duplicates += 1;
                            out_lines.push(ProxyImportLine {
                                line: line.line,
                                display: display_proxy(&entry),
                                status: ProxyImportLineStatus::Duplicate,
                                error: Some(if line.status == ProxyImportLineStatus::Duplicate {
                                    ProxyLineError::DuplicateInList
                                } else {
                                    ProxyLineError::AlreadyExists
                                }),
                                proxy_type: Some(entry.proxy_type),
                                endpoint: Some(proxy_endpoint(&entry.host, entry.port)),
                                username: entry.username,
                            });
                        } else {
                            valid += 1;
                            out_lines.push(line);
                        }
                    } else {
                        invalid += 1;
                        out_lines.push(line);
                    }
                }

                let preview = ProxyImportPreview {
                    lines: out_lines,
                    valid,
                    invalid,
                    duplicates,
                    truncated: parsed.truncated,
                };
                Ok(serde_json::to_value(preview)?)
            }

            "proxies.import" => {
                let req: ProxyImportInput = parse_input(input)?;
                if req.text.chars().count() > LIMITS.proxy_import_max_chars {
                    return Err(single_issue("text", "tooLong"));
                }
                let parsed = parse_proxy_import_with_limit(
                    &req.text,
                    req.default_type,
                    &[],
                    LIMITS.proxy_import_max_lines,
                );
                let existing: HashSet<String> = self
                    .repos
                    .proxies
                    .list()?
                    .into_iter()
                    .map(|p| proxy_key(p.proxy_type, &p.host, p.port, &p.username))
                    .collect();
                let now = Utc::now().timestamp_millis();
                let mut rows = Vec::new();
                let mut invalid = 0usize;
                let mut duplicates = 0usize;

                for (line, entry_opt) in parsed.lines.into_iter().zip(parsed.entries.into_iter()) {
                    let Some(entry) = entry_opt else {
                        invalid += 1;
                        continue;
                    };
                    let key = proxy_key(
                        entry.proxy_type,
                        &entry.host,
                        entry.port,
                        &entry.username,
                    );
                    if line.status == ProxyImportLineStatus::Duplicate || existing.contains(&key) {
                        duplicates += 1;
                        continue;
                    }
                    rows.push(NewProxy {
                        id: Uuid::new_v4().to_string(),
                        name: None,
                        proxy_type: entry.proxy_type,
                        host: entry.host,
                        port: entry.port,
                        username: entry.username,
                        password: if entry.password.is_empty() {
                            None
                        } else {
                            Some(entry.password)
                        },
                        change_ip_url: None,
                        notes: String::new(),
                        created_at: now,
                        updated_at: now,
                    });
                }

                let created = if rows.is_empty() {
                    Vec::new()
                } else {
                    self.repos.proxies.insert_many(&rows)?
                };
                if !created.is_empty() {
                    self.emit_event(
                        "proxies.changed",
                        &ProxiesChangedEvent {
                            upserted: created.clone(),
                            removed_ids: Vec::new(),
                        },
                    );
                }
                let result = ProxyImportResult {
                    created,
                    invalid,
                    duplicates,
                };
                if req.check_after && !result.created.is_empty() {
                    let check_ids: Vec<String> =
                        result.created.iter().map(|p| p.id.clone()).collect();
                    let container_ids = check_ids;
                    // Run check in background without blocking import return
                    let repos_bg = self.repos.clone();
                    let checker_bg = self.checker.clone();
                    let limiter_bg = self.limiter.clone();
                    let emit_bg = self.emit.clone();
                    tokio::spawn(async move {
                        for id in container_ids {
                            if let (Ok(Some(pr)), Ok(Some(sec))) =
                                (repos_bg.proxies.get(&id), repos_bg.proxies.secrets(&id))
                            {
                                let up = UpstreamProxy::new(
                                    pr.id,
                                    pr.proxy_type,
                                    pr.host,
                                    pr.port,
                                    pr.username,
                                    sec.password,
                                    sec.change_ip_url,
                                );
                                if let Ok(outcome) =
                                    limiter_bg.run(None, || checker_bg.check(&up, None)).await
                                {
                                    if let Ok(saved) = repos_bg.proxies.save_check(&id, &outcome) {
                                        if let Ok(val) = serde_json::to_value(&ProxiesChangedEvent {
                                            upserted: vec![saved],
                                            removed_ids: Vec::new(),
                                        }) {
                                            emit_bg("proxies.changed", val);
                                        }
                                    }
                                }
                            }
                        }
                    });
                }
                Ok(serde_json::to_value(result)?)
            }

            "proxies.check" => {
                let req: IdsInput = parse_input(input)?;
                validate_ids(&req.ids)?;
                let res = self.check_proxies(&req.ids).await?;
                Ok(serde_json::to_value(res)?)
            }

            "proxies.cancelCheck" => {
                let mut guard = self.proxy_check_cancel.lock().unwrap();
                guard.cancel();
                *guard = CancelToken::new();
                Ok(Value::Null)
            }

            "proxies.testDraft" => {
                let port = validate_proxy_port_raw(&input, "port")?;
                let mut req: ProxyTestDraftInput = parse_input(input)?;
                req.port = port;
                if let Some(ref pid) = req.id {
                    validate_uuid(pid, "id")?;
                }
                req.host = normalize_host(&req.host, "host")?;
                if req.username.chars().count() > LIMITS.proxy_credential_max {
                    return Err(single_issue("username", "tooLong"));
                }
                let password = match req.password {
                    PasswordChange::Set { value } => {
                        if value.is_empty() {
                            return Err(single_issue("password.value", "required"));
                        }
                        if value.chars().count() > LIMITS.proxy_credential_max {
                            return Err(single_issue("password.value", "tooLong"));
                        }
                        Some(value)
                    }
                    PasswordChange::Clear => None,
                    PasswordChange::Keep => match req.id.as_deref() {
                        Some(pid) => self
                            .repos
                            .proxies
                            .secrets(pid)?
                            .and_then(|s| s.password),
                        None => None,
                    },
                };
                if password.is_some() && req.username.is_empty() {
                    return Err(single_issue("password", "passwordWithoutUser"));
                }
                let upstream = UpstreamProxy::new(
                    req.id.clone().unwrap_or_default(),
                    req.proxy_type,
                    req.host,
                    req.port,
                    req.username,
                    password,
                    None,
                );
                let outcome = self
                    .limiter
                    .run(None, || self.checker.check(&upstream, None))
                    .await?;
                Ok(serde_json::to_value(outcome)?)
            }

            "proxies.rotate" => {
                let req: IdInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                let before = self.require_proxy(&req.id)?;
                let secrets = self
                    .repos
                    .proxies
                    .secrets(&req.id)?
                    .ok_or_else(|| {
                        AppError::new(ErrorCode::ProxyRotateFailed, "Proxy não encontrado")
                    })?;
                let Some(change_ip_url) = secrets.change_ip_url else {
                    return Err(AppError::new(
                        ErrorCode::ProxyRotateFailed,
                        "Este proxy não tem URL de troca de IP",
                    ));
                };
                let upstream = UpstreamProxy::new(
                    req.id.clone(),
                    before.proxy_type,
                    before.host.clone(),
                    before.port,
                    before.username.clone(),
                    secrets.password,
                    Some(change_ip_url.clone()),
                );
                let outcome = rotate_ip(
                    &self.checker,
                    Some(&self.pool),
                    RotateOptions::new(&req.id, change_ip_url, before.exit_ip.clone(), upstream),
                    None,
                )
                .await?;
                self.record_proxy_check(&req.id, &outcome.outcome)?;
                let saved = self.repos.proxies.get(&req.id)?.unwrap_or_else(|| before.clone());
                let res = build_rotate_result(&before, saved, outcome);
                Ok(serde_json::to_value(res)?)
            }

            "extensions.list" => {
                let list = self.repos.extensions.list()?;
                Ok(serde_json::to_value(list)?)
            }

            "extensions.importFile" => {
                let req: ExtensionImportFileInput = parse_input(input)?;
                let picked = match req.kind {
                    ExtensionFileKind::Folder => {
                        self.dialogs.pick_folder("Pasta da extensão (descompactada)")
                    }
                    ExtensionFileKind::Archive => {
                        self.dialogs.pick_open_file("Extensão (.zip ou .crx)", &["zip", "crx"])
                    }
                };
                let Some(path) = picked else {
                    return Ok(Value::Null);
                };
                let pkg = match req.kind {
                    ExtensionFileKind::Folder => self.extension_installer.from_folder(
                        &path,
                        ExtensionSource::Folder,
                        &InstallRequest::default(),
                    )?,
                    ExtensionFileKind::Archive => self
                        .extension_installer
                        .from_archive(&path, &InstallRequest::default())?,
                };
                let res = self.save_extension_package(pkg)?;
                Ok(serde_json::to_value(res)?)
            }

            "extensions.importWebStore" => {
                let req: ExtensionImportWebStoreInput = parse_input(input)?;
                let trimmed = req.input.trim();
                if trimmed.is_empty() {
                    return Err(single_issue("input", "required"));
                }
                if trimmed.chars().count() > LIMITS.extension_web_store_input_max {
                    return Err(single_issue("input", "tooLong"));
                }
                let Some(id) = parse_webstore_input(trimmed) else {
                    return Err(single_issue("input", "invalidWebStoreInput"));
                };
                let pkg = self
                    .extension_installer
                    .from_web_store(&id, &self.prod_version())
                    .await?;
                let res = self.save_extension_package(pkg)?;
                Ok(serde_json::to_value(res)?)
            }

            "extensions.refresh" => {
                let req: ExtensionIdInput = parse_input(input)?;
                validate_extension_id(&req.id, "id")?;
                let row = self
                    .repos
                    .extensions
                    .row(&req.id)?
                    .ok_or_else(|| AppError::not_found(format!("Extensão não encontrada: {}", req.id)))?;
                if row.package.source != ExtensionSource::Webstore {
                    return Err(AppError::with_details(
                        ErrorCode::Conflict,
                        "Só extensões da Chrome Web Store podem ser atualizadas por lá",
                        json!({ "reason": "notWebStore" }),
                    ));
                }
                let pkg = self
                    .extension_installer
                    .from_web_store(&req.id, &self.prod_version())
                    .await?;
                let res = self.save_extension_package(pkg)?;
                Ok(serde_json::to_value(res)?)
            }

            "extensions.replace" => {
                let req: ExtensionReplaceInput = parse_input(input)?;
                validate_extension_id(&req.id, "id")?;
                let row = self
                    .repos
                    .extensions
                    .row(&req.id)?
                    .ok_or_else(|| AppError::not_found(format!("Extensão não encontrada: {}", req.id)))?;
                if row.package.id == FACET_EXTENSION_ID || row.package.source == ExtensionSource::Builtin {
                    return Err(builtin_conflict());
                }
                let picked = match req.kind {
                    ExtensionFileKind::Folder => {
                        self.dialogs.pick_folder("Pasta da extensão (descompactada)")
                    }
                    ExtensionFileKind::Archive => {
                        self.dialogs.pick_open_file("Extensão (.zip ou .crx)", &["zip", "crx"])
                    }
                };
                let Some(path) = picked else {
                    return Ok(Value::Null);
                };
                let install_req = InstallRequest {
                    expected_id: None,
                    replace_key: Some(row.package.public_key),
                };
                let pkg = match req.kind {
                    ExtensionFileKind::Folder => self.extension_installer.from_folder(
                        &path,
                        ExtensionSource::Folder,
                        &install_req,
                    )?,
                    ExtensionFileKind::Archive => {
                        self.extension_installer.from_archive(&path, &install_req)?
                    }
                };
                let res = self.save_extension_package(pkg)?;
                Ok(serde_json::to_value(res)?)
            }

            "extensions.setDefault" => {
                let req: ExtensionSetDefaultInput = parse_input(input)?;
                if req.ids.is_empty() {
                    return Err(single_issue("ids", "required"));
                }
                if req.ids.len() > LIMITS.extension_ids_per_call_max {
                    return Err(single_issue("ids", "tooMany"));
                }
                for (i, id) in req.ids.iter().enumerate() {
                    validate_extension_id(id, &format!("ids.{i}"))?;
                }
                let updated = self.repos.extensions.set_default(
                    &req.ids,
                    req.is_default,
                    Utc::now().timestamp_millis(),
                )?;
                if !updated.is_empty() {
                    self.emit_event(
                        "extensions.changed",
                        &ExtensionsChangedEvent {
                            upserted: updated.clone(),
                            removed_ids: Vec::new(),
                        },
                    );
                }
                Ok(serde_json::to_value(updated)?)
            }

            "extensions.setPreferences" => {
                let req: ExtensionPreferencesInput = parse_input(input)?;
                validate_extension_id(&req.id, "id")?;
                let summary = self.repos.extensions.set_preferences(
                    &req.id,
                    req.mode,
                    req.is_default,
                    Utc::now().timestamp_millis(),
                )?;
                self.emit_event(
                    "extensions.changed",
                    &ExtensionsChangedEvent {
                        upserted: vec![summary.clone()],
                        removed_ids: Vec::new(),
                    },
                );
                Ok(serde_json::to_value(summary)?)
            }

            "extensions.assign" => {
                let req: ExtensionAssignInput = parse_input(input)?;
                validate_extension_id(&req.extension_id, "extensionId")?;
                let _ = self
                    .repos
                    .extensions
                    .get(&req.extension_id)?
                    .ok_or_else(|| {
                        AppError::not_found(format!(
                            "Extensão não encontrada: {}",
                            req.extension_id
                        ))
                    })?;
                let targets: Vec<Profile> = match &req.profile_ids {
                    ExtensionAssignTarget::AllActive(s) => {
                        if s != "allActive" {
                            return Err(single_issue("profileIds", "invalid"));
                        }
                        self.repos.profiles.list(ProfileScope::Active)?
                    }
                    ExtensionAssignTarget::Ids(ids) => {
                        validate_ids(ids)?;
                        self.repos
                            .profiles
                            .get_many(ids)?
                            .into_iter()
                            .filter(|p| p.deleted_at.is_none())
                            .collect()
                    }
                };
                let now = Utc::now().timestamp_millis();
                let mut changed_profiles = Vec::new();
                for p in targets {
                    let has = p.extension_ids.iter().any(|id| id == &req.extension_id);
                    if has == req.enabled {
                        continue;
                    }
                    if req.enabled && p.extension_ids.len() >= LIMITS.extensions_per_profile_max {
                        return Err(AppError::with_details(
                            ErrorCode::Conflict,
                            format!("O perfil {} já tem o máximo de extensões", p.name),
                            json!({ "reason": "tooManyExtensions", "id": p.id }),
                        ));
                    }
                    let next_ids = if req.enabled {
                        let mut v = p.extension_ids.clone();
                        v.push(req.extension_id.clone());
                        v
                    } else {
                        p.extension_ids
                            .iter()
                            .filter(|id| *id != &req.extension_id)
                            .cloned()
                            .collect()
                    };
                    let updated = self.repos.profiles.update(
                        &p.id,
                        &ProfileDbPatch {
                            extension_ids: Some(next_ids),
                            updated_at: Some(now),
                            ..Default::default()
                        },
                    )?;
                    changed_profiles.push(updated);
                }

                if !changed_profiles.is_empty() {
                    self.emit_event(
                        "profiles.changed",
                        &ProfilesChangedEvent {
                            upserted: changed_profiles.iter().map(|p| p.to_list_item()).collect(),
                            removed_ids: Vec::new(),
                        },
                    );
                    if let Some(ext) = self.repos.extensions.get(&req.extension_id)? {
                        self.emit_event(
                            "extensions.changed",
                            &ExtensionsChangedEvent {
                                upserted: vec![ext],
                                removed_ids: Vec::new(),
                            },
                        );
                    }
                }
                let running_ids: Vec<String> = changed_profiles
                    .iter()
                    .filter(|p| self.runtime.status(&p.id).is_active())
                    .map(|p| p.id.clone())
                    .collect();
                Ok(serde_json::to_value(ExtensionAssignResult {
                    changed: changed_profiles.len(),
                    running_ids,
                })?)
            }

            "extensions.delete" => {
                let req: ExtensionDeleteInput = parse_input(input)?;
                if req.ids.is_empty() {
                    return Err(single_issue("ids", "required"));
                }
                if req.ids.len() > LIMITS.extension_ids_per_call_max {
                    return Err(single_issue("ids", "tooMany"));
                }
                for (i, id) in req.ids.iter().enumerate() {
                    validate_extension_id(id, &format!("ids.{i}"))?;
                }
                let found = self.repos.extensions.get_many(&req.ids)?;
                if found
                    .iter()
                    .any(|e| e.id == FACET_EXTENSION_ID || e.source == ExtensionSource::Builtin)
                {
                    return Err(builtin_conflict());
                }
                let targets: Vec<String> = found.into_iter().map(|e| e.id).collect();
                let affected_ids = self.repos.extensions.profile_ids_using(&targets)?;
                if !affected_ids.is_empty() && !req.confirm_in_use {
                    return Err(AppError::with_details(
                        ErrorCode::ExtensionInUse,
                        format!("{} perfis usam estas extensões", affected_ids.len()),
                        json!({ "profiles": affected_ids.len() }),
                    ));
                }
                let count = self.repos.extensions.delete_many(&targets)?;
                if count > 0 {
                    self.emit_event(
                        "extensions.changed",
                        &ExtensionsChangedEvent {
                            upserted: Vec::new(),
                            removed_ids: targets,
                        },
                    );
                }
                let affected_profiles = self.repos.profiles.get_many(&affected_ids)?;
                if !affected_profiles.is_empty() {
                    self.emit_event(
                        "profiles.changed",
                        &ProfilesChangedEvent {
                            upserted: affected_profiles
                                .into_iter()
                                .map(|p| p.to_list_item())
                                .collect(),
                            removed_ids: Vec::new(),
                        },
                    );
                }
                let _ = self.extension_runtime.collect_garbage();
                Ok(serde_json::to_value(ExtensionDeleteResult {
                    count,
                    detached_profiles: affected_ids.len(),
                })?)
            }

            "extensions.getConfig" => {
                let req: ExtensionIdInput = parse_input(input)?;
                validate_extension_id(&req.id, "id")?;
                let _ = self.repos.extensions.get(&req.id)?.ok_or_else(|| {
                    AppError::not_found(format!("Extensão não encontrada: {}", req.id))
                })?;
                let cfg = self.repos.extensions.config(&req.id)?.map(|c| ExtensionConfigData {
                    area: c.area,
                    mode: c.mode,
                    json: c.json,
                    revision: c.revision,
                    updated_at: c.updated_at,
                });
                Ok(serde_json::to_value(cfg)?)
            }

            "extensions.setConfig" => {
                let req: ExtensionSetConfigInput = parse_input(input)?;
                validate_extension_id(&req.id, "id")?;
                let ext = self.repos.extensions.get(&req.id)?.ok_or_else(|| {
                    AppError::not_found(format!("Extensão não encontrada: {}", req.id))
                })?;
                let write = match req.config {
                    None => None,
                    Some(cfg_in) => {
                        if !ext.has_storage {
                            return Err(AppError::with_details(
                                ErrorCode::Conflict,
                                "A extensão não usa chrome.storage (permissão \"storage\")",
                                json!({ "reason": "noStorage" }),
                            ));
                        }
                        if cfg_in.json.len() > LIMITS.extension_config_max_bytes {
                            return Err(single_issue("config.json", "tooLong"));
                        }
                        let obj = parse_extension_config_json(&cfg_in.json, cfg_in.area)
                            .map_err(|code| single_issue("config.json", code))?;
                        let formatted = serde_json::to_string_pretty(&obj)?;
                        Some(validate_extension_config_json(
                            cfg_in.area,
                            cfg_in.mode,
                            &formatted,
                        )?)
                    }
                };
                let summary = self.repos.extensions.set_config(
                    &req.id,
                    write.as_ref(),
                    req.reapply,
                    Utc::now().timestamp_millis(),
                )?;
                self.emit_event(
                    "extensions.changed",
                    &ExtensionsChangedEvent {
                        upserted: vec![summary.clone()],
                        removed_ids: Vec::new(),
                    },
                );
                Ok(serde_json::to_value(summary)?)
            }

            "extensions.captureConfig" => {
                let req: ExtensionCaptureInput = parse_input(input)?;
                validate_extension_id(&req.id, "id")?;
                validate_uuid(&req.profile_id, "profileId")?;
                let _ = self.repos.extensions.get(&req.id)?.ok_or_else(|| {
                    AppError::not_found(format!("Extensão não encontrada: {}", req.id))
                })?;
                let profile = self.require_profile(&req.profile_id)?;
                if !profile.extension_ids.iter().any(|e| e == &req.id) {
                    return Err(AppError::with_details(
                        ErrorCode::Conflict,
                        "A extensão não está neste perfil",
                        json!({ "reason": "notInProfile" }),
                    ));
                }
                let Some(client) = self.runtime.client(&req.profile_id).await else {
                    return Err(AppError::with_details(
                        ErrorCode::Conflict,
                        "Abra o perfil para capturar a configuração",
                        json!({ "reason": "profileNotRunning" }),
                    ));
                };
                let (json, keys) =
                    capture_extension_config(&client, &req.id, req.area).await?;
                Ok(serde_json::to_value(ExtensionCaptureResult { json, keys })?)
            }

            "extensions.profileState" => {
                let req: ExtensionProfileStateInput = parse_input(input)?;
                validate_uuid(&req.profile_id, "profileId")?;
                let states = self.repos.extensions.profile_state(&req.profile_id)?;
                Ok(serde_json::to_value(states)?)
            }

            "extensions.reapplyConfig" => {
                let req: ExtensionReapplyInput = parse_input(input)?;
                validate_uuid(&req.profile_id, "profileId")?;
                if req.extension_ids.is_empty() {
                    return Err(single_issue("extensionIds", "required"));
                }
                if req.extension_ids.len() > LIMITS.extensions_per_profile_max {
                    return Err(single_issue("extensionIds", "tooMany"));
                }
                for (i, eid) in req.extension_ids.iter().enumerate() {
                    validate_extension_id(eid, &format!("extensionIds.{i}"))?;
                }
                let states = self
                    .repos
                    .extensions
                    .reset_config(&req.profile_id, &req.extension_ids)?;
                Ok(serde_json::to_value(states)?)
            }

            "runtime.statuses" => {
                Ok(serde_json::to_value(self.runtime.snapshot())?)
            }

            "runtime.start" => {
                let req: IdsInput = parse_input(input)?;
                validate_ids(&req.ids)?;
                let targets = unique_strings(&req.ids);
                let futs = targets.iter().map(|id| async move {
                    let res: AppResult<()> = async {
                        let _ = self.require_active_profile(id)?;
                        self.runtime.start(id).await
                    }
                    .await;
                    (id.clone(), res)
                });
                let res = collect_runtime_actions(join_all(futs).await);
                Ok(serde_json::to_value(res)?)
            }

            "runtime.stop" => {
                let req: IdsInput = parse_input(input)?;
                validate_ids(&req.ids)?;
                let targets = unique_strings(&req.ids);
                let futs = targets.iter().map(|id| async move {
                    let res = self.runtime.stop(id).await;
                    (id.clone(), res)
                });
                let res = collect_runtime_actions(join_all(futs).await);
                Ok(serde_json::to_value(res)?)
            }

            "runtime.restart" => {
                let req: IdsInput = parse_input(input)?;
                validate_ids(&req.ids)?;
                let targets = unique_strings(&req.ids);
                let futs = targets.iter().map(|id| async move {
                    let res: AppResult<()> = async {
                        let _ = self.require_active_profile(id)?;
                        self.runtime.stop(id).await?;
                        self.runtime.start(id).await
                    }
                    .await;
                    (id.clone(), res)
                });
                let res = collect_runtime_actions(join_all(futs).await);
                Ok(serde_json::to_value(res)?)
            }

            "cookies.status" => {
                let req: IdInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                let _ = self.require_profile(&req.id)?;
                let st = self.cookie_status(&req.id).await?;
                Ok(serde_json::to_value(st)?)
            }

            "cookies.pickFile" => {
                let Some(path) = self
                    .dialogs
                    .pick_open_file("Importar cookies", &["json", "txt"])
                else {
                    return Ok(Value::Null);
                };
                let meta = fs::metadata(&path)?;
                if meta.len() as usize > LIMITS.cookies_import_max_bytes {
                    return Err(single_issue("cookies", "cookieFileTooLarge"));
                }
                let mut file = File::open(&path)?;
                let mut buf = Vec::with_capacity((meta.len() as usize).min(1024 * 1024));
                file.by_ref()
                    .take((LIMITS.cookies_import_max_bytes + 1) as u64)
                    .read_to_end(&mut buf)?;
                if buf.len() > LIMITS.cookies_import_max_bytes {
                    return Err(single_issue("cookies", "cookieFileTooLarge"));
                }
                let text = String::from_utf8(buf)
                    .map_err(|_| single_issue("cookies", "invalidUtf8"))?;
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "cookies.txt".to_string());
                Ok(serde_json::to_value(PickedCookieFile { name, text })?)
            }

            "cookies.import" => {
                let req: CookieImportInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                if req.cookies.len() > LIMITS.cookies_import_max {
                    return Err(single_issue("cookies", "tooMany"));
                }
                let _ = self.require_active_profile(&req.id)?;
                let now = Utc::now().timestamp_millis();
                let (valid, mut failed) = filter_valid_cookies(&req.cookies, now);
                if let Some(client) = self.runtime.client(&req.id).await {
                    let (imported, write_failed) = write_cookies_cdp(&client, &valid).await?;
                    failed.extend(write_failed);
                    let pending = self.repos.pending_cookies.status(&req.id)?.map(|s| s.0).unwrap_or(0);
                    let res = CookieImportResult {
                        applied: CookieApplyMode::Now,
                        imported,
                        failed,
                        pending,
                    };
                    return Ok(serde_json::to_value(res)?);
                }
                let pending = if !valid.is_empty() {
                    self.repos.pending_cookies.add(&req.id, &valid, now)?
                } else {
                    self.repos.pending_cookies.status(&req.id)?.map(|s| s.0).unwrap_or(0)
                };
                let res = CookieImportResult {
                    applied: CookieApplyMode::Pending,
                    imported: valid.len(),
                    failed,
                    pending,
                };
                Ok(serde_json::to_value(res)?)
            }

            "cookies.export" => {
                let req: CookieExportInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                let profile = self.require_profile(&req.id)?;
                let now = Utc::now().timestamp_millis();
                let all_cookies = self.read_profile_cookies(&req.id).await?;
                let active: Vec<BrowserCookie> = all_cookies
                    .into_iter()
                    .filter(|c| !is_expired(c, now))
                    .collect();
                let count = active.len();
                let text = serialize_cookies(&active, req.format);

                if req.target == CookieExportTarget::Clipboard {
                    return Ok(serde_json::to_value(CookieExportResult {
                        count,
                        file: None,
                        text: Some(text),
                    })?);
                }

                let ext = match req.format {
                    crate::models::cookies::CookieFormat::Json => "json",
                    crate::models::cookies::CookieFormat::Netscape => "txt",
                };
                let default_name =
                    format!("{}-cookies.{ext}", safe_file_name(&profile.name, "perfil"));
                let Some(file_path) =
                    self.dialogs
                        .pick_save_file("Exportar cookies", &default_name, &[ext])
                else {
                    return Ok(serde_json::to_value(CookieExportResult {
                        count,
                        file: None,
                        text: None,
                    })?);
                };
                write_file_atomic(&file_path, text.as_bytes())?;
                let file_name = file_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned());
                Ok(serde_json::to_value(CookieExportResult {
                    count,
                    file: file_name,
                    text: None,
                })?)
            }

            "cookies.clearPending" => {
                let req: IdInput = parse_input(input)?;
                validate_uuid(&req.id, "id")?;
                let _ = self.require_profile(&req.id)?;
                self.repos.pending_cookies.clear(&req.id)?;
                let st = self.cookie_status(&req.id).await?;
                Ok(serde_json::to_value(st)?)
            }

            "transfer.export" => {
                let req: TransferExportInput = parse_input(input)?;
                validate_uuid(&req.job_id, "jobId")?;
                validate_ids(&req.ids)?;
                if req.ids.len() > LIMITS.transfer_profiles_max {
                    return Err(single_issue("ids", "tooMany"));
                }
                if req.options.proxy_secrets
                    && (!req.options.proxy || req.options.password.is_none())
                {
                    return Err(single_issue(
                        "options.proxySecrets",
                        "passwordRequired",
                    ));
                }
                if let Some(ref pw) = req.options.password {
                    let len = pw.chars().count();
                    if len < LIMITS.transfer_password_min || len > LIMITS.transfer_password_max {
                        return Err(single_issue("options.password", "invalidLength"));
                    }
                }
                let default_name = if req.ids.len() == 1 {
                    let p = self.require_profile(&req.ids[0])?;
                    format!("{}.zip", safe_file_name(&p.name, "perfil"))
                } else {
                    format!("facet-{}-perfis.zip", req.ids.len())
                };
                let Some(dest_file) =
                    self.dialogs
                        .pick_save_file("Exportar perfis", &default_name, &["zip"])
                else {
                    return Ok(serde_json::to_value(TransferExportResult {
                        file: None,
                        profiles: 0,
                        bytes: 0,
                        cookies: 0,
                        stopped: 0,
                    })?);
                };
                let job_id = req.job_id.clone();
                let res = self
                    .jobs
                    .run(job_id, JobKind::Export, |ctx: JobContext| async move {
                        self.transfer.export(&req, &dest_file, &ctx).await
                    })
                    .await?;
                Ok(serde_json::to_value(res)?)
            }

            "transfer.pickImport" => {
                let Some(file) = self.dialogs.pick_open_file("Importar perfis", &["zip"]) else {
                    return Ok(Value::Null);
                };
                let preview = self.transfer.pick_import(&file)?;
                Ok(serde_json::to_value(preview)?)
            }

            "transfer.unlock" => {
                let req: TransferUnlockInput = parse_input(input)?;
                validate_uuid(&req.token, "token")?;
                if req.password.is_empty() {
                    return Err(single_issue("password", "required"));
                }
                let preview = self.transfer.unlock(&req.token, &req.password)?;
                Ok(serde_json::to_value(preview)?)
            }

            "transfer.import" => {
                let req: TransferImportInput = parse_input(input)?;
                validate_uuid(&req.token, "token")?;
                validate_uuid(&req.job_id, "jobId")?;
                if req.keys.is_empty() {
                    return Err(single_issue("keys", "required"));
                }
                let job_id = req.job_id.clone();
                let res = self
                    .jobs
                    .run(job_id, JobKind::Import, |ctx: JobContext| async move {
                        self.transfer.import(&req, &ctx).await
                    })
                    .await?;
                if !res.created_ids.is_empty() {
                    let created = self.repos.profiles.get_many(&res.created_ids)?;
                    self.emit_profiles_and_fp(&created);
                }
                if res.groups_created > 0 {
                    self.emit_event(
                        "catalog.changed",
                        &CatalogChangedEvent {
                            entity: CatalogEntity::Groups,
                        },
                    );
                }
                if res.tags_created > 0 {
                    self.emit_event(
                        "catalog.changed",
                        &CatalogChangedEvent {
                            entity: CatalogEntity::Tags,
                        },
                    );
                }
                if res.proxies_created > 0 {
                    let proxies = self.repos.proxies.list()?;
                    self.emit_event(
                        "proxies.changed",
                        &ProxiesChangedEvent {
                            upserted: proxies,
                            removed_ids: Vec::new(),
                        },
                    );
                }
                Ok(serde_json::to_value(res)?)
            }

            "transfer.discard" => {
                let req: TransferTokenInput = parse_input(input)?;
                validate_uuid(&req.token, "token")?;
                self.transfer.discard(&req.token);
                Ok(Value::Null)
            }

            "jobs.cancel" => {
                let req: JobCancelInput = parse_input(input)?;
                validate_uuid(&req.job_id, "jobId")?;
                self.jobs.cancel(&req.job_id);
                Ok(Value::Null)
            }

            "profilesRoot.pick" => {
                let req: ProfilesRootPickInput = parse_input(input)?;
                let cand = match req.target {
                    ProfilesRootPickTarget::Default => {
                        Some(self.profiles_root.inspect(&self.paths.profiles_dir, true)?)
                    }
                    ProfilesRootPickTarget::Choose => {
                        let Some(folder) = self.dialogs.pick_folder("Pasta dos perfis") else {
                            return Ok(Value::Null);
                        };
                        Some(self.profiles_root.inspect(&folder, false)?)
                    }
                };
                Ok(serde_json::to_value(cand)?)
            }

            "profilesRoot.move" => {
                let req: ProfilesRootMoveInput = parse_input(input)?;
                validate_uuid(&req.job_id, "jobId")?;
                validate_uuid(&req.token, "token")?;
                let job_id = req.job_id.clone();
                let res = self
                    .jobs
                    .run(job_id, JobKind::Relocate, |ctx: JobContext| async move {
                        self.profiles_root.move_root(&req, &ctx)
                    })
                    .await?;
                self.files.lock().unwrap().set_root(&res.root)?;
                let settings = self.repos.settings.load()?;
                self.emit_event("settings.changed", &settings);
                self.emit_browsers_changed();
                Ok(serde_json::to_value(res)?)
            }

            "backup.run" => {
                let req: BackupRunInput = parse_input(input)?;
                validate_uuid(&req.job_id, "jobId")?;
                let job_id = req.job_id.clone();
                let res = self
                    .jobs
                    .run(job_id, JobKind::Backup, |ctx: JobContext| async move {
                        self.backup.run_backup(&req, &ctx).await
                    })
                    .await;
                let now = Utc::now().timestamp_millis();
                let mut settings = self.repos.settings.load()?;
                match res {
                    Ok(b) => {
                        settings.backup_state = BackupState {
                            last_at: Some(now),
                            last_file: Some(b.file_name.clone()),
                            last_error: None,
                            skipped: b.skipped.clone(),
                        };
                        self.save_and_emit_settings(&settings)?;
                        Ok(serde_json::to_value(b)?)
                    }
                    Err(err) => {
                        settings.backup_state.last_at = Some(now);
                        settings.backup_state.last_error = Some(err.message.clone());
                        let _ = self.save_and_emit_settings(&settings);
                        Err(err)
                    }
                }
            }

            "backup.pickFolder" => {
                let Some(folder) = self.dialogs.pick_folder("Pasta dos backups") else {
                    return Ok(Value::Null);
                };
                let mut settings = self.repos.settings.load()?;
                settings.backup.folder = folder.to_string_lossy().into_owned();
                self.save_and_emit_settings(&settings)?;
                Ok(serde_json::to_value(settings)?)
            }

            "backup.openFolder" => {
                let settings = self.repos.settings.load()?;
                let folder = self.backup.resolved_folder(&settings.backup.folder);
                fs::create_dir_all(&folder)?;
                self.dialogs.open_in_file_manager(&folder)?;
                Ok(Value::Null)
            }

            "backup.pickRestore" => {
                let Some(file) = self.dialogs.pick_open_file("Restaurar backup", &["zip"]) else {
                    return Ok(Value::Null);
                };
                let candidate = self.backup.pick_restore(&file)?;
                Ok(serde_json::to_value(candidate)?)
            }

            "backup.restore" => {
                let req: RestoreTokenInput = parse_input(input)?;
                validate_uuid(&req.token, "token")?;
                self.backup.prepare_restore(&req.token)?;
                let dialogs = self.dialogs.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    dialogs.request_restart_for_restore();
                });
                Ok(Value::Null)
            }

            "cloud.getStatus" => {
                let status = self.cloud.status()?;
                Ok(serde_json::to_value(status)?)
            }

            "cloud.configure" => {
                let req: CloudConfigureInput = parse_input(input)?;
                validate_cloud_config(&req.config)?;
                if let PasswordChange::Set { ref value } = req.secret_access_key {
                    if value.is_empty() {
                        return Err(single_issue("secretAccessKey.value", "required"));
                    }
                    if value.chars().count() > LIMITS.proxy_credential_max {
                        return Err(single_issue("secretAccessKey.value", "tooLong"));
                    }
                }
                if let PasswordChange::Set { ref value } = req.encryption_password {
                    if value.is_empty() {
                        return Err(single_issue("encryptionPassword.value", "required"));
                    }
                    if value.chars().count() > LIMITS.proxy_credential_max {
                        return Err(single_issue("encryptionPassword.value", "tooLong"));
                    }
                }
                let status = self.cloud.configure(req)?;
                let settings = self.repos.settings.load()?;
                self.emit_event("settings.changed", &settings);
                self.emit_event("cloud.changed", &status);
                Ok(serde_json::to_value(status)?)
            }

            "cloud.test" => {
                let res = self.cloud.test_connection().await?;
                Ok(serde_json::to_value(res)?)
            }

            "cloud.listRemote" => {
                let remotes = self.cloud.list_remote().await?;
                Ok(serde_json::to_value(remotes)?)
            }

            "cloud.push" => {
                let req: CloudIdsOptionalInput = parse_input(input)?;
                validate_uuid(&req.job_id, "jobId")?;
                if let Some(ref ids) = req.ids {
                    for (i, id) in ids.iter().enumerate() {
                        validate_uuid(id, &format!("ids.{i}"))?;
                    }
                }

                // Pre-collect live cookies for running profiles before entering sync callback
                let target_ids: Vec<String> = match &req.ids {
                    Some(ids) => ids.clone(),
                    None => self
                        .repos
                        .profiles
                        .list(ProfileScope::Active)?
                        .into_iter()
                        .map(|p| p.id)
                        .collect(),
                };
                let mut live_cookies: HashMap<String, Vec<BrowserCookie>> = HashMap::new();
                for pid in &target_ids {
                    if let Some(client) = self.runtime.client(pid).await {
                        if let Ok(list) = read_cookies_cdp(&client).await {
                            let pending = self
                                .repos
                                .pending_cookies
                                .get(pid)?
                                .unwrap_or_default();
                            live_cookies.insert(pid.clone(), merge_cookie_lists(&list, &pending));
                        }
                    }
                }

                let job_id = req.job_id.clone();
                let ids_opt = req.ids.clone();
                let res = self
                    .jobs
                    .run(job_id, JobKind::CloudPush, |ctx: JobContext| async move {
                        ctx.progress("cloudPush", 0, target_ids.len().max(1), None);
                        let lookup = |pid: &str| -> Vec<BrowserCookie> {
                            if let Some(list) = live_cookies.get(pid) {
                                return list.clone();
                            }
                            self.repos
                                .pending_cookies
                                .get(pid)
                                .ok()
                                .flatten()
                                .unwrap_or_default()
                        };
                        let sync_res = self
                            .cloud
                            .push_profiles(ids_opt.as_deref(), Some(&lookup))
                            .await?;
                        ctx.progress(
                            "cloudPush",
                            target_ids.len().max(1),
                            target_ids.len().max(1),
                            None,
                        );
                        Ok(sync_res)
                    })
                    .await?;
                if let Ok(status) = self.cloud.status() {
                    self.emit_event("cloud.changed", &status);
                }
                Ok(serde_json::to_value(res)?)
            }

            "cloud.pull" => {
                let req: CloudIdsOptionalInput = parse_input(input)?;
                validate_uuid(&req.job_id, "jobId")?;
                if let Some(ref ids) = req.ids {
                    for (i, id) in ids.iter().enumerate() {
                        validate_uuid(id, &format!("ids.{i}"))?;
                    }
                }
                let job_id = req.job_id.clone();
                let ids_opt = req.ids.clone();
                let res = self
                    .jobs
                    .run(job_id, JobKind::CloudPull, |ctx: JobContext| async move {
                        ctx.progress("cloudPull", 0, 1, None);
                        let sync_res = self.cloud.pull_profiles(ids_opt.as_deref()).await?;
                        ctx.progress("cloudPull", 1, 1, None);
                        Ok(sync_res)
                    })
                    .await?;
                if res.downloaded > 0 {
                    let active = self.repos.profiles.list(ProfileScope::Active)?;
                    self.emit_profiles_and_fp(&active);
                    self.emit_event(
                        "catalog.changed",
                        &CatalogChangedEvent {
                            entity: CatalogEntity::Groups,
                        },
                    );
                    self.emit_event(
                        "catalog.changed",
                        &CatalogChangedEvent {
                            entity: CatalogEntity::Tags,
                        },
                    );
                    let proxies = self.repos.proxies.list()?;
                    self.emit_event(
                        "proxies.changed",
                        &ProxiesChangedEvent {
                            upserted: proxies,
                            removed_ids: Vec::new(),
                        },
                    );
                }
                if let Ok(status) = self.cloud.status() {
                    self.emit_event("cloud.changed", &status);
                }
                Ok(serde_json::to_value(res)?)
            }

            "cloud.deleteRemote" => {
                let req: IdsInput = parse_input(input)?;
                validate_ids(&req.ids)?;
                let mut count = 0usize;
                for id in unique_strings(&req.ids) {
                    self.cloud.delete_remote(&id).await?;
                    count += 1;
                }
                if let Ok(status) = self.cloud.status() {
                    self.emit_event("cloud.changed", &status);
                }
                Ok(serde_json::to_value(BulkCountResult { count })?)
            }

            other => Err(AppError::new(
                ErrorCode::UnknownChannel,
                format!("Canal desconhecido: {other}"),
            )),
        }
    }

    async fn validate_custom_browser_path(&self, path: &str) -> AppResult<BrowserInfo> {
        let info = self
            .probe_resolved(Path::new(path), BrowserSource::Custom)
            .await;
        if info.available {
            let mut settings = self.repos.settings.load()?;
            settings.browser_paths.ungoogled = path.to_string();
            self.save_and_emit_settings(&settings)?;
        }
        self.set_browser_info(info.clone());
        self.emit_browsers_changed();
        Ok(info)
    }

    fn list_profile_items(&self, scope: ProfileScope) -> AppResult<Vec<ProfileListItem>> {
        self.db.with_conn(|conn| {
            let mut tags_map: HashMap<String, Vec<String>> = HashMap::new();
            {
                let mut stmt = conn.prepare("SELECT profile_id, tag_id FROM profile_tags")?;
                let rows = stmt.query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?;
                for row in rows {
                    let (pid, tid) = row?;
                    tags_map.entry(pid).or_default().push(tid);
                }
            }

            let mut exts_map: HashMap<String, Vec<String>> = HashMap::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT profile_id, extension_id FROM profile_extensions ORDER BY added_at ASC, extension_id ASC",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?;
                for row in rows {
                    let (pid, eid) = row?;
                    exts_map.entry(pid).or_default().push(eid);
                }
            }

            let where_clause = match scope {
                ProfileScope::All => "",
                ProfileScope::Trash => "WHERE deleted_at IS NOT NULL",
                ProfileScope::Active => "WHERE deleted_at IS NULL",
            };
            let sql = format!(
                "SELECT id, serial, name, group_id, proxy_id, color, notes, browser, os, user_agent, last_opened_at, last_closed_at, open_count, deleted_at, created_at, updated_at FROM profiles {where_clause} ORDER BY serial ASC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], |r| {
                let id: String = r.get(0)?;
                let browser_str: String = r.get(7)?;
                let browser: BrowserKind =
                    serde_json::from_value(Value::String(browser_str)).unwrap_or_default();
                let os_str: String = r.get(8)?;
                let os = OsName::from_db(&os_str).ok_or_else(|| {
                    rusqlite::Error::FromSqlConversionFailure(
                        8,
                        rusqlite::types::Type::Text,
                        format!("OS inválido no banco: {os_str}").into(),
                    )
                })?;
                Ok(ProfileListItem {
                    id,
                    serial: r.get(1)?,
                    name: r.get(2)?,
                    group_id: r.get(3)?,
                    proxy_id: r.get(4)?,
                    tag_ids: Vec::new(),
                    extension_ids: Vec::new(),
                    color: r.get(5)?,
                    notes: r.get(6)?,
                    browser,
                    os,
                    user_agent: r.get(9)?,
                    last_opened_at: r.get(10)?,
                    last_closed_at: r.get(11)?,
                    open_count: r.get(12)?,
                    deleted_at: r.get(13)?,
                    created_at: r.get(14)?,
                    updated_at: r.get(15)?,
                })
            })?;

            let mut out = Vec::new();
            for row in rows {
                let mut item = row?;
                item.tag_ids = tags_map.remove(&item.id).unwrap_or_default();
                item.extension_ids = exts_map.remove(&item.id).unwrap_or_default();
                out.push(item);
            }
            Ok(out)
        })
    }

    fn require_profile(&self, id: &str) -> AppResult<Profile> {
        self.repos.profiles.get(id)?.ok_or_else(|| {
            AppError::with_details(
                ErrorCode::NotFound,
                format!("Perfil não encontrado: {id}"),
                json!({ "entity": "profile", "id": id }),
            )
        })
    }

    fn require_active_profile(&self, id: &str) -> AppResult<Profile> {
        let p = self.require_profile(id)?;
        if p.deleted_at.is_some() {
            return Err(trashed_error(id));
        }
        Ok(p)
    }

    fn require_proxy(&self, id: &str) -> AppResult<crate::models::proxy::ProxySummary> {
        self.repos.proxies.get(id)?.ok_or_else(|| {
            AppError::with_details(
                ErrorCode::NotFound,
                format!("Proxy não encontrado: {id}"),
                json!({ "entity": "proxy", "id": id }),
            )
        })
    }

    fn assert_profile_references(
        &self,
        group_id: Option<&str>,
        proxy_id: Option<&str>,
        tag_ids: &[String],
        extension_ids: &[String],
    ) -> AppResult<()> {
        for eid in extension_ids {
            if self.repos.extensions.get(eid)?.is_none() {
                return Err(AppError::with_details(
                    ErrorCode::NotFound,
                    format!("Extensão não encontrada: {eid}"),
                    json!({ "entity": "extension", "id": eid }),
                ));
            }
        }
        if let Some(gid) = group_id {
            if self.repos.groups.get(gid)?.is_none() {
                return Err(AppError::with_details(
                    ErrorCode::NotFound,
                    format!("Grupo não encontrado: {gid}"),
                    json!({ "entity": "group", "id": gid }),
                ));
            }
        }
        if let Some(pid) = proxy_id {
            if self.repos.proxies.get(pid)?.is_none() {
                return Err(AppError::with_details(
                    ErrorCode::NotFound,
                    format!("Proxy não encontrado: {pid}"),
                    json!({ "entity": "proxy", "id": pid }),
                ));
            }
        }
        for tid in tag_ids {
            if self.repos.tags.get(tid)?.is_none() {
                return Err(AppError::with_details(
                    ErrorCode::NotFound,
                    format!("Tag não encontrada: {tid}"),
                    json!({ "entity": "tag", "id": tid }),
                ));
            }
        }
        Ok(())
    }

    fn default_profile_fp(
        &self,
        os: OsName,
        proxy_id: Option<&str>,
        usage: &crate::models::fingerprint::FingerprintUsage,
    ) -> AppResult<FingerprintConfig> {
        let caps = self.capabilities_or_preview();
        let proxy = match proxy_id {
            Some(pid) => self.repos.proxies.get(pid)?,
            None => None,
        };
        let host = self.host_locale();
        let base = create_default_fingerprint(crate::browser::data::DefaultFingerprintOptions {
            mode: Some(crate::models::fingerprint::FingerprintMode::Emulated),
            os,
            engine_major: caps.engine_major,
            timezone: proxy
                .as_ref()
                .and_then(|p| p.timezone.as_deref())
                .unwrap_or(&host.timezone),
            languages: Some(host.languages.clone()),
            screen: None,
            hardware_concurrency: None,
            device: None,
            capabilities: Some(&caps),
        });
        let generated = generate_fingerprint(os, &caps, None, Some(&base), Some(usage))?;
        self.normalize_profile_fp(&generated, proxy_id)
    }

    fn normalize_profile_fp(
        &self,
        fp: &FingerprintConfig,
        proxy_id: Option<&str>,
    ) -> AppResult<FingerprintConfig> {
        let caps = self.capabilities_or_preview();
        let canon = canonical_fingerprint(fp, &caps)?;
        let proxy = match proxy_id {
            Some(pid) => self.repos.proxies.get(pid)?,
            None => None,
        };
        let proxy_geo = proxy.as_ref().map(|p| ProxyGeo {
            country_code: p.country_code.clone(),
            country_name: p.country_name.clone(),
            region: p.region.clone(),
            city: p.city.clone(),
            timezone: p.timezone.clone(),
            latitude: p.latitude,
            longitude: p.longitude,
        });
        if let Some(p) = proxy {
            if p.country_code.is_none() {
                let pid_bg = p.id;
                let repos_bg = self.repos.clone();
                let checker_bg = self.checker.clone();
                let limiter_bg = self.limiter.clone();
                let emit_bg = self.emit.clone();
                tokio::spawn(async move {
                    if let (Ok(Some(pr)), Ok(Some(sec))) =
                        (repos_bg.proxies.get(&pid_bg), repos_bg.proxies.secrets(&pid_bg))
                    {
                        let up = UpstreamProxy::new(
                            pr.id,
                            pr.proxy_type,
                            pr.host,
                            pr.port,
                            pr.username,
                            sec.password,
                            sec.change_ip_url,
                        );
                        if let Ok(outcome) =
                            limiter_bg.run(None, || checker_bg.check(&up, None)).await
                        {
                            if let Ok(saved) = repos_bg.proxies.save_check(&pid_bg, &outcome) {
                                if let Ok(val) = serde_json::to_value(&ProxiesChangedEvent {
                                    upserted: vec![saved],
                                    removed_ids: Vec::new(),
                                }) {
                                    emit_bg("proxies.changed", val);
                                }
                            }
                        }
                    }
                });
            }
        }
        Ok(sync_fingerprint(&canon, proxy_geo.as_ref(), &self.host_locale()))
    }

    fn emit_profiles_and_fp(&self, profiles: &[Profile]) {
        if profiles.is_empty() {
            return;
        }
        self.emit_event(
            "profiles.changed",
            &ProfilesChangedEvent {
                upserted: profiles.iter().map(|p| p.to_list_item()).collect(),
                removed_ids: Vec::new(),
            },
        );
        for p in profiles {
            self.emit_event(
                "fingerprint.changed",
                &FingerprintChangedEvent {
                    profile_id: p.id.clone(),
                },
            );
        }
    }

    async fn delete_profiles_permanently(&self, ids: &[String]) -> AppResult<BulkCountResult> {
        let mut count = 0usize;
        for id in unique_strings(ids) {
            let Some(profile) = self.repos.profiles.get(&id)? else {
                continue;
            };
            if profile.deleted_at.is_none() {
                continue;
            }
            self.runtime.stop(&id).await?;
            if self.runtime.status(&id).is_active() {
                return Err(AppError::new(
                    ErrorCode::ProfileRunning,
                    "O perfil ainda está aberto",
                ));
            }
            let Some(cur) = self.repos.profiles.get(&id)? else {
                continue;
            };
            if cur.deleted_at.is_none() {
                continue;
            }
            self.stage_and_delete_profile_dir(&id)?;
            let removed = match self.repos.profiles.delete_many(&[id.clone()]) {
                Ok(n) => n,
                Err(err) => {
                    let _ = self.rollback_profile_dir(&id);
                    return Err(err);
                }
            };
            self.emit_event(
                "profiles.changed",
                &ProfilesChangedEvent {
                    upserted: Vec::new(),
                    removed_ids: vec![id.clone()],
                },
            );
            if let Err(err) = self.finish_profile_dir_deletion(&id) {
                self.logger.warn(format!(
                    "Limpeza de pasta pendente para {id} será retomada ao reiniciar: {}",
                    err.message
                ));
                return Err(AppError::io(
                    "Registro excluído; a limpeza da pasta será retomada ao reiniciar",
                ));
            }
            count += removed;
        }
        Ok(BulkCountResult { count })
    }

    fn save_extension_package(
        &self,
        pkg: crate::db::extensions::ExtensionPackage,
    ) -> AppResult<ExtensionImportResult> {
        if pkg.id == FACET_EXTENSION_ID && pkg.source != ExtensionSource::Builtin {
            return Err(builtin_conflict());
        }
        let now = Utc::now().timestamp_millis();
        let res = self.repos.extensions.save_package(&pkg, now);
        self.extension_store.settle(&pkg.id, &pkg.dir_name);
        let _ = self.extension_runtime.collect_garbage();
        let (summary, previous) = res?;
        self.emit_event(
            "extensions.changed",
            &ExtensionsChangedEvent {
                upserted: vec![summary.clone()],
                removed_ids: Vec::new(),
            },
        );
        let (status, prev_ver) = match previous {
            None => (ExtensionImportStatus::Added, None),
            Some(prev) if prev.package.version != pkg.version => (
                ExtensionImportStatus::Updated,
                Some(prev.package.version),
            ),
            Some(prev) => (
                ExtensionImportStatus::Reinstalled,
                Some(prev.package.version),
            ),
        };
        Ok(ExtensionImportResult {
            extension: summary,
            status,
            previous_version: prev_ver,
        })
    }

    async fn cookie_status(&self, id: &str) -> AppResult<CookieStatus> {
        let pending = self.repos.pending_cookies.status(id)?;
        let running = self.runtime.client(id).await.is_some();
        Ok(CookieStatus {
            pending: pending.map(|p| p.0).unwrap_or(0),
            pending_at: pending.map(|p| p.1),
            running,
        })
    }

    async fn read_profile_cookies(&self, id: &str) -> AppResult<Vec<BrowserCookie>> {
        let pending = self.repos.pending_cookies.get(id)?.unwrap_or_default();
        if let Some(client) = self.runtime.client(id).await {
            let live = read_cookies_cdp(&client).await?;
            return Ok(merge_cookie_lists(&live, &pending));
        }
        let dir = self.files.lock().unwrap().directory(id)?;
        if !dir.exists() {
            return Ok(pending);
        }
        let settings = self.repos.settings.load()?;
        let offline = match self.engine.open_offline(&dir, &settings).await {
            Ok(b) => b,
            Err(err) if err.code == ErrorCode::BrowserNotFound => return Ok(pending),
            Err(err) => return Err(err),
        };
        let res = read_cookies_cdp(&offline.client).await;
        let _ = offline.close().await;
        let live = res?;
        Ok(merge_cookie_lists(&live, &pending))
    }

    async fn check_proxies(&self, ids: &[String]) -> AppResult<Vec<ProxyCheckResult>> {
        let targets = self.repos.proxies.get_many(ids)?;
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let cancel = self.proxy_check_cancel.lock().unwrap().clone();
        {
            let mut st = self.proxy_check_state.lock().unwrap();
            if st.batches == 0 {
                st.done = 0;
                st.online = 0;
                st.offline = 0;
                st.total = 0;
            }
            st.batches += 1;
            st.total += targets.len();
            self.emit_event(
                "proxies.checkProgress",
                &ProxyCheckProgress {
                    running: true,
                    total: st.total,
                    done: st.done,
                    online: st.online,
                    offline: st.offline,
                },
            );
        }

        let stop_poller = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_poller_bg = stop_poller.clone();
        let state_poller = self.proxy_check_state.clone();
        let emit_poller = self.emit.clone();
        let poller = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(PROGRESS_INTERVAL_MS)).await;
                if stop_poller_bg.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                let snap = {
                    let st = state_poller.lock().unwrap();
                    ProxyCheckProgress {
                        running: st.batches > 0,
                        total: st.total,
                        done: st.done,
                        online: st.online,
                        offline: st.offline,
                    }
                };
                if let Ok(val) = serde_json::to_value(&snap) {
                    emit_poller("proxies.checkProgress", val);
                }
            }
        });

        let futs = targets.into_iter().map(|proxy| {
            let cancel_ref = cancel.clone();
            let repos_bg = self.repos.clone();
            let checker_bg = self.checker.clone();
            let limiter_bg = self.limiter.clone();
            let state_bg = self.proxy_check_state.clone();
            let emit_bg = self.emit.clone();
            async move {
                let secrets = repos_bg.proxies.secrets(&proxy.id).ok().flatten();
                let upstream = UpstreamProxy::new(
                    proxy.id.clone(),
                    proxy.proxy_type,
                    proxy.host.clone(),
                    proxy.port,
                    proxy.username.clone(),
                    secrets.as_ref().and_then(|s| s.password.clone()),
                    secrets.and_then(|s| s.change_ip_url),
                );
                let res = limiter_bg
                    .run(Some(&cancel_ref), || {
                        checker_bg.check(&upstream, Some(&cancel_ref))
                    })
                    .await;
                let outcome = match res {
                    Ok(out) => {
                        if out.error.as_ref().is_some_and(|e| e.code == ErrorCode::Cancelled) {
                            let mut st = state_bg.lock().unwrap();
                            st.done += 1;
                            return ProxyCheckResult {
                                id: proxy.id,
                                outcome: out,
                            };
                        }
                        if let Ok(saved) = repos_bg.proxies.save_check(&proxy.id, &out) {
                            if let Ok(val) = serde_json::to_value(&ProxiesChangedEvent {
                                upserted: vec![saved],
                                removed_ids: Vec::new(),
                            }) {
                                emit_bg("proxies.changed", val);
                            }
                        }
                        let mut st = state_bg.lock().unwrap();
                        st.done += 1;
                        if out.status == ProxyCheckStatus::Online {
                            st.online += 1;
                        } else {
                            st.offline += 1;
                        }
                        out
                    }
                    Err(_) => {
                        let out = ProxyCheckOutcome {
                            status: ProxyCheckStatus::Offline,
                            latency_ms: None,
                            exit_ip: None,
                            country_code: None,
                            country_name: None,
                            region: None,
                            city: None,
                            timezone: None,
                            latitude: None,
                            longitude: None,
                            error: Some(AppErrorPayload {
                                code: ErrorCode::Cancelled,
                                message: "Verificação cancelada".to_string(),
                                details: None,
                            }),
                            checked_at: Utc::now().timestamp_millis(),
                        };
                        let mut st = state_bg.lock().unwrap();
                        st.done += 1;
                        out
                    }
                };
                ProxyCheckResult {
                    id: proxy.id,
                    outcome,
                }
            }
        });

        let results = join_all(futs).await;
        stop_poller.store(true, std::sync::atomic::Ordering::Release);
        poller.abort();

        let final_snap = {
            let mut st = self.proxy_check_state.lock().unwrap();
            st.batches = st.batches.saturating_sub(1);
            ProxyCheckProgress {
                running: st.batches > 0,
                total: st.total,
                done: st.done,
                online: st.online,
                offline: st.offline,
            }
        };
        self.emit_event("proxies.checkProgress", &final_snap);
        Ok(results)
    }
}

fn validate_cloud_config(config: &crate::models::cloud::CloudSyncConfig) -> AppResult<()> {
    let ep = config.endpoint.trim();
    if ep.chars().count() > 2048 {
        return Err(single_issue("config.endpoint", "tooLong"));
    }
    if !ep.is_empty() && !is_http_url(ep) {
        return Err(single_issue("config.endpoint", "invalidUrl"));
    }
    if config.bucket.trim().chars().count() > 255 {
        return Err(single_issue("config.bucket", "tooLong"));
    }
    if config.region.trim().chars().count() > 128 {
        return Err(single_issue("config.region", "tooLong"));
    }
    if config.prefix.trim().chars().count() > 512 {
        return Err(single_issue("config.prefix", "tooLong"));
    }
    if config.access_key_id.trim().chars().count() > 256 {
        return Err(single_issue("config.accessKeyId", "tooLong"));
    }
    Ok(())
}

fn collect_runtime_actions(results: Vec<(String, AppResult<()>)>) -> RuntimeActionResult {
    let mut done = Vec::new();
    let mut failed = Vec::new();
    for (id, res) in results {
        match res {
            Ok(()) => done.push(id),
            Err(err) => failed.push(RuntimeActionFailure {
                id,
                error: to_error_payload(err),
            }),
        }
    }
    RuntimeActionResult { done, failed }
}

fn unique_strings(items: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::{ContainerOptions, HeadlessDialogProvider};
    use crate::paths::AppPaths;
    use crate::secrets::TestSecretBox;
    use std::sync::Mutex as StdMutex;
    use tempfile::tempdir;

    fn make_test_container() -> (
        tempfile::TempDir,
        Arc<FacetContainer>,
        Arc<StdMutex<Vec<(String, Value)>>>,
        Arc<HeadlessDialogProvider>,
    ) {
        unsafe {
            std::env::set_var("FACET_TEST_BUNDLED_BROWSER", "none");
            std::env::set_var("FACET_TEST_SECRETS", "1");
            std::env::set_var("FACET_TEST_REAL_IP_URL", "http://127.0.0.1:1/ip");
            std::env::set_var("FACET_TEST_GITHUB_API_URL", "http://127.0.0.1:1");
            std::env::set_var("FACET_TEST_TRACE_URL", "http://127.0.0.1:1/trace");
            std::env::set_var("FACET_TEST_GEOIP_URL", "http://127.0.0.1:1/geo");
            std::env::set_var("FACET_TEST_WEBSTORE_URL", "http://127.0.0.1:1/webstore");
        }
        let dir = tempdir().unwrap();
        let paths = AppPaths::from_user_data(dir.path());
        let events = Arc::new(StdMutex::new(Vec::new()));
        let events_clone = events.clone();
        let emit = Arc::new(move |ch: &str, payload: Value| {
            events_clone.lock().unwrap().push((ch.to_string(), payload));
        });
        let dialogs = Arc::new(HeadlessDialogProvider::new());
        let mut opts = ContainerOptions::headless(paths, emit);
        opts.dialogs = dialogs.clone();
        opts.secrets = Some(Arc::new(TestSecretBox));
        let container = FacetContainer::build(opts).unwrap();
        (dir, container, events, dialogs)
    }

    #[tokio::test]
    async fn rpc_covers_all_channels_declared_in_channels_ts() {
        let channels_ts = include_str!("../../../src/shared/ipc/channels.ts");
        let start = channels_ts.find("export const INVOKE_CHANNELS = [").unwrap();
        let end = channels_ts[start..].find("] as const").unwrap() + start;
        let block = &channels_ts[start..end];
        let channels: Vec<&str> = block
            .lines()
            .filter_map(|line| {
                let t = line.trim();
                t.strip_prefix('\'')?.strip_suffix("',")
            })
            .collect();
        assert_eq!(channels.len(), 90);

        let (_dir, container, _events, _dialogs) = make_test_container();
        container.initialize().await.unwrap();

        for ch in channels {
            let res = container.dispatch_invoke(ch, Value::Null).await;
            if let IpcResult::Err(err) = res {
                assert_ne!(
                    err.code,
                    ErrorCode::UnknownChannel,
                    "Channel {ch} returned UnknownChannel!"
                );
            }
        }
        let unknown = container.dispatch_invoke("does.not.exist", Value::Null).await;
        match unknown {
            IpcResult::Err(err) => assert_eq!(err.code, ErrorCode::UnknownChannel),
            _ => panic!("expected UnknownChannel"),
        }
        container.shutdown().await;
    }

    #[tokio::test]
    async fn rpc_e2e_crud_validation_conflicts_transfer_and_backup() {
        let (_dir, container, events, dialogs) = make_test_container();
        container.initialize().await.unwrap();

        // 1. app.getInfo
        let info_res = container.dispatch_invoke("app.getInfo", Value::Null).await;
        let IpcResult::Ok(info_val) = info_res else {
            panic!("app.getInfo failed");
        };
        assert_eq!(info_val["versions"]["electron"], "Tauri 2 (Rust)");
        assert_eq!(info_val["versions"]["node"], "Rust Native");

        // 2. settings.get & settings.update
        let IpcResult::Ok(st) = container.dispatch_invoke("settings.get", Value::Null).await else {
            panic!("settings.get failed");
        };
        assert_eq!(st["defaultBrowser"], "ungoogled");

        let IpcResult::Err(bad_url) = container
            .dispatch_invoke("settings.update", json!({ "startPage": "ftp://invalid" }))
            .await
        else {
            panic!("expected validation error");
        };
        assert_eq!(bad_url.code, ErrorCode::ValidationError);

        // 3. groups & tags CRUD + duplicateName conflict
        let IpcResult::Ok(grp) = container
            .dispatch_invoke("groups.create", json!({ "name": "VIP", "color": "#5B5BF7" }))
            .await
        else {
            panic!("groups.create failed");
        };
        let gid = grp["id"].as_str().unwrap().to_string();

        let IpcResult::Err(dup_grp) = container
            .dispatch_invoke("groups.create", json!({ "name": "vip", "color": "#5B5BF7" }))
            .await
        else {
            panic!("expected conflict");
        };
        assert_eq!(dup_grp.code, ErrorCode::Conflict);
        assert_eq!(dup_grp.details.unwrap()["reason"], "duplicateName");

        // 4. proxies CRUD + duplicateEndpoint conflict
        let IpcResult::Ok(px) = container
            .dispatch_invoke(
                "proxies.create",
                json!({
                    "name": "Local",
                    "type": "http",
                    "host": "127.0.0.1",
                    "port": 8080,
                    "username": "u1",
                    "password": "p1",
                    "changeIpUrl": "",
                    "notes": ""
                }),
            )
            .await
        else {
            panic!("proxies.create failed");
        };
        let px_id = px["id"].as_str().unwrap().to_string();

        let IpcResult::Err(dup_px) = container
            .dispatch_invoke(
                "proxies.create",
                json!({
                    "name": "Dup",
                    "type": "http",
                    "host": "127.0.0.1",
                    "port": 8080,
                    "username": "u1",
                    "password": "p2",
                    "changeIpUrl": "",
                    "notes": ""
                }),
            )
            .await
        else {
            panic!("expected duplicateEndpoint");
        };
        assert_eq!(dup_px.code, ErrorCode::Conflict);
        assert_eq!(dup_px.details.unwrap()["reason"], "duplicateEndpoint");

        // 5. profiles CRUD + update double-option null clearing + trash conflict
        let IpcResult::Ok(prof) = container
            .dispatch_invoke(
                "profiles.create",
                json!({
                    "name": "Profile Alpha",
                    "os": "linux",
                    "groupId": gid,
                    "proxyId": px_id,
                    "tagIds": [],
                    "color": "#5B5BF7",
                    "notes": "hello",
                    "launchOptions": {
                        "startupUrls": [],
                        "window": null,
                        "restoreTabs": false,
                        "extraArgs": []
                    }
                }),
            )
            .await
        else {
            panic!("profiles.create failed");
        };
        let pid = prof["id"].as_str().unwrap().to_string();
        assert_eq!(prof["groupId"], gid);

        // Clear groupId with explicit null
        let IpcResult::Ok(updated_prof) = container
            .dispatch_invoke(
                "profiles.update",
                json!({ "id": pid, "patch": { "groupId": null } }),
            )
            .await
        else {
            panic!("profiles.update failed");
        };
        assert!(updated_prof["groupId"].is_null());

        // Trash & trashed conflict
        let IpcResult::Ok(trashed) = container
            .dispatch_invoke("profiles.trash", json!({ "ids": [pid] }))
            .await
        else {
            panic!("profiles.trash failed");
        };
        assert_eq!(trashed["count"], 1);

        let IpcResult::Err(trash_err) = container
            .dispatch_invoke(
                "profiles.update",
                json!({ "id": pid, "patch": { "name": "Nope" } }),
            )
            .await
        else {
            panic!("expected trashed conflict");
        };
        assert_eq!(trash_err.code, ErrorCode::Conflict);
        assert_eq!(trash_err.details.unwrap()["reason"], "trashed");

        // Restore
        let IpcResult::Ok(restored) = container
            .dispatch_invoke("profiles.restore", json!({ "ids": [pid] }))
            .await
        else {
            panic!("profiles.restore failed");
        };
        assert_eq!(restored["count"], 1);

        // 6. Export + import roundtrip using HeadlessDialogProvider
        let export_zip = _dir.path().join("export-test.zip");
        dialogs.set_path(Some(export_zip.clone()));
        let IpcResult::Ok(exp_res) = container
            .dispatch_invoke(
                "transfer.export",
                json!({
                    "jobId": Uuid::new_v4().to_string(),
                    "ids": [pid],
                    "options": {
                        "browserData": false,
                        "cookies": true,
                        "extensions": false,
                        "proxy": true,
                        "proxySecrets": false,
                        "password": null
                    }
                }),
            )
            .await
        else {
            panic!("transfer.export failed");
        };
        assert_eq!(exp_res["profiles"], 1);
        assert!(export_zip.exists());

        let IpcResult::Ok(preview) = container
            .dispatch_invoke("transfer.pickImport", Value::Null)
            .await
        else {
            panic!("transfer.pickImport failed");
        };
        let token = preview["token"].as_str().unwrap().to_string();
        let key = preview["profiles"][0]["key"].as_str().unwrap().to_string();

        let IpcResult::Ok(imp_res) = container
            .dispatch_invoke(
                "transfer.import",
                json!({
                    "token": token,
                    "jobId": Uuid::new_v4().to_string(),
                    "keys": [key]
                }),
            )
            .await
        else {
            panic!("transfer.import failed");
        };
        assert_eq!(imp_res["createdIds"].as_array().unwrap().len(), 1);

        // 7. Backup run
        dialogs.set_path(None);
        let IpcResult::Ok(bk_res) = container
            .dispatch_invoke(
                "backup.run",
                json!({
                    "jobId": Uuid::new_v4().to_string(),
                    "includeProfiles": false
                }),
            )
            .await
        else {
            panic!("backup.run failed");
        };
        assert!(bk_res["fileName"].as_str().unwrap().starts_with("facet-backup-"));

        // Verify events emitted
        assert!(!events.lock().unwrap().is_empty());
        container.shutdown().await;
    }
}
