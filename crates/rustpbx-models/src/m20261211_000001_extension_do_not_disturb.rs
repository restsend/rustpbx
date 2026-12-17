use sea_orm_migration::prelude::*;

/// Adds `do_not_disturb` to rustpbx_extensions: a persistent DND flag set
/// through the REST API or the console. Presence `dnd` is volatile (a
/// re-REGISTER after offline recovers to idle), so the flag is what
/// survives a phone reboot.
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
                                .not_null()
                                .default(false),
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
