use sea_orm::entity::prelude::*;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_query::ColumnDef as MigrationColumnDef;

#[derive(Clone, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "stored_message")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub instance_id: String,
    pub to_user: String,
    pub to_domain: String,
    pub from_uri: String,
    pub to_uri: String,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
    pub received_at: i64,
    pub expires_at: i64,
    pub attempts: i32,
    pub last_attempt_at: Option<i64>,
}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredMessage")
            .field("id", &self.id)
            .field("to_user", &self.to_user)
            .field("to_domain", &self.to_domain)
            .field("bytes", &self.body.len())
            .field("attempts", &self.attempts)
            .finish_non_exhaustive()
    }
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut body = MigrationColumnDef::new(Column::Body);
        if manager.get_database_backend() == sea_orm::DbBackend::MySql {
            // MySQL BLOB is limited to 65,535 bytes, one byte below the default cap.
            body.custom("LONGBLOB");
        } else {
            body.blob();
        }

        manager
            .create_table(
                Table::create()
                    .table(Entity)
                    .if_not_exists()
                    .col(
                        MigrationColumnDef::new(Column::Id)
                            .big_integer()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(
                        MigrationColumnDef::new(Column::InstanceId)
                            .text()
                            .not_null(),
                    )
                    .col(MigrationColumnDef::new(Column::ToUser).text().not_null())
                    .col(MigrationColumnDef::new(Column::ToDomain).text().not_null())
                    .col(MigrationColumnDef::new(Column::FromUri).text().not_null())
                    .col(MigrationColumnDef::new(Column::ToUri).text().not_null())
                    .col(MigrationColumnDef::new(Column::ContentType).text())
                    .col(body.not_null())
                    .col(
                        MigrationColumnDef::new(Column::ReceivedAt)
                            .big_integer()
                            .not_null(),
                    )
                    .col(
                        MigrationColumnDef::new(Column::ExpiresAt)
                            .big_integer()
                            .not_null(),
                    )
                    .col(
                        MigrationColumnDef::new(Column::Attempts)
                            .integer()
                            .not_null()
                            .default(0),
                    )
                    .col(MigrationColumnDef::new(Column::LastAttemptAt).big_integer())
                    .to_owned(),
            )
            .await?;

        const RECIPIENT_INDEX: &str = "idx_stored_message_recipient_received";
        if !manager.has_index("stored_message", RECIPIENT_INDEX).await? {
            // SeaQuery emits text index prefixes only on MySQL, which requires them.
            manager
                .create_index(
                    Index::create()
                        .name(RECIPIENT_INDEX)
                        .table(Entity)
                        .col((Column::ToUser, 255))
                        .col((Column::ToDomain, 255))
                        .col(Column::ReceivedAt)
                        .to_owned(),
                )
                .await?;
        }

        const EXPIRY_INDEX: &str = "idx_stored_message_expires";
        if !manager.has_index("stored_message", EXPIRY_INDEX).await? {
            manager
                .create_index(
                    Index::create()
                        .name(EXPIRY_INDEX)
                        .table(Entity)
                        .col(Column::ExpiresAt)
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
