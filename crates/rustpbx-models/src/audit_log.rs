use sea_orm::entity::prelude::*;
use sea_orm_migration::prelude::{ColumnDef as MigrationColumnDef, SchemaManager, *};
use serde::Serialize;

/// One audited change. Written by `rustpbx::audit::AuditWriter` — a bounded
/// async writer so an audit entry never blocks or fails the request that
/// caused it.
///
/// Rows are append-only: nothing in the PBX updates or deletes them.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize)]
#[sea_orm(table_name = "audit_log")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = true)]
    pub id: i64,
    #[sea_orm(indexed)]
    pub created_at: DateTimeUtc,
    /// Who made the change: the console user's name, the API token's
    /// synthetic principal, or `unknown` when the request never
    /// authenticated (a refused write is worth auditing too).
    #[sea_orm(indexed)]
    pub actor: String,
    /// What was done, e.g. `put routing`, `settings.storage.update`,
    /// `supervisor.whisper`.
    pub action: String,
    /// What it was done to, e.g. `routing`, `settings`, `call`.
    #[sea_orm(indexed)]
    pub resource: String,
    /// The addressed instance of the resource, when the request carried one
    /// (a trailing path segment).
    pub resource_id: Option<String>,
    pub method: Option<String>,
    pub path: Option<String>,
    pub status: Option<i32>,
    pub source_ip: Option<String>,
    /// The node that wrote the entry (cluster deployments).
    pub node: Option<String>,
    /// State before the change, when the caller has it.
    pub before: Option<Json>,
    /// State after the change: the request body for API writes.
    pub after: Option<Json>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "audit_log"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(Alias::new("audit_log"))
                    .if_not_exists()
                    .col(
                        MigrationColumnDef::new(Alias::new("id"))
                            .big_integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(
                        MigrationColumnDef::new(Alias::new("created_at"))
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .col(MigrationColumnDef::new(Alias::new("actor")).string().string_len(128).not_null())
                    .col(MigrationColumnDef::new(Alias::new("action")).string().string_len(128).not_null())
                    .col(MigrationColumnDef::new(Alias::new("resource")).string().string_len(64).not_null())
                    .col(MigrationColumnDef::new(Alias::new("resource_id")).string().string_len(200).null())
                    .col(MigrationColumnDef::new(Alias::new("method")).string().string_len(16).null())
                    .col(MigrationColumnDef::new(Alias::new("path")).string().string_len(512).null())
                    .col(MigrationColumnDef::new(Alias::new("status")).integer().null())
                    .col(MigrationColumnDef::new(Alias::new("source_ip")).string().string_len(64).null())
                    .col(MigrationColumnDef::new(Alias::new("node")).string().string_len(128).null())
                    .col(MigrationColumnDef::new(Alias::new("before")).json().null())
                    .col(MigrationColumnDef::new(Alias::new("after")).json().null())
                    .to_owned(),
            )
            .await?;
        // Indexes are created separately: SQLite renders inline `.index(...)`
        // on a create-table statement as bare `CONSTRAINT "name" (...)`,
        // which is not valid table-constraint SQL.
        manager
            .create_index(
                Index::create()
                    .if_not_exists()
                    .name("idx_audit_log_created")
                    .table(Alias::new("audit_log"))
                    .col(Alias::new("created_at"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .if_not_exists()
                    .name("idx_audit_log_actor")
                    .table(Alias::new("audit_log"))
                    .col(Alias::new("actor"))
                    .to_owned(),
            )
            .await
    }
}
