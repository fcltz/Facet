pub const APP_NAME: &str = "Facet Browsers Antidetect";
/// Original data folder name; remains stable across brand updates.
pub const APP_DATA_DIRECTORY: &str = "Facet";
pub const APP_USER_MODEL_ID: &str = "app.facet.desktop";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Development stage delivered in this release.
pub const CURRENT_STAGE: u32 = 6;

pub const DESKTOP_OS_LIST: &[&str] = &["windows", "macos", "linux"];
pub const MOBILE_OS_LIST: &[&str] = &["android", "ios"];
pub const OS_LIST: &[&str] = &["windows", "macos", "linux", "android", "ios"];

/// Only Ungoogled Chromium is supported in the Rust rewrite.
pub const BROWSER_KINDS: &[&str] = &["ungoogled"];
pub const DEFAULT_BROWSER: &str = "ungoogled";
pub const BROWSER_NAME_UNGOOGLED: &str = "Ungoogled Chromium";

pub const THEMES: &[&str] = &["light", "dark", "system"];
pub const LANGUAGES: &[&str] = &["pt-BR", "en", "es"];
pub const GEOIP_PROVIDERS: &[&str] = &["auto", "ipwhois", "geojs", "ipinfo", "ipapi"];

pub const COLOR_PALETTE: [&str; 12] = [
    "#5B5BF7", "#3B82F6", "#06B6D4", "#14B8A6", "#22C55E", "#84CC16", "#EAB308", "#F97316",
    "#EF4444", "#EC4899", "#A855F7", "#64748B",
];
pub const DEFAULT_COLOR: &str = COLOR_PALETTE[0];

/// Fallback Chromium major version used only before probing the executable.
pub const PREVIEW_ENGINE_MAJOR: u32 = 158;

/// Built-in Facet extension ID derived from its manifest public key.
pub const FACET_EXTENSION_ID: &str = "afidfmghojomlblkphfndjnaipnmcglb";
pub const FACET_EXTENSION_ORIGIN: &str = "chrome-extension://afidfmghojomlblkphfndjnaipnmcglb";
pub const FACET_USAGE_URL: &str = "http://usage.facet.test/";
pub const FACET_USAGE_HEADER: &str = "x-facet-usage";

/// Flags managed by Facet that user `extraArgs` cannot override.
pub const RESERVED_ARG_PREFIXES: &[&str] = &[
    "--user-data-dir",
    "--profile-directory",
    "--remote-debugging-",
    "--proxy-",
    "--no-proxy-server",
    "--load-extension",
    "--disable-extensions-except",
    "--enable-unsafe-extension-debugging",
    "--disable-blink-features",
    "--headless",
    "--user-agent",
    "--lang",
    "--restore-last-session",
    "--no-startup-window",
    "--app",
    "--incognito",
    "--guest",
    "--no-sandbox",
    "--disable-web-security",
    "--profile",
];

pub struct Limits {
    pub name_max: usize,
    pub group_name_max: usize,
    pub tag_name_max: usize,
    pub notes_max: usize,
    pub tags_per_profile_max: usize,
    pub startup_urls_max: usize,
    pub extra_args_max: usize,
    pub bulk_create_max: usize,
    pub bulk_prefix_max: usize,
    pub ids_per_call_max: usize,
    pub proxy_name_max: usize,
    pub proxy_credential_max: usize,
    pub proxy_change_url_max: usize,
    pub proxy_import_max_lines: usize,
    pub proxy_import_max_chars: usize,
    pub extensions_per_profile_max: usize,
    pub extension_ids_per_call_max: usize,
    pub extension_archive_max_bytes: usize,
    pub extension_unpacked_max_bytes: usize,
    pub extension_max_entries: usize,
    pub extension_path_max: usize,
    pub extension_config_max_bytes: usize,
    pub extension_icon_max_bytes: usize,
    pub extension_web_store_input_max: usize,
    pub cookies_import_max_bytes: usize,
    pub cookies_import_max: usize,
    pub cookie_max_bytes: usize,
    pub cookie_path_max: usize,
    pub transfer_profiles_max: usize,
    pub transfer_max_bytes: u64,
    pub transfer_max_entries: usize,
    pub transfer_json_max_bytes: usize,
    pub transfer_password_min: usize,
    pub transfer_password_max: usize,
    pub backup_keep_max: usize,
    pub profiles_root_max: usize,
}

pub const LIMITS: Limits = Limits {
    name_max: 120,
    group_name_max: 60,
    tag_name_max: 40,
    notes_max: 5000,
    tags_per_profile_max: 20,
    startup_urls_max: 20,
    extra_args_max: 30,
    bulk_create_max: 500,
    bulk_prefix_max: 60,
    ids_per_call_max: 10_000,
    proxy_name_max: 80,
    proxy_credential_max: 512,
    proxy_change_url_max: 2048,
    proxy_import_max_lines: 5000,
    proxy_import_max_chars: 1_000_000,
    extensions_per_profile_max: 50,
    extension_ids_per_call_max: 1000,
    extension_archive_max_bytes: 200 * 1024 * 1024,
    extension_unpacked_max_bytes: 500 * 1024 * 1024,
    extension_max_entries: 20_000,
    extension_path_max: 250,
    extension_config_max_bytes: 256 * 1024,
    extension_icon_max_bytes: 256 * 1024,
    extension_web_store_input_max: 2048,
    cookies_import_max_bytes: 20 * 1024 * 1024,
    cookies_import_max: 50_000,
    cookie_max_bytes: 4096,
    cookie_path_max: 1024,
    transfer_profiles_max: 500,
    transfer_max_bytes: 50 * 1024 * 1024 * 1024,
    transfer_max_entries: 1_000_000,
    transfer_json_max_bytes: 32 * 1024 * 1024,
    transfer_password_min: 8,
    transfer_password_max: 256,
    backup_keep_max: 100,
    profiles_root_max: 150,
};
