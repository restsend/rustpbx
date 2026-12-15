//! The `rustpbx_routes.direction` column predates its enforcement in the
//! routing engine: every stored value was decorative (the console wrote
//! `outbound` as its unenforced default), and rows never filtered anything.
//! Before the engine starts honouring the column, upgrade every existing row
//! to `any` — the same behaviour those rows always had. Directions set after
//! this migration are explicit choices and are enforced.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // A data migration: the column keeps its type and constraints.
        manager
            .get_connection()
            .execute_unprepared("UPDATE rustpbx_routes SET direction = 'any'")
            .await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        // The pre-enforcement values carried no intent; there is nothing to
        // restore.
        Ok(())
    }
}
