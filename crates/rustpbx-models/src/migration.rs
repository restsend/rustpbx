use sea_orm_migration::{MigrationTrait, MigratorTrait};
pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(super::user::Migration),
            Box::new(super::department::Migration),
            Box::new(super::extension::Migration),
            Box::new(super::extension_department::Migration),
            Box::new(super::sip_trunk::Migration),
            Box::new(super::presence::Migration),
            Box::new(super::routing::Migration),
            Box::new(super::call_record::Migration),
            Box::new(super::frequency_limit::Migration),
            Box::new(super::call_record_indices::Migration),
            Box::new(super::call_record_optimization_indices::Migration),
            Box::new(super::call_record_dashboard_index::Migration),
            Box::new(super::call_record_from_number_index::Migration),
            Box::new(super::add_leg_timeline_column::Migration),
            Box::new(super::add_rewrite_columns::Migration),
            Box::new(super::system_notification::Migration),
            Box::new(super::security_ban::Migration),
            Box::new(super::add_user_mfa_columns::Migration),
            Box::new(super::add_sip_trunk_register_columns::Migration),
            Box::new(super::rbac::Migration),
            Box::new(super::add_sip_trunk_rewrite_hostport::Migration),
            Box::new(super::add_metadata_column::Migration),
            Box::new(super::alter_rewrite_columns_length::Migration),
            Box::new(super::add_outbound_sip_trunk_id::Migration),
            Box::new(super::config_entry::Migration),
            Box::new(super::cluster_session::Migration),
            Box::new(super::call_record_session_id_column::Migration),
            Box::new(super::m20260917_000001_cluster_session_target_session_id::Migration),
            Box::new(super::add_call_record_report_columns::Migration),
            Box::new(super::add_call_record_quality_columns::Migration),
            Box::new(super::add_user_session_epoch::Migration),
            Box::new(super::cdr_daily::Migration),
            Box::new(super::runtime_snapshot::Migration),
            Box::new(super::add_long_text_columns::Migration),
            Box::new(super::fix_timestamptz_columns::Migration),
            Box::new(super::m20261012_000001_config_entries_mediumtext::Migration),
            Box::new(super::m20261026_000001_extension_voicemail_default_off::Migration),
            Box::new(super::add_sip_trunk_register_username::Migration),
            Box::new(super::audit_log::Migration),
            Box::new(super::route_direction_any::Migration),
            // Before call_record_created_at_index: its tests roll back the last migration.
            Box::new(super::m20261211_000001_extension_do_not_disturb::Migration),
            Box::new(super::call_record_created_at_index::Migration),
            // The queue addon migration is registered in the addon's own migrator.
        ]
    }
}
