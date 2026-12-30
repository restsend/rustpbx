//! Cluster-wide advisory locks for scheduled report jobs.
//!
//! MySQL `GET_LOCK` and PostgreSQL `pg_try_advisory_lock` are session-scoped.
//! A scheduled job acquires the lock on its transaction's connection and
//! releases it before returning. Cancellation while a job is in flight drops
//! the transaction before the explicit release runs, so production tasks use
//! [`lock_connection`]: a dedicated single-connection pool whose
//! `after_release` hook releases every session lock as soon as the connection
//! returns to the pool. SQLite has no cluster peers and no server-side named
//! locks, so locking is a no-op there.

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement, TransactionTrait};

/// The scheduler owns only the dedicated server pool. SQLite shares the
/// application's connection, including the lifetime of an in-memory DB.
#[derive(Clone)]
pub(crate) struct ReportConnection {
    db: DatabaseConnection,
    owned: bool,
}

impl ReportConnection {
    pub fn new(db: &DatabaseConnection) -> Self {
        match dedicated_pool(db) {
            Some(pool) => Self {
                db: pool,
                owned: true,
            },
            None => Self {
                db: db.clone(),
                owned: false,
            },
        }
    }

    pub async fn close(self) {
        if self.owned {
            let _ = self.db.close().await;
        }
    }

    /// Keep the lock until COMMIT/ROLLBACK. The dedicated pool's after_release
    /// hook also handles a dropped future and never runs on the application pool.
    pub async fn run(
        &self,
        name: &str,
        job: impl AsyncFnOnce(&sea_orm::DatabaseTransaction) -> anyhow::Result<usize>,
    ) -> anyhow::Result<usize> {
        let txn = self.db.begin().await?;
        if !try_lock(&txn, name).await? {
            txn.rollback().await?;
            tracing::info!(
                lock = name,
                "report refresh skipped: another node holds the lock"
            );
            return Ok(0);
        }
        match job(&txn).await {
            Ok(rows) => {
                txn.commit().await?;
                Ok(rows)
            }
            Err(err) => {
                txn.rollback().await?;
                Err(err)
            }
        }
    }
}

/// Try to acquire a cross-node advisory lock on `conn` without waiting.
///
/// SQLite returns `true` (single-process database).
pub async fn try_lock<C: ConnectionTrait>(conn: &C, name: &str) -> anyhow::Result<bool> {
    let backend = conn.get_database_backend();
    let stmt = match backend {
        DatabaseBackend::MySql => Statement::from_sql_and_values(
            backend,
            "SELECT GET_LOCK(SHA2(CONCAT(?, ':', DATABASE()), 256), 0) AS lock_ok",
            [name.to_string().into()],
        ),
        DatabaseBackend::Postgres => Statement::from_sql_and_values(
            backend,
            "SELECT pg_try_advisory_lock(hashtext(current_database() || ':' || $1)) AS lock_ok",
            [name.to_string().into()],
        ),
        _ => return Ok(true),
    };
    let Some(row) = conn
        .query_one_raw(stmt)
        .await
        .map_err(|e| anyhow::anyhow!("advisory lock query failed: {e}"))?
    else {
        return Ok(false);
    };
    // MySQL GET_LOCK yields 1/0/NULL (integer); Postgres yields bool.
    let acquired = row
        .try_get::<Option<bool>>("", "lock_ok")
        .ok()
        .flatten()
        .or_else(|| {
            row.try_get::<Option<i64>>("", "lock_ok")
                .ok()
                .flatten()
                .map(|v| v == 1)
        })
        .unwrap_or(false);
    Ok(acquired)
}

/// Release the advisory lock on the connection that acquired it.
pub async fn unlock<C: ConnectionTrait>(conn: &C, name: &str) {
    let backend = conn.get_database_backend();
    let stmt = match backend {
        DatabaseBackend::MySql => Statement::from_sql_and_values(
            backend,
            "SELECT RELEASE_LOCK(SHA2(CONCAT(?, ':', DATABASE()), 256)) AS released",
            [name.to_string().into()],
        ),
        DatabaseBackend::Postgres => Statement::from_sql_and_values(
            backend,
            "SELECT pg_advisory_unlock(hashtext(current_database() || ':' || $1)) AS released",
            [name.to_string().into()],
        ),
        _ => return,
    };
    if let Err(error) = conn.query_one_raw(stmt).await {
        tracing::warn!(lock = name, error = %error, "failed to release advisory lock");
    }
}

/// Build a dedicated connection whose pooled sessions release all advisory
/// locks on return. Used by scheduled jobs that may be cancelled mid-flight.
pub fn lock_connection(db: &DatabaseConnection) -> DatabaseConnection {
    ReportConnection::new(db).db
}

fn dedicated_pool(db: &DatabaseConnection) -> Option<DatabaseConnection> {
    match db.get_database_backend() {
        DatabaseBackend::MySql if !db.is_mock_connection() => {
            let source = db.get_mysql_connection_pool();
            let pool = sqlx::mysql::MySqlPoolOptions::new()
                .max_connections(1)
                .after_release(|connection, _| {
                    Box::pin(async move {
                        sqlx::query("DO RELEASE_ALL_LOCKS()")
                            .execute(connection)
                            .await?;
                        Ok(true)
                    })
                })
                .connect_lazy_with((*source.connect_options()).clone());
            Some(sea_orm::SqlxMySqlConnector::from_sqlx_mysql_pool(pool))
        }
        DatabaseBackend::Postgres if !db.is_mock_connection() => {
            let source = db.get_postgres_connection_pool();
            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .after_release(|connection, _| {
                    Box::pin(async move {
                        sqlx::query("SELECT pg_advisory_unlock_all()")
                            .execute(connection)
                            .await?;
                        Ok(true)
                    })
                })
                .connect_lazy_with((*source.connect_options()).clone());
            Some(sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(pool))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::Database;

    #[tokio::test]
    async fn stopping_report_jobs_keeps_sqlite_available() {
        let app = crate::app::AppStateBuilder::new()
            .with_config(crate::config::Config {
                database_url: "sqlite::memory:".into(),
                ..Default::default()
            })
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap();
        let job = app.reporting_rollup_task.lock().unwrap().take().unwrap();
        app.token().cancel();
        job.await.unwrap();
        let txn = app.db().begin().await.unwrap();
        txn.execute_unprepared("SELECT 1").await.unwrap();
        txn.rollback().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RUSTPBX_ROLLUP_TEST_URL pointing at an isolated MySQL database"]
    async fn mysql_report_pool_releases_on_commit_failure_and_cancellation() {
        let url = std::env::var("RUSTPBX_ROLLUP_TEST_URL").unwrap();
        let app = Database::connect(&url).await.unwrap();
        assert_eq!(app.get_database_backend(), DatabaseBackend::MySql);
        let worker = ReportConnection::new(&app);
        let peer = ReportConnection::new(&app);
        let name = "report_pool_lifecycle";
        // Each path must leave the same worker usable for the next transaction.
        for outcome in ["commit", "rollback", "cancel"] {
            let (ready, entered) = tokio::sync::oneshot::channel();
            let (finish, wait) = tokio::sync::oneshot::channel();
            let task_db = worker.clone();
            let task = tokio::spawn(async move {
                task_db
                    .run(name, async move |_| {
                        ready.send(()).unwrap();
                        wait.await.unwrap();
                        anyhow::ensure!(outcome != "rollback", "job failed");
                        Ok(1)
                    })
                    .await
            });
            entered.await.unwrap();
            assert_eq!(peer.run(name, async |_| Ok(1)).await.unwrap(), 0);
            if outcome == "cancel" {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            } else {
                finish.send(()).unwrap();
                assert_eq!(task.await.unwrap().is_ok(), outcome == "commit");
            }
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while peer.run(name, async |_| Ok(1)).await.unwrap() == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            // Wait for the probe's after_release before beginning the next case.
            let returned = peer.db.begin().await.unwrap();
            returned.rollback().await.unwrap();
        }
        worker.close().await;
        peer.close().await;
        app.execute_unprepared("SELECT 1").await.unwrap();
    }

    #[tokio::test]
    async fn sqlite_lock_is_a_noop_and_lock_connection_works() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        assert!(try_lock(&db, "test_lock").await.unwrap());
        unlock(&db, "test_lock").await;
        let locked = lock_connection(&db);
        assert_eq!(locked.get_database_backend(), DatabaseBackend::Sqlite);
        let txn = sea_orm::TransactionTrait::begin(&locked).await.unwrap();
        assert!(try_lock(&txn, "test_lock").await.unwrap());
        unlock(&txn, "test_lock").await;
        txn.rollback().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RUSTPBX_TEST_POSTGRES_URL pointing at an isolated PostgreSQL database"]
    async fn postgres_lock_is_mutually_exclusive_and_releases_on_connection_return() {
        use sea_orm::TransactionTrait;

        let url = std::env::var("RUSTPBX_TEST_POSTGRES_URL")
            .expect("RUSTPBX_TEST_POSTGRES_URL must point at an isolated PostgreSQL database");
        let db = Database::connect(&url).await.unwrap();
        assert_eq!(db.get_database_backend(), DatabaseBackend::Postgres);
        let other = Database::connect(&url).await.unwrap();

        let locked = lock_connection(&db);
        let holder = locked.begin().await.unwrap();
        assert!(try_lock(&holder, "pg_report_lock_test").await.unwrap());

        let probe = other.begin().await.unwrap();
        assert!(
            !try_lock(&probe, "pg_report_lock_test").await.unwrap(),
            "second connection must not acquire the held lock"
        );
        probe.rollback().await.unwrap();

        // Drop without explicit unlock: after_release must clear the lock.
        drop(holder);
        let mut acquired = false;
        for _ in 0..50 {
            let txn = other.begin().await.unwrap();
            acquired = try_lock(&txn, "pg_report_lock_test").await.unwrap();
            if acquired {
                unlock(&txn, "pg_report_lock_test").await;
            }
            txn.rollback().await.unwrap();
            if acquired {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(acquired, "cancelled holder must release its PostgreSQL lock");
    }

    #[tokio::test]
    #[ignore = "requires RUSTPBX_TEST_MYSQL_URL pointing at an isolated MySQL server"]
    async fn mysql_lock_name_is_scoped_to_current_database() {
        use sea_orm::TransactionTrait;

        let base = std::env::var("RUSTPBX_TEST_MYSQL_URL")
            .expect("RUSTPBX_TEST_MYSQL_URL must point at an isolated MySQL server")
            .trim()
            .trim_end_matches('/')
            .to_string();
        let admin = Database::connect(&base).await.unwrap();
        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..10];
        let db_a_name = format!("rustpbx_lock_scope_a_{suffix}");
        let db_b_name = format!("rustpbx_lock_scope_b_{suffix}");
        for name in [&db_a_name, &db_b_name] {
            admin
                .execute_unprepared(&format!("CREATE DATABASE `{name}`"))
                .await
                .unwrap();
        }
        let db_a = Database::connect(&format!("{base}/{db_a_name}")).await.unwrap();
        let db_b = Database::connect(&format!("{base}/{db_b_name}")).await.unwrap();

        let txn_a = db_a.begin().await.unwrap();
        assert!(try_lock(&txn_a, "same_base_name").await.unwrap());
        let txn_b = db_b.begin().await.unwrap();
        assert!(
            try_lock(&txn_b, "same_base_name").await.unwrap(),
            "same base lock name in another database must not conflict"
        );
        unlock(&txn_b, "same_base_name").await;
        txn_b.rollback().await.unwrap();
        unlock(&txn_a, "same_base_name").await;
        txn_a.rollback().await.unwrap();

        let _ = db_a.close().await;
        let _ = db_b.close().await;
        for name in [&db_a_name, &db_b_name] {
            let _ = admin
                .execute_unprepared(&format!("DROP DATABASE IF EXISTS `{name}`"))
                .await;
        }
    }
}
