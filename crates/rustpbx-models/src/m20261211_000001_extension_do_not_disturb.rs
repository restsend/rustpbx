use sea_orm_migration::prelude::*;

/// Adds a nullable `do_not_disturb` to rustpbx_extensions (NULL = off): a
/// persistent DND flag set through the REST API or the console. Presence
/// `dnd` is volatile (a re-REGISTER after offline recovers to idle), so the
/// flag is what survives a phone reboot.
#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if !manager
            .has_column("rustpbx_extensions", "do_not_disturb")
            .await?
        {
            manager
                .alter_table(
                    Table::alter()
                        .table(super::extension::Entity)
                        .add_column(
                            ColumnDef::new(super::extension::Column::DoNotDisturb)
                                .boolean()
                                .null(),
                        )
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::extension;
    use crate::migration::Migrator;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, ConnectionTrait, Database, EntityTrait};
    use sea_orm_migration::{MigrationTrait, MigratorTrait, SchemaManager};

    const MIGRATION: &str = "m20261211_000001_extension_do_not_disturb";

    struct LegacyMigrator;

    #[async_trait::async_trait]
    impl MigratorTrait for LegacyMigrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            Migrator::migrations()
                .into_iter()
                .filter(|migration| migration.name() != MIGRATION)
                .collect()
        }
    }

    #[tokio::test]
    async fn existing_rows_read_as_off_and_the_migration_is_idempotent() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        LegacyMigrator::up(&db, None).await.unwrap();
        // A database from before the column: fresh installs get it from the
        // table's own migration, existing ones only from this one.
        db.execute_unprepared("ALTER TABLE rustpbx_extensions DROP COLUMN do_not_disturb")
            .await
            .unwrap();
        let manager = SchemaManager::new(&db);
        assert!(
            !manager
                .has_column("rustpbx_extensions", "do_not_disturb")
                .await
                .unwrap()
        );
        db.execute_unprepared("INSERT INTO rustpbx_extensions (extension) VALUES ('1001')")
            .await
            .unwrap();

        super::Migration.up(&manager).await.unwrap();
        super::Migration.up(&manager).await.unwrap();

        let row = extension::Entity::find().one(&db).await.unwrap().unwrap();
        assert_eq!(row.do_not_disturb, None);

        let mut active: extension::ActiveModel = row.into();
        active.do_not_disturb = Set(Some(true));
        active.update(&db).await.unwrap();
        let row = extension::Entity::find().one(&db).await.unwrap().unwrap();
        assert_eq!(row.do_not_disturb, Some(true));
    }
}
