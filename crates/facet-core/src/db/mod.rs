use rusqlite::Connection;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::{AppError, AppResult};
use crate::secrets::SecretBox;

pub mod browser_cache;
pub mod cloud_profiles;
pub mod extensions;
pub mod groups;
pub mod migrations;
pub mod pending_cookies;
pub mod profiles;
pub mod proxies;
pub mod secret_settings;
pub mod sessions;
pub mod settings;
pub mod tags;

pub use browser_cache::BrowserCacheRepository;
pub use cloud_profiles::CloudProfilesRepository;
pub use extensions::ExtensionRepository;
pub use groups::GroupRepository;
pub use pending_cookies::PendingCookieRepository;
pub use profiles::{ProfileDbPatch, ProfileRepository};
pub use proxies::{NewProxy, ProxyEndpoint, ProxyRepoPatch, ProxyRepository, ProxySecrets};
pub use secret_settings::{SecretSettingKey, SecretSettingsRepository};
pub use sessions::SessionRepository;
pub use settings::SettingsRepository;
pub use tags::TagRepository;

pub struct Database {
    conn: Mutex<Connection>,
}

impl Database {
    pub fn open(path: &Path) -> AppResult<(Arc<Self>, usize)> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::init_connection(conn)
    }

    pub fn open_in_memory() -> AppResult<(Arc<Self>, usize)> {
        let conn = Connection::open_in_memory()?;
        Self::init_connection(conn)
    }

    fn init_connection(conn: Connection) -> AppResult<(Arc<Self>, usize)> {
        conn.busy_timeout(Duration::from_millis(5000))?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;
            PRAGMA synchronous = NORMAL;
            PRAGMA mmap_size = 67108864;
            "#,
        )?;
        let broken = migrations::apply_migrations(&conn)?;
        Ok((
            Arc::new(Self {
                conn: Mutex::new(conn),
            }),
            broken,
        ))
    }

    pub fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> AppResult<T>) -> AppResult<T> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| AppError::internal("Database mutex poisoned"))?;
        f(&guard)
    }

    pub fn with_tx<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> AppResult<T>,
    ) -> AppResult<T> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| AppError::internal("Database mutex poisoned"))?;
        let tx = guard.transaction()?;
        let result = f(&tx)?;
        tx.commit()?;
        Ok(result)
    }
}

pub fn is_unique_constraint(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::ConstraintViolation,
                extended_code,
            },
            _
        ) if *extended_code == 2067 || *extended_code == 1555
    ) || err
        .to_string()
        .contains("UNIQUE constraint failed")
}

pub struct Repositories {
    pub db: Arc<Database>,
    pub profiles: ProfileRepository,
    pub groups: GroupRepository,
    pub tags: TagRepository,
    pub proxies: ProxyRepository,
    pub extensions: ExtensionRepository,
    pub pending_cookies: PendingCookieRepository,
    pub settings: SettingsRepository,
    pub secret_settings: SecretSettingsRepository,
    pub sessions: SessionRepository,
    pub browser_cache: BrowserCacheRepository,
    pub cloud_profiles: CloudProfilesRepository,
}

impl Repositories {
    pub fn new(
        db: Arc<Database>,
        secrets: Arc<dyn SecretBox>,
        legacy_settings_file: Option<&Path>,
        initial_settings: Option<&crate::models::settings::SettingsPatch>,
    ) -> AppResult<Self> {
        let settings = SettingsRepository::new(db.clone());
        settings.init(legacy_settings_file, initial_settings)?;
        Ok(Self {
            profiles: ProfileRepository::new(db.clone()),
            groups: GroupRepository::new(db.clone()),
            tags: TagRepository::new(db.clone()),
            proxies: ProxyRepository::new(db.clone(), secrets.clone()),
            extensions: ExtensionRepository::new(db.clone(), secrets.clone()),
            pending_cookies: PendingCookieRepository::new(db.clone(), secrets.clone()),
            settings,
            secret_settings: SecretSettingsRepository::new(db.clone(), secrets),
            sessions: SessionRepository::new(db.clone()),
            browser_cache: BrowserCacheRepository::new(db.clone()),
            cloud_profiles: CloudProfilesRepository::new(db.clone()),
            db,
        })
    }
}
