use anyhow::{Context, Result};
use sea_orm::{ConnectOptions, Database, DatabaseConnection};
use sea_orm_migration::{MigratorTrait, seaql_migrations};
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub mod add_leg_timeline_column;
pub mod add_metadata_column;
pub mod add_outbound_sip_trunk_id;
pub mod add_call_record_report_columns;
pub mod add_call_record_quality_columns;
pub mod add_long_text_columns;
pub mod cdr_daily;
pub mod runtime_snapshot;
pub mod audit_log;
pub mod route_direction_any;
pub mod security_ban;
pub mod add_rewrite_columns;
pub mod add_sip_trunk_register_columns;
pub mod add_sip_trunk_register_username;
pub mod add_sip_trunk_rewrite_hostport;
pub mod add_user_mfa_columns;
pub mod add_user_session_epoch;
pub mod alter_rewrite_columns_length;
pub mod call_record;
pub mod call_record_created_at_index;
pub mod call_record_dashboard_index;
pub mod call_record_from_number_index;
pub mod call_record_indices;
pub mod call_record_optimization_indices;
pub mod call_record_session_id_column;
pub mod cluster_session;
pub mod m20260917_000001_cluster_session_target_session_id;
pub mod m20261012_000001_config_entries_mediumtext;
pub mod m20261026_000001_extension_voicemail_default_off;
pub mod m20261211_000001_extension_do_not_disturb;
pub mod config_entry;
pub mod department;
pub mod extension;
pub mod extension_department;
pub mod fix_timestamptz_columns;
pub mod frequency_limit;
pub mod migration;
pub mod policy;
pub mod presence;
pub mod rbac;
pub mod routing;
pub mod sip_trunk;
pub mod system_notification;
pub mod user;

fn default_max_connections() -> u32 {
    16
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabasePoolConfig {
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
    #[serde(default)]
    pub min_connections: Option<u32>,
    #[serde(default)]
    pub acquire_timeout_secs: Option<u64>,
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
    #[serde(default)]
    pub max_lifetime_secs: Option<u64>,
}

impl Default for DatabasePoolConfig {
    fn default() -> Self {
        Self {
            max_connections: default_max_connections(),
            min_connections: None,
            acquire_timeout_secs: None,
            idle_timeout_secs: None,
            max_lifetime_secs: None,
        }
    }
}

/// Bring a Windows file path inside a `sqlite:` URL into URL form.
///
/// `database_url` comes from the configuration, where a Windows user writes
/// `sqlite://C:\data\rustpbx.db`. `sea_orm::Database::connect` validates the
/// string as a URL first and rejects that (it reads `C` as the host and
/// `\data\…` as the port). Windows accepts `/` as a path separator, so the
/// path part is rewritten to `C:/data/rustpbx.db`; the query string is kept.
///
/// On other platforms a backslash is an ordinary file-name character, so the
/// URL is returned unchanged.
pub fn normalize_sqlite_url(database_url: &str) -> std::borrow::Cow<'_, str> {
    #[cfg(windows)]
    if database_url.starts_with("sqlite:") {
        let (path, query) = match database_url.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (database_url, None),
        };
        if path.contains('\\') {
            let mut url = path.replace('\\', "/");
            if let Some(query) = query {
                url.push('?');
                url.push_str(query);
            }
            return std::borrow::Cow::Owned(url);
        }
    }
    std::borrow::Cow::Borrowed(database_url)
}

/// `sqlite://` URL for a database file, valid on every platform.
/// Append a query such as `?mode=rwc` as needed.
pub fn sqlite_url(path: &std::path::Path) -> String {
    normalize_sqlite_url(&format!("sqlite://{}", path.display())).into_owned()
}

pub async fn prepare_sqlite_database(database_url: &str) -> Result<()> {
    let Some(path_part) = database_url.strip_prefix("sqlite://") else {
        return Ok(());
    };

    let (path_str, _) = path_part.split_once('?').unwrap_or((path_part, ""));
    if path_str.is_empty() || path_str.starts_with(':') {
        return Ok(());
    }

    let path = std::path::Path::new(path_str);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await.with_context(|| {
            format!(
                "failed to create directory for console database at {}",
                parent.display()
            )
        })?;
    }

    if !tokio::fs::try_exists(path).await? {
        tokio::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)
            .await
            .with_context(|| {
                format!(
                    "failed to create console database file at {}",
                    path.display()
                )
            })?;
    }

    Ok(())
}

fn apply_pool_config(pool_config: Option<&DatabasePoolConfig>, opt: &mut ConnectOptions) {
    let cfg = match pool_config {
        Some(c) => c,
        None => return,
    };
    opt.max_connections(cfg.max_connections);
    if let Some(v) = cfg.min_connections {
        opt.min_connections(v);
    }
    if let Some(v) = cfg.acquire_timeout_secs {
        opt.acquire_timeout(Duration::from_secs(v));
    }
    if let Some(v) = cfg.idle_timeout_secs {
        opt.idle_timeout(Duration::from_secs(v));
    }
    if let Some(v) = cfg.max_lifetime_secs {
        opt.max_lifetime(Duration::from_secs(v));
    }
}

/// SQLite tuning applied to every connection built here.
///
/// The sqlx defaults are a 5s busy timeout and a rollback journal (sqlx
/// deliberately leaves `journal_mode` unset). With a rollback journal,
/// readers block writers, so a slow console query can make unrelated writes
/// fail with `SQLITE_BUSY` ("database is locked") once the 5s wait expires.
/// WAL lets readers and the single writer proceed concurrently,
/// `synchronous=NORMAL` is the recommended WAL pairing (FULL adds an fsync
/// to every commit, lengthening the write-lock window), and a 30s busy
/// timeout makes writers queue instead of erroring.
fn apply_sqlite_tuning(opt: &mut ConnectOptions) {
    use sea_orm::sqlx::sqlite::{SqliteJournalMode, SqliteSynchronous};
    opt.map_sqlx_sqlite_opts(|o| {
        o.journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(30))
    });
}

/// Mask the password segment of a database URL for safe logging and error
/// reporting: `mysql://user:secret@host/db` becomes
/// `mysql://user:***@host/db`. URLs without an `user:password@` authority
/// (sqlite file paths, unix sockets) pass through unchanged. The first `:`
/// after the user name starts the masked segment, so passwords containing
/// `:` are fully covered.
pub fn sanitize_database_url(database_url: &str) -> String {
    let Some(scheme_end) = database_url.find("://") else {
        return database_url.to_string();
    };
    // The authority segment ends at the first `/` (path start) — passwords
    // may contain both `:` and `@`, so both delimiters are resolved inside
    // the authority only.
    let rest = &database_url[scheme_end + 3..];
    let authority_len = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_len];
    if !authority.contains('@') {
        // No credentials (host:port, sqlite file path): nothing to mask.
        return database_url.to_string();
    }
    let Some(user_end) = authority.find(':') else {
        // `user@host` without a password: nothing to mask.
        return database_url.to_string();
    };
    let tail = &authority[authority.rfind('@').expect("checked above")..];
    format!(
        "{}://{}:***{}{}",
        &database_url[..scheme_end],
        &authority[..user_end],
        tail,
        &rest[authority_len..]
    )
}

pub async fn connect_db(
    database_url: &str,
    pool_config: Option<&DatabasePoolConfig>,
) -> Result<DatabaseConnection> {
    let database_url = &*normalize_sqlite_url(database_url);
    if database_url.starts_with("sqlite://") {
        let sanitized = sanitize_database_url(database_url);
        prepare_sqlite_database(database_url).await.map_err(|e| {
            tracing::error!("failed to prepare SQLite database {sanitized} {:?}", e);
            let msg = format!("failed to prepare SQLite database {sanitized}: {e}");
            anyhow::anyhow!(msg)
        })?;
    }

    let mut opt = ConnectOptions::new(database_url.to_owned());
    apply_pool_config(pool_config, &mut opt);
    if database_url.starts_with("sqlite:") {
        apply_sqlite_tuning(&mut opt);
    }
    Database::connect(opt).await.map_err(|e: sea_orm::DbErr| {
        tracing::error!("failed to connect to database {:?}", e);
        let sanitized = sanitize_database_url(database_url);
        let msg = format!("failed to connect to database {sanitized}: {e}");
        anyhow::anyhow!(msg)
    })
}

/// Remove applied-migration records whose migration file is no longer
/// registered in the given migrator (renamed, removed, or moved to an addon).
///
/// Each migrator owns its own tracking table (core: `seaql_migrations`,
/// addons: their own), so a record that the migrator does not register is
/// orphaned and safe to drop.  Without this, `Migrator::up` aborts on the
/// first missing file and refuses to apply any pending migration — e.g. the
/// `cluster_sessions` table would never be created.
///
/// This is deliberately conservative: it is only invoked when a migration run
/// is blocked by the missing-file error, never proactively.
pub async fn prune_stale_migrations<M: MigratorTrait>(
    db: &DatabaseConnection,
) -> Result<usize, sea_orm::DbErr> {
    use sea_orm::ConnectionTrait;
    use sea_orm::sea_query::{Expr, ExprTrait, Query};

    let table_name = M::migration_table_name();
    let registered: std::collections::HashSet<String> = M::migrations()
        .iter()
        .map(|m| m.name().to_string())
        .collect();

    let applied = M::get_migration_models(db).await?;
    let mut removed = 0usize;
    for row in applied {
        if registered.contains(&row.version) {
            continue;
        }
        let stmt = Query::delete()
            .from_table(table_name.clone())
            .and_where(Expr::col(seaql_migrations::Column::Version).eq(row.version))
            .to_owned();
        db.execute(&stmt).await?;
        removed += 1;
    }
    Ok(removed)
}

/// Run `M::up`, recovering once if sea-orm refuses to apply pending
/// migrations because the tracking table holds records whose migration files
/// are no longer registered (moved/renamed).
///
/// Recovery is lazy and targeted: nothing is touched on a healthy run, and on
/// a blocked run only the orphaned records that caused the blockage are
/// dropped before retrying.  Returns the number of orphaned records pruned.
pub async fn migrate_with_stale_recovery<M: MigratorTrait>(
    db: &DatabaseConnection,
) -> Result<usize, anyhow::Error> {
    match M::up(db, None).await {
        Ok(()) => Ok(0),
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("is missing, this migration has been applied but its file is missing") {
                let removed = prune_stale_migrations::<M>(db).await.map_err(|pe| {
                    anyhow::anyhow!("failed to prune stale migration records: {pe}")
                })?;
                tracing::warn!(
                    removed,
                    "pruned stale migration records that blocked startup migrations; retrying"
                );
                M::up(db, None).await.map_err(|e| {
                    anyhow::anyhow!("database migration failed after pruning stale records: {e}")
                })?;
                Ok(removed)
            } else {
                Err(anyhow::anyhow!("failed to run database migrations: {e}"))
            }
        }
    }
}

pub async fn create_db(
    database_url: &str,
    pool_config: Option<&DatabasePoolConfig>,
) -> Result<DatabaseConnection> {
    let database_url = &*normalize_sqlite_url(database_url);
    if database_url.starts_with("sqlite://") {
        prepare_sqlite_database(database_url).await.map_err(|e| {
            tracing::error!("failed to prepare SQLite database {database_url} {:?}", e);
            let msg = format!("failed to prepare SQLite database {database_url}: {e}");
            anyhow::anyhow!(msg)
        })?;
    }

    let mut opt = ConnectOptions::new(database_url.to_owned());
    apply_pool_config(pool_config, &mut opt);
    if database_url.starts_with("sqlite:") {
        apply_sqlite_tuning(&mut opt);
    }
    let db = Database::connect(opt).await.map_err(|e: sea_orm::DbErr| {
        tracing::error!("failed to connect to database {:?}", e);
        let msg = format!("failed to connect to database {database_url}: {e}");
        anyhow::anyhow!(msg)
    })?;

    migrate_with_stale_recovery::<migration::Migrator>(&db)
        .await
        .map_err(|e| {
            tracing::error!("failed to run database migrations on {:?}", e);
            anyhow::anyhow!("failed to run database migrations on {database_url}: {e}")
        })?;
    Ok(db)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ActiveValue, EntityTrait};
    use sea_orm_migration::seaql_migrations;

    #[test]
    fn normalize_sqlite_url_leaves_portable_urls_alone() {
        for url in [
            "sqlite::memory:",
            "sqlite://rustpbx.sqlite3",
            "sqlite:///var/lib/rustpbx/db.sqlite3?mode=rwc",
            "mysql://user:pass@host/db",
        ] {
            assert_eq!(normalize_sqlite_url(url), url);
        }
    }

    #[cfg(windows)]
    #[test]
    fn normalize_sqlite_url_converts_windows_paths() {
        assert_eq!(
            normalize_sqlite_url(r"sqlite://C:\data\rustpbx.db?mode=rwc"),
            "sqlite://C:/data/rustpbx.db?mode=rwc"
        );
        assert_eq!(
            normalize_sqlite_url(r"sqlite:C:\data\x.db"),
            "sqlite:C:/data/x.db"
        );
    }

    // On Windows `temp_db_url` yields `sqlite://C:\…`, so the tests below that
    // call `connect_db` also cover the normalization end to end.
    fn temp_db_url() -> String {
        // pid + nanos + a process-wide sequence: tests run in parallel and
        // two calls in the same nanosecond must not share one SQLite file
        // (concurrent migrations trip seaql_migrations' UNIQUE(version)).
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rustpbx-models-migrate-{}-{nanos}-{seq}.sqlite3",
            std::process::id()
        ));
        format!("sqlite://{}", path.display())
    }

    #[tokio::test]
    async fn connect_db_tunes_sqlite_for_concurrent_writers() {
        use sea_orm::ConnectionTrait;

        let url = temp_db_url();
        let db = connect_db(&url, None).await.expect("connect");
        let row = db
            .query_one_raw(sea_orm::Statement::from_string(
                sea_orm::DbBackend::Sqlite,
                "PRAGMA journal_mode".to_owned(),
            ))
            .await
            .expect("journal_mode query")
            .expect("journal_mode row");
        let journal: String = row.try_get("", "journal_mode").expect("journal_mode value");
        assert_eq!(journal.to_ascii_lowercase(), "wal");

        let row = db
            .query_one_raw(sea_orm::Statement::from_string(
                sea_orm::DbBackend::Sqlite,
                "PRAGMA busy_timeout".to_owned(),
            ))
            .await
            .expect("busy_timeout query")
            .expect("busy_timeout row");
        let busy: i64 = row.try_get("", "timeout").expect("busy_timeout value");
        assert_eq!(busy, 30_000);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_db_prunes_stale_records_and_still_applies_pending() {
        let url = temp_db_url();

        // First boot: full migration, including `cluster_sessions`.
        let db = create_db(&url, None).await.expect("first migrate");

        // Simulate a migration that was applied by an older core version and
        // has since moved to an addon: its record lingers in seaql_migrations.
        seaql_migrations::Entity::insert(seaql_migrations::ActiveModel {
            version: ActiveValue::Set("queue".to_owned()),
            applied_at: ActiveValue::Set(0),
        })
        .exec(&db)
        .await
        .expect("insert stale record");

        // Second boot: without pruning, `Migrator::up` aborts on the missing
        // `queue` file and refuses to apply pending migrations; with pruning
        // the stale record is dropped and the pending migrations still run.
        let db2 = create_db(&url, None).await.expect("second migrate");

        let applied = migration::Migrator::get_migration_models(&db2)
            .await
            .expect("read applied migrations");
        assert!(
            !applied.iter().any(|m| m.version == "queue"),
            "stale record should be pruned"
        );

        // The pending cluster_session migration still got applied.
        cluster_session::Entity::find()
            .all(&db2)
            .await
            .expect("cluster_sessions table exists");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prune_stale_migrations_keeps_registered_records() {
        let db = create_db(&temp_db_url(), None).await.expect("migrate");
        let removed = prune_stale_migrations::<migration::Migrator>(&db)
            .await
            .expect("prune");
        assert_eq!(removed, 0, "fresh db has no stale records");

        let registered: Vec<String> = migration::Migrator::migrations()
            .iter()
            .map(|m| m.name().to_string())
            .collect();
        let applied = migration::Migrator::get_migration_models(&db)
            .await
            .expect("read applied");
        assert_eq!(registered.len(), applied.len());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn migrate_with_stale_recovery_is_lazy_on_healthy_db() {
        let db = create_db(&temp_db_url(), None).await.expect("migrate");
        let applied_before = migration::Migrator::get_migration_models(&db)
            .await
            .expect("read applied");

        // Healthy run: no recovery, no pruning, tracking table untouched.
        let pruned = migrate_with_stale_recovery::<migration::Migrator>(&db)
            .await
            .expect("migrate");
        assert_eq!(pruned, 0, "no stale records to prune on a healthy db");

        let applied_after = migration::Migrator::get_migration_models(&db)
            .await
            .expect("read applied");
        assert_eq!(applied_before.len(), applied_after.len());
    }
}

#[cfg(test)]
mod sanitize_tests {
    use super::sanitize_database_url;

    #[test]
    fn masks_password_segment_and_keeps_the_rest() {
        assert_eq!(
            sanitize_database_url("mysql://user:secret@host:3306/rustpbx"),
            "mysql://user:***@host:3306/rustpbx"
        );
    }

    #[test]
    fn masks_entire_password_including_colons_and_at_signs() {
        // A raw `@` inside the password is invalid URL form but must not
        // leak: everything between the user name and the LAST authority `@`
        // is masked.
        assert_eq!(
            sanitize_database_url("postgres://u:p@ss@db.host/db"),
            "postgres://u:***@db.host/db"
        );
    }

    #[test]
    fn passes_through_urls_without_password_or_authority() {
        assert_eq!(
            sanitize_database_url("sqlite:///data/rustpbx.db?mode=rwc"),
            "sqlite:///data/rustpbx.db?mode=rwc"
        );
        assert_eq!(
            sanitize_database_url("mysql://host:3306/db"),
            "mysql://host:3306/db"
        );
        assert_eq!(sanitize_database_url("not-a-url"), "not-a-url");
    }
}
