use sea_orm::{DbBackend, Set};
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

/// Append pre-serialized trace events to the stored `metadata["trace"]` array
/// of a call record after it has been inserted. Used by the post-call
/// recording upload paths (synchronous HTTP upload in `on_record_completed`,
/// the async S3 uploader and the retry worker) which all run after the saver
/// has persisted the row, so the in-memory record mutation never reaches the
/// database. No-op when the row does not exist (`[callrecord]` s3/http/local
/// storages keep no database row).
///
/// The database appends atomically so concurrent uploads cannot replace each
/// other's trace events or signaling fragments.
pub async fn append_call_trace<C: sea_orm::ConnectionTrait>(
    db: &C,
    call_id: &str,
    events: Vec<serde_json::Value>,
) -> anyhow::Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let backend = db.get_database_backend();
    let metadata = metadata_object(backend, Expr::col(Column::Metadata));
    let metadata = match backend {
        DbBackend::Sqlite => {
            let mut sql = String::from(
                "CASE WHEN json_type(?, '$.trace') IS NULL OR json_type(?, '$.trace') = 'array' \
                 THEN json_set(?, '$.trace', json_insert(COALESCE(json_extract(?, '$.trace'), '[]')",
            );
            let mut args = vec![metadata.clone(); 4];
            for event in events {
                args.push(Expr::val(event));
                sql.push_str(", '$[#]', json(?)");
            }
            sql.push_str(")) ELSE ? END");
            args.push(metadata);
            Expr::cust_with_exprs(sql, args)
        }
        DbBackend::MySql => Expr::cust_with_exprs(
            "CASE WHEN JSON_EXTRACT(?, '$.trace') IS NULL OR JSON_TYPE(JSON_EXTRACT(?, '$.trace')) = 'ARRAY' \
             THEN JSON_SET(?, '$.trace', JSON_MERGE_PRESERVE(COALESCE(JSON_EXTRACT(?, '$.trace'), JSON_ARRAY()), CAST(? AS JSON))) \
             ELSE ? END",
            [
                metadata.clone(),
                metadata.clone(),
                metadata.clone(),
                metadata.clone(),
                Expr::val(Json::Array(events)),
                metadata,
            ],
        ),
        DbBackend::Postgres => Expr::cust_with_exprs(
            "CASE WHEN ($1)->'trace' IS NULL OR jsonb_typeof(($1)->'trace') = 'array' \
             THEN jsonb_set($1, '{trace}', COALESCE(($1)->'trace', '[]'::jsonb) || CAST($2 AS jsonb)) \
             ELSE $1 END",
            [metadata, Expr::val(Json::Array(events))],
        ),
        _ => unreachable!("unsupported call-record database backend"),
    };
    Entity::update_many()
        .col_expr(Column::Metadata, metadata)
        .col_expr(Column::UpdatedAt, Expr::val(chrono::Utc::now()))
        .filter(Column::CallId.eq(call_id))
        .exec(db)
        .await?;
    Ok(())
}

/// Batch version of [`append_call_trace`]: appends trace events for multiple
/// `call_id`s in a single database round-trip on Postgres (one `UPDATE ... FROM
/// (VALUES ...)` statement) or a single transaction on SQLite/MySQL.
///
/// Duplicate `call_id` entries in `entries` are merged in order so a call with
/// multiple segments is updated once.
pub async fn append_call_trace_batch(
    db: &DatabaseConnection,
    entries: Vec<(String, Vec<serde_json::Value>)>,
) -> anyhow::Result<()> {
    use sea_orm::{Statement, TransactionTrait};

    let mut grouped: std::collections::BTreeMap<String, Vec<serde_json::Value>> =
        std::collections::BTreeMap::new();
    for (call_id, events) in entries {
        if !events.is_empty() {
            grouped.entry(call_id).or_default().extend(events);
        }
    }
    if grouped.is_empty() {
        return Ok(());
    }
    if grouped.len() == 1 {
        let (call_id, events) = grouped.into_iter().next().unwrap();
        return append_call_trace(db, &call_id, events).await;
    }

    let backend = db.get_database_backend();
    match backend {
        DbBackend::Postgres => {
            let now = chrono::Utc::now();
            let mut values: Vec<sea_orm::Value> = Vec::with_capacity(1 + grouped.len() * 2);
            values.push(now.into());
            let mut placeholders = Vec::with_capacity(grouped.len());
            for (call_id, events) in grouped {
                let id_idx = values.len() + 1;
                let ev_idx = values.len() + 2;
                values.push(call_id.into());
                values.push(Json::Array(events).into());
                placeholders.push(format!("(CAST(${id_idx} AS text), CAST(${ev_idx} AS jsonb))"));
            }
            let obj = "CASE WHEN jsonb_typeof(CAST(t.metadata AS jsonb)) = 'object' THEN CAST(t.metadata AS jsonb) ELSE '{}'::jsonb END";
            let sql = format!(
                "UPDATE rustpbx_call_records AS t \
                 SET metadata = CASE \
                     WHEN ({obj})->'trace' IS NULL OR jsonb_typeof(({obj})->'trace') = 'array' \
                     THEN jsonb_set({obj}, '{{trace}}', COALESCE(({obj})->'trace', '[]'::jsonb) || v.events) \
                     ELSE {obj} \
                 END, \
                 updated_at = $1 \
                 FROM (VALUES {}) AS v(call_id, events) \
                 WHERE t.call_id = v.call_id",
                placeholders.join(", ")
            );
            db.execute_raw(Statement::from_sql_and_values(backend, sql, values))
                .await?;
            Ok(())
        }
        DbBackend::MySql => {
            let now = chrono::Utc::now();
            let mut values: Vec<sea_orm::Value> = Vec::with_capacity(grouped.len() * 2 + 1);
            let mut selects = Vec::with_capacity(grouped.len());
            for (call_id, events) in grouped {
                values.push(call_id.into());
                values.push(Json::Array(events).into());
                selects.push("SELECT ? AS call_id, CAST(? AS JSON) AS events");
            }
            values.push(now.into());
            let obj = "CASE WHEN JSON_TYPE(t.metadata) = 'OBJECT' THEN t.metadata ELSE JSON_OBJECT() END";
            let sql = format!(
                "UPDATE rustpbx_call_records AS t \
                 JOIN ({}) AS v ON t.call_id = v.call_id \
                 SET t.metadata = CASE \
                     WHEN JSON_EXTRACT({obj}, '$.trace') IS NULL \
                          OR JSON_TYPE(JSON_EXTRACT({obj}, '$.trace')) = 'ARRAY' \
                     THEN JSON_SET({obj}, '$.trace', JSON_MERGE_PRESERVE(COALESCE(JSON_EXTRACT({obj}, '$.trace'), JSON_ARRAY()), v.events)) \
                     ELSE {obj} \
                 END, \
                 t.updated_at = ?",
                selects.join(" UNION ALL ")
            );
            db.execute_raw(Statement::from_sql_and_values(backend, sql, values))
                .await?;
            Ok(())
        }
        DbBackend::Sqlite => {
            let txn = db.begin().await?;
            for (call_id, events) in grouped {
                append_call_trace(&txn, &call_id, events).await?;
            }
            txn.commit().await?;
            Ok(())
        }
        _ => unreachable!("unsupported call-record database backend"),
    }
}

/// Overwrite only the recording URL of a call record after it has been
/// inserted, leaving `recording_duration_secs` untouched. Used by the retry
/// worker, which no longer knows the call's time window when a previously
/// failed HTTP upload finally succeeds.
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
    let backend = db.get_database_backend();
    Entity::update_many()
        .col_expr(
            Column::Metadata,
            sipflow_jsonl_metadata(
                backend,
                metadata_object(backend, Expr::col(Column::Metadata)),
                jsonl_url,
            ),
        )
        .col_expr(Column::UpdatedAt, Expr::val(chrono::Utc::now()))
        .filter(Column::CallId.eq(call_id))
        .exec(db)
        .await?;
    Ok(())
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
    let backend = db.get_database_backend();
    let metadata = Expr::col(Column::Metadata);
    let merged = merge_sipflow_fragments(
        backend,
        metadata.clone(),
        metadata,
        Expr::val(serde_json::json!({"sipflow_fragments": {(fragment_id): jsonl_url}})),
    );
    Entity::update_many()
        .col_expr(
            Column::Metadata,
            sipflow_jsonl_metadata(backend, merged, jsonl_url),
        )
        .col_expr(Column::UpdatedAt, Expr::val(chrono::Utc::now()))
        .filter(Column::CallId.eq(call_id))
        .exec(db)
        .await?;
    Ok(())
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

fn sipflow_jsonl_metadata(backend: DbBackend, metadata: Expr, url: &str) -> Expr {
    let sql = match backend {
        DbBackend::Sqlite | DbBackend::MySql => "JSON_SET(?, '$.sipflow_jsonl', ?)",
        DbBackend::Postgres => "jsonb_set($1, '{sipflow_jsonl}', to_jsonb(CAST($2 AS text)))",
        _ => unreachable!("unsupported call-record database backend"),
    };
    Expr::cust_with_exprs(sql, [metadata, Expr::val(url)])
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
    // PostgreSQL requires both CASE branches to have the same type, even when
    // no fragments exist. Cast directly to preserve SQL NULL on that path.
    let selected = if backend == DbBackend::Postgres {
        Expr::cust_with_expr("CAST($1 AS jsonb)", selected)
    } else {
        selected
    };
    // Calls without a signaling archive keep their original metadata values,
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
