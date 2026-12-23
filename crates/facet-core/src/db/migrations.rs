use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

use crate::error::AppResult;

struct MigrationDef {
    tag: &'static str,
    when: i64,
    sql: &'static str,
}

const MIGRATIONS: &[MigrationDef] = &[
    MigrationDef {
        tag: "0000_initial",
        when: 1795565838401,
        sql: include_str!("../../../../drizzle/0000_initial.sql"),
    },
    MigrationDef {
        tag: "0001_proxy_secrets_and_session_proxy",
        when: 1795587326630,
        sql: include_str!("../../../../drizzle/0001_proxy_secrets_and_session_proxy.sql"),
    },
    MigrationDef {
        tag: "0002_drop_plain_change_ip_url",
        when: 1795587334531,
        sql: include_str!("../../../../drizzle/0002_drop_plain_change_ip_url.sql"),
    },
    MigrationDef {
        tag: "0003_extensions",
        when: 1795627598533,
        sql: include_str!("../../../../drizzle/0003_extensions.sql"),
    },
    MigrationDef {
        tag: "0004_fingerprint_sessions",
        when: 1795634433416,
        sql: include_str!("../../../../drizzle/0004_fingerprint_sessions.sql"),
    },
    MigrationDef {
        tag: "0005_pending_cookies",
        when: 1795653604839,
        sql: include_str!("../../../../drizzle/0005_pending_cookies.sql"),
    },
    MigrationDef {
        tag: "0006_profile_serial",
        when: 1795667820052,
        sql: include_str!("../../../../drizzle/0006_profile_serial.sql"),
    },
    MigrationDef {
        tag: "0007_reset_proxy_checks",
        when: 1795690000000,
        sql: include_str!("../../../../drizzle/0007_reset_proxy_checks.sql"),
    },
    MigrationDef {
        tag: "0008_fingerprint_history",
        when: 1795709678196,
        sql: include_str!("../../../../drizzle/0008_fingerprint_history.sql"),
    },
    MigrationDef {
        tag: "0009_builtin_extension",
        when: 1795727648816,
        sql: include_str!("../../../../drizzle/0009_builtin_extension.sql"),
    },
    MigrationDef {
        tag: "0010_profile_browser",
        when: 1795740924034,
        sql: include_str!("../../../../drizzle/0010_profile_browser.sql"),
    },
    MigrationDef {
        tag: "0011_ungoogled_only_and_cloud",
        when: 1795750000000,
        sql: include_str!("../../../../drizzle/0011_ungoogled_only_and_cloud.sql"),
    },
];

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

fn is_fk_pragma(stmt: &str) -> bool {
    let trimmed = stmt.trim();
    trimmed.eq_ignore_ascii_case("PRAGMA foreign_keys=OFF;")
        || trimmed.eq_ignore_ascii_case("PRAGMA foreign_keys=OFF")
        || trimmed.eq_ignore_ascii_case("PRAGMA foreign_keys=ON;")
        || trimmed.eq_ignore_ascii_case("PRAGMA foreign_keys=ON")
        || trimmed.eq_ignore_ascii_case("PRAGMA foreign_keys = OFF;")
        || trimmed.eq_ignore_ascii_case("PRAGMA foreign_keys = OFF")
        || trimmed.eq_ignore_ascii_case("PRAGMA foreign_keys = ON;")
        || trimmed.eq_ignore_ascii_case("PRAGMA foreign_keys = ON")
}

fn profiles_has_ungoogled_only_check(profiles_sql: &str) -> bool {
    let normalized: String = profiles_sql
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
        .replace('"', "")
        .replace('`', "");
    normalized.contains("browser")
        && normalized.contains("'ungoogled'")
        && normalized.contains("check")
        && !normalized.contains("'brave'")
        && !normalized.contains("'chrome'")
        && !normalized.contains("'opera'")
}

const POST_0011_TABLES_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS `browser_capabilities_cache` (
	`executable_path` text PRIMARY KEY NOT NULL,
	`file_size` integer NOT NULL,
	`mtime_ms` integer NOT NULL,
	`capabilities_json` text NOT NULL,
	`updated_at` integer NOT NULL
);
CREATE TABLE IF NOT EXISTS `cloud_profiles` (
	`profile_id` text PRIMARY KEY NOT NULL,
	`remote_key` text NOT NULL,
	`content_sha256` text NOT NULL,
	`size_bytes` integer NOT NULL,
	`encrypted` integer DEFAULT 1 NOT NULL,
	`last_synced_at` integer NOT NULL,
	`remote_updated_at` integer NOT NULL,
	FOREIGN KEY (`profile_id`) REFERENCES `profiles`(`id`) ON UPDATE no action ON DELETE cascade
);
"#;

/// Applies Drizzle-compatible migrations (`0000`..`0011`) and returns the number of
/// broken foreign key references reported by `PRAGMA foreign_key_check` (expected `0`).
pub fn apply_migrations(conn: &Connection) -> AppResult<usize> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS "__drizzle_migrations" (
            id SERIAL PRIMARY KEY,
            hash text NOT NULL,
            created_at numeric
        );
        "#,
    )?;

    let mut applied_hashes: HashSet<String> = HashSet::new();
    let mut last_created_at: Option<i64> = None;
    {
        let mut stmt = conn.prepare(
            "SELECT hash, CAST(created_at AS INTEGER) FROM \"__drizzle_migrations\" ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let hash: String = row.get(0)?;
            let created_at: Option<i64> = row.get(1)?;
            Ok((hash, created_at))
        })?;
        for row in rows {
            let (hash, created_at) = row?;
            applied_hashes.insert(hash);
            if let Some(ts) = created_at {
                last_created_at = Some(last_created_at.map_or(ts, |prev| prev.max(ts)));
            }
        }
    }

    let existing_profiles_sql: Option<String> = if applied_hashes.is_empty() {
        let mut stmt = conn.prepare(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'profiles'",
        )?;
        let mut rows = stmt.query([])?;
        match rows.next()? {
            Some(row) => row.get::<_, Option<String>>(0)?,
            None => None,
        }
    } else {
        None
    };

    let skip_0011_profile_rebuild = existing_profiles_sql
        .as_deref()
        .is_some_and(profiles_has_ungoogled_only_check);

    // Foreign keys must be disabled outside the transaction so table-recreation
    // migrations (0009, 0010, 0011) do not cascade-delete child rows on DROP TABLE.
    conn.execute_batch("PRAGMA foreign_keys = OFF;")?;

    let apply_res: AppResult<()> = (|| {
        conn.execute_batch("BEGIN IMMEDIATE;")?;

        // Upgrade legacy database created before __drizzle_migrations tracking existed
        // (e.g., Facet 0.3.3 on Linux where tables 0000..0010 already exist).
        if existing_profiles_sql.is_some() {
            for migration in MIGRATIONS
                .iter()
                .filter(|m| m.tag != "0011_ungoogled_only_and_cloud")
            {
                let hash = sha256_hex(migration.sql);
                conn.execute(
                    "INSERT INTO \"__drizzle_migrations\" (\"hash\", \"created_at\") VALUES (?1, ?2)",
                    rusqlite::params![&hash, migration.when],
                )?;
                applied_hashes.insert(hash);
                last_created_at =
                    Some(last_created_at.map_or(migration.when, |prev| prev.max(migration.when)));
            }
        }

        for migration in MIGRATIONS {
            let hash = sha256_hex(migration.sql);
            let already_applied_by_hash = applied_hashes.contains(&hash);
            let already_applied_by_ts = last_created_at.is_some_and(|ts| ts >= migration.when);
            if already_applied_by_hash || already_applied_by_ts {
                continue;
            }

            if migration.tag == "0011_ungoogled_only_and_cloud" && skip_0011_profile_rebuild {
                conn.execute_batch(POST_0011_TABLES_SQL).map_err(|err| {
                    crate::error::AppError::internal(format!(
                        "Erro na migration {}: {err}",
                        migration.tag
                    ))
                })?;
            } else {
                for chunk in migration.sql.split("--> statement-breakpoint") {
                    let trimmed = chunk.trim();
                    if trimmed.is_empty() || is_fk_pragma(trimmed) {
                        continue;
                    }
                    conn.execute_batch(trimmed).map_err(|err| {
                        crate::error::AppError::internal(format!(
                            "Erro na migration {}: {err}",
                            migration.tag
                        ))
                    })?;
                }
            }

            conn.execute(
                "INSERT INTO \"__drizzle_migrations\" (\"hash\", \"created_at\") VALUES (?1, ?2)",
                rusqlite::params![hash, migration.when],
            )?;
        }
        conn.execute_batch("COMMIT;")?;
        Ok(())
    })();

    if let Err(err) = apply_res {
        let _ = conn.execute_batch("ROLLBACK;");
        let _ = conn.execute_batch("PRAGMA foreign_keys = ON;");
        return Err(err);
    }

    conn.execute_batch("PRAGMA foreign_keys = ON;")?;

    let mut fk_stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let broken = fk_stmt.query_map([], |_| Ok(()))?.count();
    Ok(broken)
}

pub fn migration_count() -> usize {
    MIGRATIONS.len()
}
