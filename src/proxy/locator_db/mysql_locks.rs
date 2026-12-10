use anyhow::Result;
use sea_orm::{
    AccessMode, ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend,
    IsolationLevel, SqlxMySqlConnector, Statement, TransactionTrait,
};
use sqlx::mysql::MySqlPoolOptions;

pub(super) fn registration_pool(db: &DatabaseConnection) -> Option<DatabaseConnection> {
    if db.get_database_backend() != DbBackend::MySql || db.is_mock_connection() {
        return None;
    }
    let source = db.get_mysql_connection_pool();
    let pool = MySqlPoolOptions::new()
        .max_connections(source.options().get_max_connections())
        .after_release(|connection, _| {
            Box::pin(async move {
                // A MySQL named lock survives COMMIT and ROLLBACK. SQLx runs this
                // on the same session, after any rollback queued by transaction drop.
                sqlx::query("DO RELEASE_ALL_LOCKS()")
                    .execute(connection)
                    .await?;
                Ok(true)
            })
        })
        .connect_lazy_with((*source.connect_options()).clone());
    Some(SqlxMySqlConnector::from_sqlx_mysql_pool(pool))
}

pub(super) async fn try_lock_identities(
    db: &DatabaseConnection,
    users: &[String],
) -> Result<Option<DatabaseTransaction>> {
    let options = db.get_mysql_connection_pool().connect_options();
    let database = options.get_database().unwrap_or_default();
    let transaction = db
        .begin_with_config(
            Some(IsolationLevel::ReadCommitted),
            Some(AccessMode::ReadWrite),
        )
        .await?;
    for user in users {
        let key = format!("rustpbx_locations\0{database}\0{user}");
        let row = transaction
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::MySql,
                "SELECT GET_LOCK(SHA2(?, 256), 0) AS acquired",
                [key.into()],
            ))
            .await?;
        let acquired = row
            .as_ref()
            .map(|row| row.try_get::<Option<i64>>("", "acquired"))
            .transpose()?
            .flatten();
        match acquired {
            Some(1) => {}
            Some(0) => {
                transaction.rollback().await?;
                return Ok(None);
            }
            _ => anyhow::bail!("registration identity lock unavailable"),
        }
    }
    Ok(Some(transaction))
}

pub(super) async fn lock_registration_write(
    db: &DatabaseConnection,
    users: &[String],
) -> Result<DatabaseTransaction> {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if let Some(transaction) = try_lock_identities(db, users).await? {
                return Ok(transaction);
            }
            // Retry without occupying a pool session or the registrar event mutex.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await?
}
