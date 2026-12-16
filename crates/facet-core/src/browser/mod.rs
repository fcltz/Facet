pub mod cdp;
pub mod cookies;
pub mod data;
pub mod extensions;
pub mod fingerprint;
pub mod fingerprint_scripts;
pub mod identity;
pub mod launcher;
pub mod preferences;
pub mod process;
pub mod taskbar;
pub mod updater;

#[cfg(test)]
mod tests;

pub use cdp::{parse_devtools_active_port, wait_for_devtools_port, CdpClient, CdpEvent};
pub use cookies::{
    filter_valid_cookies, from_cdp_cookie, is_expired, merge_cookie_lists, parse_cookies,
    read_cookies_cdp, serialize_cookies, to_cdp_cookie, validate_cookie, write_cookies_cdp,
    PendingCookieApplier,
};
pub use data::{
    accept_languages_from, build_ua_brands, create_default_fingerprint, device_screen,
    fingerprint_device, hardware_concurrency_presets, languages_for_country, mobile_device,
    mobile_devices_for, plausible_hardware, same_screen, screen_key, screen_presets,
    valid_language, valid_timezone, DefaultFingerprintOptions, MobileDevice, ANDROID_DEVICES,
    DEVICE_MEMORY_PRESETS, IOS_DEVICES,
};
pub use extensions::{
    apply_extension_config, capture_extension_config, ensure_builtin_facet,
    extension_id_from_digest, extension_id_from_key, extension_id_from_key_base64,
    extension_id_from_path, is_crx, is_extension_id, open_extension_page, parse_crx, read_manifest,
    unpack_zip, validate_entry_name, validate_extension_config_json, CrxPackage,
    ExtensionInstaller, ExtensionLaunch, ExtensionRuntime, ExtensionStore, InstallRequest,
    StartupTabGuard, UnpackLimits, UnpackResult, WebStoreClient,
};
pub use fingerprint::{
    apply_fingerprint_to_target, canonical_fingerprint, capabilities_for, fallback_brands,
    generate_fingerprint, geo_permission, hardware_combinations, host_os, preview_capabilities,
    probe_browser_info, resolve_fingerprint, same_fingerprint, sync_fingerprint, track_fingerprint,
    FingerprintController, HostLocale,
};
pub use fingerprint_scripts::{document_script, worker_script, OBSERVE_FINGERPRINT};
pub use identity::{
    badge_ico, badge_png, identity_label, rename_identity, ungroup_identity_tabs,
    ProfileIdentityFiles, ProfileIdentityStore, IDENTITY_EXTENSION_ID, IDENTITY_EXTENSION_KEY,
};
pub use launcher::{
    build_ungoogled_launch_args, filter_extra_args, is_reserved_arg, is_web_url, profile_window,
    recover_identity, BrowserRuntime, BrowserRuntimeDeps, LaunchEnvironment, LaunchedBrowser,
    NoopNetwork, OfflineBrowser, PageTracker, ProfileFiles, RuntimeNetwork, UngoogledEngine,
    DEFAULT_WINDOW, MAX_CONCURRENT_LAUNCHES, RESTORE_SESSION_FLAG, UNGOOGLED_NOISE_FLAGS,
};
pub use preferences::{
    clear_native_session, patch_preferences, pin_extensions, prepare_preferences, set_pdf_viewer,
    ungoogled_cookie_controls, PreferenceOptions, WebrtcPolicy,
};
pub use process::{
    assert_directory_idle, find_processes, identity_still_matches, inspect_process,
    matches_identity, parse_singleton_lock_pid, process_uses_directory, same_path,
    split_command_line, terminate_owned_process, wait_for_exit, ProcessIdentity,
};
pub use taskbar::{WindowIdentity, WindowIdentityTarget};
pub use updater::{
    extract_tar_xz, extract_zip, parse_sha256_digest, read_current_manifest, resolve_executable,
    select_release_asset, sha256_file_hex, BrowserUpdateStatus, BrowserUpdater,
    CurrentBrowserManifest, GithubRelease, GithubReleaseAsset, ResolvedBrowser, TargetPlatform,
};
