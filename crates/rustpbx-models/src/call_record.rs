use sea_orm::{
    ActiveModelTrait, ColumnTrait, DbBackend, DbErr, QueryFilter, QuerySelect, Set,
    TransactionTrait,
};
use sea_orm::entity::prelude::*;
use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{
    boolean, integer, integer_null, json_null, string_len, string_len_null, text_null,
    timestamp_with_time_zone as timestamp, timestamp_with_time_zone_null as timestamp_null,
};
use sea_orm_migration::sea_query::{ColumnDef, ForeignKeyAction as MigrationForeignKeyAction};
use sea_query::Expr;
use serde::{Deserialize, Serialize};

/// Update the recording URL and duration for a call record after it has been
/// inserted. This is used by the async upload hook which runs in the background
/// so it does not block the call flow.
pub async fn update_recording_url(
    db: &DatabaseConnection,
    call_id: &str,
    recording_url: &str,
    duration_secs: i32,
) -> anyhow::Result<()> {
    use sea_orm::EntityTrait;
    let record = Entity::find()
        .filter(Column::CallId.eq(call_id))
        .one(db)
        .await?;
    if let Some(record) = record {
        let mut active: ActiveModel = record.into();
        active.recording_url = Set(Some(recording_url.to_string()));
        active.recording_duration_secs = Set(Some(duration_secs));
        active.updated_at = Set(chrono::Utc::now());
        Entity::update(active).exec(db).await?;
    }
    Ok(())
}

pub async fn set_recording_url(
    db: &DatabaseConnection,
    call_id: &str,
    recording_url: &str,
) -> anyhow::Result<()> {
    use sea_orm::EntityTrait;
    let record = Entity::find()
        .filter(Column::CallId.eq(call_id))
        .one(db)
        .await?;
    if let Some(record) = record {
        let mut active: ActiveModel = record.into();
        active.recording_url = Set(Some(recording_url.to_string()));
        active.updated_at = Set(chrono::Utc::now());
        Entity::update(active).exec(db).await?;
    }
    Ok(())
}

/// Merge `sipflow_jsonl` into the stored metadata of a call record after it
/// has been inserted. Used by the async upload hook when the signaling JSONL
/// URL is only known once the upload completes (HTTP uploaders), which runs
/// after the saver has persisted the row.
pub async fn update_sipflow_jsonl(
    db: &DatabaseConnection,
    call_id: &str,
    jsonl_url: &str,
) -> anyhow::Result<()> {
    update_call_record_metadata(db, call_id, |mut metadata| {
        if let Some(map) = metadata.as_object_mut() {
            map.insert(
                "sipflow_jsonl".to_string(),
                serde_json::Value::String(jsonl_url.to_string()),
            );
        }
        metadata
    })
    .await
}

/// Publish one independently uploaded signaling fragment without replacing
/// other nodes' fragments. Keep the legacy single URL for existing consumers.
/// Like the other post-call updates, a missing CDR row is a no-op.
pub async fn update_sipflow_fragment(
    db: &DatabaseConnection,
    call_id: &str,
    fragment_id: &str,
    jsonl_url: &str,
) -> anyhow::Result<()> {
    update_call_record_metadata(db, call_id, |mut metadata| {
        let mut fragments = metadata
            .get("sipflow_fragments")
            .and_then(|value| value.as_object())
            .cloned()
            .unwrap_or_default();
        // Re-publishing the same fragment id replaces its URL (the retired
        // JSON_MERGE_PATCH had the same key-wise semantics).
        fragments.insert(
            fragment_id.to_string(),
            serde_json::Value::String(jsonl_url.to_string()),
        );
        if let Some(map) = metadata.as_object_mut() {
            map.insert(
                "sipflow_fragments".to_string(),
                serde_json::Value::Object(fragments),
            );
            map.insert(
                "sipflow_jsonl".to_string(),
                serde_json::Value::String(jsonl_url.to_string()),
            );
        }
        metadata
    })
    .await
}

/// Compose the `metadata` JSON of one call-record row inside a row-locked
/// transaction. Replaces the SQL JSON expressions on the post-call update
/// paths: deployed MySQL builds lack several of the functions those
/// expressions used (`JSON_MERGE_PATCH` / `JSON_MERGE_PRESERVE` are 8.0-only),
/// and a single locked read-compose-write gives every post-call writer the
/// same concurrent-writer composition the single UPDATE expression used to
/// provide — fragments, trace events and the JSONL URL accumulate instead of
/// overwriting each other. A missing row is a no-op (calls without a database
/// row). SQLite has no `FOR UPDATE`; its single-writer engine serializes the
/// transactions, and lock contention is retried like on the other backends.
pub async fn compose_call_record_metadata<'a, F>(
    db: &DatabaseConnection,
    call_id: &str,
    compose: F,
) -> anyhow::Result<()>
where
    F: Fn(
        serde_json::Value,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = anyhow::Result<serde_json::Value>>
                + Send
                + 'a,
        >,
    >,
{
    // The compose may await (decode/re-encode a whole-trace envelope through
    // the field cipher); the row lock is held across that await, which is
    // bounded by the cipher timeout and scoped to one post-call row.
    let backend = db.get_database_backend();
    let started = std::time::Instant::now();
    let mut backoff_ms = [5u64, 10, 20].into_iter();
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        // The body must be an async block: a plain block would let the `?`s
        // escape this function, and the lock-error match below would be dead
        // code — 2026-12-24 PRD: two fragment uploads deadlocked right after a
        // successful upload and were never retried.
        let outcome = async {
            let tx = db.begin().await?;
            let query = Entity::find().filter(Column::CallId.eq(call_id));
            let row = if backend == DbBackend::Sqlite {
                query.one(&tx).await?
            } else {
                query.lock_exclusive().one(&tx).await?
            };
            let Some(row) = row else {
                // Late upload for a call without a database row: the retired SQL
                // UPDATE matched nothing, and this path must stay a no-op.
                tx.rollback().await?;
                return Ok(());
            };
            // A stored non-object metadata (SQL NULL, scalar) starts from `{}` —
            // `metadata_object` in the retired SQL normalized the same way.
            let metadata = match row.metadata.clone() {
                Some(serde_json::Value::Object(map)) => serde_json::Value::Object(map),
                _ => serde_json::Value::Object(Default::default()),
            };
            let metadata = compose(metadata).await?;
            let expected = metadata.clone();
            let mut active: ActiveModel = row.into();
            active.metadata = Set(Some(metadata));
            active.updated_at = Set(chrono::Utc::now());
            // The row is lock-held and was just read; the update cannot miss.
            active.update_without_returning(&tx).await?;
            match tx.commit().await {
                Ok(()) => anyhow::Ok(()),
                Err(commit_error) => {
                    // A commit error can still mean the transaction landed.
                    // Read the row back without a lock and accept only our
                    // exact composed value; otherwise report the failure so
                    // the caller retries (the compose is idempotent).
                    let landed = Entity::find()
                        .filter(Column::CallId.eq(call_id))
                        .one(db)
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|row| row.metadata == Some(expected));
                    if landed {
                        anyhow::Ok(())
                    } else {
                        Err(commit_error.into())
                    }
                }
            }
        }
        .await;
        match outcome {
            Ok(()) => return Ok(()),
            Err(error) if is_metadata_lock_error(error.downcast_ref::<DbErr>()) => {
                let Some(delay) = backoff_ms.next() else {
                    tracing::warn!(
                        call_id,
                        attempt,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        error = %error,
                        "call-record metadata writeback failed after lock retries"
                    );
                    return Err(error);
                };
                // Small jitter so concurrent victims do not retry on the
                // same tick.
                let spread = std::cmp::max(delay / 2, 1);
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| u64::from(elapsed.subsec_nanos()))
                    .unwrap_or(0);
                let delay_ms = delay + nanos % spread;
                tracing::warn!(
                    call_id,
                    attempt,
                    delay_ms,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    error = %error,
                    "retrying call-record metadata writeback after lock contention"
                );
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn update_call_record_metadata<'a, F>(
    db: &DatabaseConnection,
    call_id: &str,
    compose: F,
) -> anyhow::Result<()>
where
    F: Fn(serde_json::Value) -> serde_json::Value + Send + Sync + 'a,
{
    compose_call_record_metadata(db, call_id, |metadata| {
        let compose = &compose;
        Box::pin(async move { anyhow::Ok(compose(metadata)) })
    })
    .await
}

/// Lock-contention errors worth retrying: MySQL 1213 (deadlock) / 1205 (lock
/// wait timeout), PostgreSQL serialization (40001) / deadlock (40P01),
/// SQLite busy / locked (primary codes 5 / 6). Shared by the call-record
/// writeback and the CC agent status transaction (both span several tables
/// whose secondary-index entries interleave across rows).
pub fn is_metadata_lock_error(error: Option<&DbErr>) -> bool {
    is_lock_error_with(error, |number| matches!(number, 1213 | 1205))
}

/// Deadlock only (MySQL 1213; the PostgreSQL and SQLite classes are the
/// same as [`is_metadata_lock_error`], they have no separate timeout code).
/// A deadlock rolls the whole transaction back instantly, so a fresh attempt
/// costs nothing but the backoff. A MySQL lock wait timeout (1205) is left
/// out on purpose: every attempt would wait `innodb_lock_wait_timeout` again
/// while the caller keeps its own locks.
pub fn is_deadlock_error(error: Option<&DbErr>) -> bool {
    is_lock_error_with(error, |number| number == 1213)
}

fn is_lock_error_with(error: Option<&DbErr>, mysql_retryable: impl Fn(u16) -> bool) -> bool {
    use sea_orm::RuntimeErr;
    let sqlx_error = match error {
        Some(sea_orm::DbErr::Conn(RuntimeErr::SqlxError(error)))
        | Some(sea_orm::DbErr::Exec(RuntimeErr::SqlxError(error)))
        | Some(sea_orm::DbErr::Query(RuntimeErr::SqlxError(error))) => Some(error.as_ref()),
        _ => None,
    };
    sqlx_error
        .and_then(|inner| inner.as_database_error())
        .is_some_and(|database| {
            if let Some(mysql) = database.try_downcast_ref::<sea_orm::sqlx::mysql::MySqlDatabaseError>()
            {
                return mysql_retryable(mysql.number());
            }
            database.code().is_some_and(|code| match code.as_ref() {
                "40P01" | "40001" => true,
                numeric => numeric
                    .parse::<i32>()
                    .is_ok_and(|primary| matches!(primary & 0xff, 5 | 6)),
            })
        })
}

fn metadata_object(backend: DbBackend, value: Expr) -> Expr {
    match backend {
        DbBackend::Sqlite => Expr::cust_with_exprs(
            "CASE WHEN json_type(?) = 'object' THEN ? ELSE '{}' END",
            [value.clone(), value],
        ),
        DbBackend::MySql => Expr::cust_with_exprs(
            "CASE WHEN JSON_TYPE(?) = 'OBJECT' THEN ? ELSE JSON_OBJECT() END",
            [value.clone(), value],
        ),
        DbBackend::Postgres => Expr::cust_with_expr(
            "CASE WHEN jsonb_typeof(CAST($1 AS jsonb)) = 'object' THEN CAST($1 AS jsonb) ELSE '{}'::jsonb END",
            value,
        ),
        _ => unreachable!("unsupported call-record database backend"),
    }
}

/// Merge only the signaling fragment maps from both snapshots. All other
/// metadata follows the caller's selected snapshot (the recording owner on
/// cluster CDR upserts). Both that upsert and late uploads must use this merge.
pub fn merge_sipflow_fragments(
    backend: DbBackend,
    selected: Expr,
    stored: Expr,
    incoming: Expr,
) -> Expr {
    let has_fragments = Expr::cust_with_exprs(
        match backend {
            DbBackend::Sqlite => {
                "json_type(?, '$.sipflow_fragments') IS NOT NULL OR json_type(?, '$.sipflow_fragments') IS NOT NULL"
            }
            DbBackend::MySql => {
                "JSON_CONTAINS_PATH(?, 'one', '$.sipflow_fragments') OR JSON_CONTAINS_PATH(?, 'one', '$.sipflow_fragments')"
            }
            DbBackend::Postgres => {
                "jsonb_exists(CAST($1 AS jsonb), 'sipflow_fragments') OR jsonb_exists(CAST($2 AS jsonb), 'sipflow_fragments')"
            }
            _ => unreachable!("unsupported call-record database backend"),
        },
        [stored.clone(), incoming.clone()],
    );
    let extract = |metadata| {
        let sql = match backend {
            DbBackend::Sqlite | DbBackend::MySql => "JSON_EXTRACT(?, '$.sipflow_fragments')",
            DbBackend::Postgres => "CAST($1 AS jsonb)->'sipflow_fragments'",
            _ => unreachable!("unsupported call-record database backend"),
        };
        metadata_object(backend, Expr::cust_with_expr(sql, metadata))
    };
    let sql = match backend {
        DbBackend::Sqlite => "json_set(?, '$.sipflow_fragments', json_patch(?, ?))",
        DbBackend::MySql => "JSON_SET(?, '$.sipflow_fragments', JSON_MERGE_PATCH(?, ?))",
        DbBackend::Postgres => "jsonb_set($1, '{sipflow_fragments}', ($2) || ($3))",
        _ => unreachable!("unsupported call-record database backend"),
    };
    let merged = Expr::cust_with_exprs(
        sql,
        [
            metadata_object(backend, selected.clone()),
            extract(stored),
            extract(incoming),
        ],
    );
    // Calls without a signaling archive keep their original metadata verbatim,
    // including SQL NULL; this index must not alter unrelated CDR snapshots.
    Expr::case(has_fragments, merged).finally(selected).into()
}

pub fn extract_sip_username(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Ok(uri) = rsipstack::sip::Uri::try_from(trimmed) {
        if let Some(user) = uri.user() {
            let value = user.to_string();
            if !value.is_empty() {
                return Some(value);
            }
        }

        if trimmed.starts_with("sip:") || trimmed.starts_with("sips:") {
            let without_scheme = trimmed
                .split_once(':')
                .map(|(_, rest)| rest)
                .unwrap_or(trimmed);
            let candidate = without_scheme.split('@').next().unwrap_or_default().trim();
            if !candidate.is_empty() {
                return Some(candidate.to_string());
            }
        }
    }

    let mut candidate = trimmed.split('@').next().unwrap_or(trimmed).trim();
    if let Some(stripped) = candidate.strip_prefix("tel:") {
        candidate = stripped;
    }
    if let Some(stripped) = candidate.strip_prefix("sip:") {
        candidate = stripped;
    }
    if let Some(stripped) = candidate.strip_prefix("sips:") {
        candidate = stripped;
    }
    if candidate.is_empty() {
        None
    } else {
        Some(candidate.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_sip_username_full_uri() {
        assert_eq!(
            extract_sip_username("sip:alice@192.168.1.1:5060"),
            Some("alice".to_string())
        );
        assert_eq!(
            extract_sip_username("sips:bob@example.com"),
            Some("bob".to_string())
        );
        assert_eq!(
            extract_sip_username("sip:+8613800138000@10.0.0.1"),
            Some("+8613800138000".to_string())
        );
    }

    #[test]
    fn extract_sip_username_plain_number() {
        assert_eq!(extract_sip_username("1001"), Some("1001".to_string()));
        assert_eq!(
            extract_sip_username("+8613800138000"),
            Some("+8613800138000".to_string())
        );
    }

    #[test]
    fn extract_sip_username_tel_uri() {
        assert_eq!(extract_sip_username("tel:12345"), Some("12345".to_string()));
    }

    #[test]
    fn extract_sip_username_empty_and_whitespace() {
        assert_eq!(extract_sip_username(""), None);
        assert_eq!(extract_sip_username("   "), None);
    }

    #[test]
    fn extract_sip_username_with_whitespace_trim() {
        assert_eq!(
            extract_sip_username("  sip:alice@example.com  "),
            Some("alice".to_string())
        );
    }
}

pub fn normalize_endpoint_uri(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "rustpbx_call_records")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = true)]
    pub id: i64,
    #[sea_orm(unique)]
    pub call_id: String,
    /// Root session id of the whole logical call. Equals `call_id` for the
    /// root session; every child leg (queue dispatch, REFER transfer, ...)
    /// inherits it, so logical calls can be aggregated with
    /// `GROUP BY session_id`. A primary CDR is derived as
    /// `session_id IS NULL OR session_id = call_id`.
    pub session_id: Option<String>,
    pub display_id: Option<String>,
    pub direction: String,
    pub status: String,
    pub started_at: DateTimeUtc,
    pub ended_at: Option<DateTimeUtc>,
    pub duration_secs: i32,
    pub from_number: Option<String>,
    pub to_number: Option<String>,
    pub caller_name: Option<String>,
    pub agent_name: Option<String>,
    pub queue: Option<String>,
    pub department_id: Option<i64>,
    pub extension_id: Option<i64>,
    pub sip_trunk_id: Option<i64>,
    pub outbound_sip_trunk_id: Option<i64>,
    pub route_id: Option<i64>,
    pub sip_gateway: Option<String>,
    pub rewrite_original_from: Option<String>,
    pub rewrite_original_to: Option<String>,
    pub caller_uri: Option<String>,
    pub callee_uri: Option<String>,
    pub recording_url: Option<String>,
    pub recording_duration_secs: Option<i32>,
    pub has_transcript: bool,
    pub transcript_status: String,
    pub transcript_language: Option<String>,
    pub tags: Option<Json>,
    pub leg_timeline: Option<Json>,
    pub metadata: Option<Json>,
    /// Post-answer media quality on the trunk-facing leg (NULL when the call
    /// has no RTCP report): packet-loss %, jitter and RTT in milliseconds.
    pub media_loss_pct: Option<f64>,
    pub media_jitter_ms: Option<f64>,
    pub media_rtt_ms: Option<f64>,
    /// Normalized hangup initiator/reason (caller / callee / refer / system /
    /// autohangup / noAnswer / canceled / abandoned / ...). Promoted from the
    /// metadata JSON so reports can group and filter without a JSON extract.
    pub hangup_reason: Option<String>,
    /// Final SIP response status code of the call (e.g. 200 / 486 / 487).
    pub sip_status_code: Option<i32>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    pub archived_at: Option<DateTimeUtc>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::department::Entity",
        from = "Column::DepartmentId",
        to = "super::department::Column::Id",
        on_delete = "SetNull",
        on_update = "Cascade"
    )]
    Department,
    #[sea_orm(
        belongs_to = "super::extension::Entity",
        from = "Column::ExtensionId",
        to = "super::extension::Column::Id",
        on_delete = "SetNull",
        on_update = "Cascade"
    )]
    Extension,
    #[sea_orm(
        belongs_to = "super::sip_trunk::Entity",
        from = "Column::SipTrunkId",
        to = "super::sip_trunk::Column::Id",
        on_delete = "SetNull",
        on_update = "Cascade"
    )]
    SipTrunk,
    #[sea_orm(
        belongs_to = "super::routing::Entity",
        from = "Column::RouteId",
        to = "super::routing::Column::Id",
        on_delete = "SetNull",
        on_update = "Cascade"
    )]
    Route,
}

impl ActiveModelBehavior for ActiveModel {}

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(Entity)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(Column::Id)
                            .big_integer()
                            .primary_key()
                            .auto_increment(),
                    )
                    .col(string_len(Column::CallId, 120))
                    .col(string_len_null(Column::DisplayId, 120))
                    .col(string_len(Column::Direction, 16))
                    .col(string_len(Column::Status, 32))
                    .col(timestamp(Column::StartedAt).default(Expr::current_timestamp()))
                    .col(timestamp_null(Column::EndedAt))
                    .col(integer(Column::DurationSecs).not_null().default(0))
                    .col(string_len_null(Column::FromNumber, 64))
                    .col(string_len_null(Column::ToNumber, 64))
                    .col(string_len_null(Column::CallerName, 160))
                    .col(string_len_null(Column::AgentName, 160))
                    .col(string_len_null(Column::Queue, 120))
                    .col(ColumnDef::new(Column::DepartmentId).big_integer().null())
                    .col(ColumnDef::new(Column::ExtensionId).big_integer().null())
                    .col(ColumnDef::new(Column::SipTrunkId).big_integer().null())
                    .col(ColumnDef::new(Column::RouteId).big_integer().null())
                    .col(string_len_null(Column::SipGateway, 160))
                    .col(string_len_null(Column::RewriteOriginalFrom, 128))
                    .col(string_len_null(Column::RewriteOriginalTo, 128))
                    .col(text_null(Column::CallerUri))
                    .col(text_null(Column::CalleeUri))
                    .col(string_len_null(Column::RecordingUrl, 255))
                    .col(integer_null(Column::RecordingDurationSecs))
                    .col(boolean(Column::HasTranscript).default(false))
                    .col(string_len(Column::TranscriptStatus, 32).default("pending"))
                    .col(string_len_null(Column::TranscriptLanguage, 16))
                    .col(json_null(Column::Tags))
                    .col(json_null(Column::LegTimeline))
                    .col(json_null(Column::Metadata))
                    .col(timestamp(Column::CreatedAt).default(Expr::current_timestamp()))
                    .col(timestamp(Column::UpdatedAt).default(Expr::current_timestamp()))
                    .col(timestamp_null(Column::ArchivedAt))
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_call_records_department")
                            .from(Entity, Column::DepartmentId)
                            .to(super::department::Entity, super::department::Column::Id)
                            .on_delete(MigrationForeignKeyAction::SetNull)
                            .on_update(MigrationForeignKeyAction::Cascade),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_call_records_extension")
                            .from(Entity, Column::ExtensionId)
                            .to(super::extension::Entity, super::extension::Column::Id)
                            .on_delete(MigrationForeignKeyAction::SetNull)
                            .on_update(MigrationForeignKeyAction::Cascade),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_call_records_sip_trunk")
                            .from(Entity, Column::SipTrunkId)
                            .to(super::sip_trunk::Entity, super::sip_trunk::Column::Id)
                            .on_delete(MigrationForeignKeyAction::SetNull)
                            .on_update(MigrationForeignKeyAction::Cascade),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_call_records_route")
                            .from(Entity, Column::RouteId)
                            .to(super::routing::Entity, super::routing::Column::Id)
                            .on_delete(MigrationForeignKeyAction::SetNull)
                            .on_update(MigrationForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;

        if !manager
            .has_index("rustpbx_call_records", "idx_rustpbx_call_records_call_id")
            .await?
        {
            manager
                .create_index(
                    Index::create()
                        .name("idx_rustpbx_call_records_call_id")
                        .table(Entity)
                        .col(Column::CallId)
                        .unique()
                        .if_not_exists()
                        .to_owned(),
                )
                .await?;
        }

        if !manager
            .has_index(
                "rustpbx_call_records",
                "idx_rustpbx_call_records_started_at",
            )
            .await?
        {
            manager
                .create_index(
                    Index::create()
                        .name("idx_rustpbx_call_records_started_at")
                        .table(Entity)
                        .col(Column::StartedAt)
                        .col(Column::Direction)
                        .if_not_exists()
                        .to_owned(),
                )
                .await?;
        }

        if !manager
            .has_index("rustpbx_call_records", "idx_rustpbx_call_records_status")
            .await?
        {
            manager
                .create_index(
                    Index::create()
                        .name("idx_rustpbx_call_records_status")
                        .table(Entity)
                        .col(Column::Status)
                        .if_not_exists()
                        .to_owned(),
                )
                .await?;
        }

        if !manager
            .has_index("rustpbx_call_records", "idx_rustpbx_call_records_extension")
            .await?
        {
            manager
                .create_index(
                    Index::create()
                        .name("idx_rustpbx_call_records_extension")
                        .table(Entity)
                        .col(Column::ExtensionId)
                        .if_not_exists()
                        .to_owned(),
                )
                .await?;
        }

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Entity).to_owned())
            .await
    }
}
