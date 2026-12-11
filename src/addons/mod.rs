use crate::app::AppState;
use async_trait::async_trait;
use axum::Router;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub mod events;

#[cfg(feature = "console")]
use crate::console::ConsoleState;

pub use events::{AuthAttempt, AuthAttemptOutcome};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SidebarItem {
    pub name: String,
    /// i18n key for the sidebar item name (e.g., "queue.sidebar_name")
    /// If set, the template will use this for translation lookup.
    pub name_key: Option<String>,
    pub icon: String, // SVG content
    pub url: String,
    pub permission: Option<String>, // Permission required
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddonInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub config_url: Option<String>,
    pub category: AddonCategory,
    pub bundle: Option<String>,
    pub developer: String,
    pub website: String,
    pub cost: String,
    pub screenshots: Vec<String>,
    pub restart_required: bool,
    pub license_status: Option<String>,
    pub license_expiry: Option<String>,
    pub license_plan: Option<String>,
    #[serde(default)]
    pub license_days_left: Option<i64>,
    #[serde(default)]
    pub license_expiring_soon: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum AddonCategory {
    Community,
    Commercial,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptInjection {
    pub url_path_regex: &'static str,
    pub script_url: String,
}

/// Resolve the locales directory for a built-in addon.
///
/// Prefers the compile-time source-tree path
/// (`$CARGO_MANIFEST_DIR/src/addons/<addon_id>/locales`) so translations load
/// regardless of the process working directory (IDE launches, scripts, systemd
/// units, …). When that path does not exist — e.g. inside the Docker image,
/// where addon locales are shipped as `locales/<addon_id>` — falls back to the
/// CWD-relative deployment layout.
pub(crate) fn addon_locales_dir(addon_id: &str) -> String {
    let dev = format!(
        "{}/src/addons/{}/locales",
        env!("CARGO_MANIFEST_DIR"),
        addon_id
    );
    if std::path::Path::new(&dev).is_dir() {
        dev
    } else {
        format!("locales/{}", addon_id)
    }
}

/// `#[async_trait]` only rewrites the `async fn` items (`proxy_server_hook`);
/// every other method stays a plain sync method.
#[async_trait]
pub trait Addon: Send + Sync {
    fn as_any(&self) -> &dyn std::any::Any;

    /// Unique identifier for the addon
    fn id(&self) -> &'static str;

    /// Display name of the addon
    fn name(&self) -> &'static str;

    /// Description of the addon
    fn description(&self) -> &'static str {
        ""
    }

    fn category(&self) -> AddonCategory {
        AddonCategory::Community
    }

    fn bundle(&self) -> Option<&'static str> {
        None
    }

    fn developer(&self) -> &'static str {
        "miuda.ai"
    }

    fn website(&self) -> &'static str {
        ""
    }

    fn cost(&self) -> &'static str {
        "Free"
    }

    fn screenshots(&self) -> Vec<&'static str> {
        vec![]
    }

    /// Initialize the addon (migrations, background tasks, etc.)
    async fn initialize(&self, state: AppState) -> anyhow::Result<()>;

    /// Copy addon-specific typed values from the transaction cookie onto the
    /// dialplan (e.g. wholesale billing context on early Abort). Core never
    /// names addon types — each addon promotes what it owns.
    fn promote_cookie_extensions(
        &self,
        _cookie: &crate::call::TransactionCookie,
        _dialplan: &mut crate::call::Dialplan,
    ) {
    }

    /// When `true`, [`Self::console_api_routes`] are mounted even if the addon
    /// is not listed in `[proxy].addons`. Used by built-in addons (queue) whose
    /// APIs historically shipped unconditionally.
    #[cfg(feature = "console")]
    fn console_api_always_mounted(&self) -> bool {
        false
    }

    /// Return addon-specific error catalog entries (merged into the process-wide
    /// [`crate::call_errors`] registry at startup). Keeps core free of
    /// `cfg(feature = "addon-…")` catalog imports.
    fn error_catalog(&self) -> &'static [crate::call_errors::CallErrInfo] {
        &[]
    }

    /// Extra key/value params for the update-check phone-home (e.g. wholesale CDR count).
    async fn update_check_params(&self, _state: &AppState) -> Vec<(String, String)> {
        vec![]
    }

    /// Tenants available for SIP-trunk binding (wholesale). Empty = no provider.
    async fn list_trunk_tenants(
        &self,
        _db: &sea_orm::DatabaseConnection,
    ) -> Vec<serde_json::Value> {
        vec![]
    }

    /// Current tenant id linked to a SIP trunk, if any.
    async fn get_trunk_tenant_id(
        &self,
        _db: &sea_orm::DatabaseConnection,
        _trunk_id: i64,
    ) -> Option<i64> {
        None
    }

    /// Create / replace / clear the SIP-trunk ↔ tenant link.
    async fn set_trunk_tenant(
        &self,
        _db: &sea_orm::DatabaseConnection,
        _trunk_id: i64,
        _tenant_id: Option<i64>,
        _clear: bool,
    ) -> Result<(), sea_orm::DbErr> {
        Ok(())
    }

    /// Prometheus /metrics UI hints for the console metrics page.
    fn metrics_endpoint_info(
        &self,
        _config_path: &Option<String>,
    ) -> Option<crate::metrics::MetricsEndpointInfo> {
        None
    }

    /// Return API and UI routes to be merged into the main application Router
    fn router(&self, state: AppState) -> Option<Router>;

    /// Return routes merged into the AMI router (before AMI auth middleware).
    ///
    /// Use this for cluster peer-to-peer endpoints that must live under the
    /// configured AMI path and share AMI authentication — without teaching
    /// core about addon-specific paths.
    ///
    /// Paths should be relative to the AMI nest root (e.g. `/cluster/cc_owner_op`).
    fn ami_routes(&self, _state: AppState) -> Option<Router<AppState>> {
        None
    }

    /// Override the built-in WebRTC ICE servers endpoint (browser discovery of
    /// STUN/TURN configuration, including short-lived TURN REST credentials).
    ///
    /// The returned router must register exactly one path, taken from
    /// `[proxy].ice_servers_path` (default [`crate::config::DEFAULT_ICE_SERVERS_PATH`]).
    /// When an override exists, core's own static-config handler is skipped
    /// for that path; the override handler decides its own fallback behavior.
    /// Only the first non-None result across all enabled addons is used.
    fn ice_servers_route(&self, _state: AppState) -> Option<Router> {
        None
    }

    /// Return Sidebar menu items
    fn sidebar_items(&self, _state: AppState) -> Vec<SidebarItem> {
        vec![]
    }

    /// Return the configuration URL for the addon
    fn config_url(&self, state: AppState) -> Option<String> {
        self.sidebar_items(state).first().map(|s| s.url.clone())
    }

    /// Return scripts to be injected into specific pages
    fn inject_scripts(&self) -> Vec<ScriptInjection> {
        vec![]
    }

    /// Return the path to this addon's locale directory, if any.
    ///
    /// Translation files in this directory (e.g. `en.toml`, `zh.toml`) will
    /// be merged into the global i18n cache under the addon's own namespace.
    /// Conventionally the keys should be prefixed with the addon id, e.g.:
    ///
    /// ```toml
    /// # src/addons/queue/locales/en.toml
    /// [queue]
    /// title = "Call Queues"
    /// ```
    fn locales_dir(&self) -> Option<String> {
        None
    }

    /// Absolute or CWD-relative directory holding this addon's minijinja
    /// templates. Searched BEFORE the conventional `src/addons/<id>/templates`
    /// and `templates/<id>` paths, so external addon binaries (which have no
    /// source-tree layout at runtime) can point at their own assets.
    fn template_dir(&self) -> Option<String> {
        None
    }

    /// Whether this addon renders console pages and so needs a template
    /// directory. Addons serving only plain endpoints (e.g. metrics) return
    /// false to stay out of the missing-templates startup check.
    fn has_console_pages(&self) -> bool {
        true
    }

    /// Directory with static assets served under `/static/<addon_id>/`.
    fn static_dir(&self) -> Option<String> {
        None
    }

    /// Return a hook for call record processing
    fn call_record_hook(
        &self,
        _db: &sea_orm::DatabaseConnection,
    ) -> Option<Box<dyn crate::callrecord::CallRecordHook>> {
        None
    }

    /// Optional override for handling CDRs that overflow a full/closed channel.
    /// When an enabled addon returns `Some`, `CallRecordManager` uses it
    /// instead of core's default `LocalJsonlOverflowHandler`.
    fn call_record_overflow_handler(
        &self,
        _config: &crate::config::Config,
    ) -> Option<Arc<dyn crate::callrecord::CallRecordOverflowHandler>> {
        None
    }

    /// Return a hook for proxy server builder. Async so addons can decrypt
    /// their addon config files (e.g. `cc.toml`) through the config cipher.
    async fn proxy_server_hook(
        &self,
        builder: crate::proxy::server::SipServerBuilder,
        _ctx: Arc<crate::app::CoreContext>,
    ) -> crate::proxy::server::SipServerBuilder {
        builder
    }

    /// Return a dialplan inspector registration for the routing stack runtime.
    fn dialplan_inspector_entry(
        &self,
        _config: &crate::config::Config,
    ) -> Option<crate::proxy::routing::inspector_stack::OrderedDialplanInspector> {
        None
    }

    /// Static routing-stack metadata for the console.
    fn routing_contributions(
        &self,
        _config: &crate::config::Config,
    ) -> Vec<crate::proxy::routing::stack::RoutingContribution> {
        vec![]
    }

    fn queue_location_enricher(
        &self,
    ) -> Option<Arc<dyn crate::proxy::call::QueueLocationEnricher>> {
        None
    }

    /// Update the priority of the call's unclaimed shared-queue row in the
    /// addon-owned table. RWI `queue.set_priority` dispatches here so core
    /// never names the owning addon; the caller gates on the gateway's
    /// injected shared-queue DB. Return `true` when a row was updated.
    async fn shared_queue_update_priority(
        &self,
        _db: &sea_orm::DatabaseConnection,
        _call_id: &str,
        _priority: i32,
    ) -> bool {
        false
    }

    /// Shutdown the addon, releasing any resources (background tasks, connections, etc.).
    /// Called during application shutdown after all servers have stopped.
    async fn shutdown(&self) {}

    /// Observe one SIP authentication attempt that carried credentials.
    /// Called synchronously on the auth path: keep implementations cheap
    /// (append to a buffer, bump counters) — never block or do I/O here.
    fn on_auth_attempt(&self, _attempt: &AuthAttempt) {}

    fn branding(&self) -> Option<Arc<dyn crate::branding::BrandingProvider>> {
        None
    }

    /// Return database migrations for this addon.
    fn migrations(&self) -> Vec<Box<dyn sea_orm_migration::MigrationTrait>> {
        vec![]
    }

    /// Seed fixtures for the addon
    async fn seed_fixtures(&self, _state: AppState) -> anyhow::Result<()> {
        Ok(())
    }

    /// Authenticate a user
    async fn authenticate(
        &self,
        _state: AppState,
        _identifier: &str,
        _password: &str,
    ) -> anyhow::Result<Option<crate::models::user::Model>> {
        Ok(None)
    }

    /// Return an export/reload handler for this addon.
    /// Addons that support export-and-reload (e.g. queues, IVR, CC) should
    /// return a handler here so the cluster reload UI can discover them.
    fn export_reload_handler(&self) -> Option<Box<dyn export_reload::ExportReloadHandler>> {
        None
    }

    // ── Console page / API route hooks ──────────────────────────────────────
    //
    // Addons can contribute page routes (rendered inside the console UI) and
    // API routes (served under the api prefix) by overriding these methods.
    // The routes are collected by AddonRegistry and merged at runtime, so the
    // core console code does not need compile-time feature gates.

    /// Return page routes to be merged into the console page router.
    /// These routes are rendered inside the console UI with session auth & CSRF.
    #[cfg(feature = "console")]
    fn console_page_routes(&self, _state: &ConsoleState) -> Option<Router<Arc<ConsoleState>>> {
        None
    }

    /// Return API routes to be merged into the console API router.
    /// These routes are served under the api prefix with api_auth_middleware.
    /// Addons should apply their own middleware layers as needed.
    #[cfg(feature = "console")]
    fn console_api_routes(&self, _state: &ConsoleState) -> Option<Router<Arc<ConsoleState>>> {
        None
    }

    /// Return console API routes that must stay reachable WITHOUT
    /// authentication (e.g. desktop update-client checks and telemetry
    /// ingestion). Merged under the api prefix but OUTSIDE the
    /// api_auth_middleware / csrf_guard layers, so each addon owns its own
    /// abuse protection on these routes (body limits, rate limiting).
    #[cfg(feature = "console")]
    fn console_public_api_routes(
        &self,
        _state: &ConsoleState,
    ) -> Option<Router<Arc<ConsoleState>>> {
        None
    }

    /// Return a phone auth token validator for the API auth middleware.
    /// Only the first non-None result across all addons is used.
    #[cfg(feature = "console")]
    fn phone_auth_validator(
        &self,
        _state: &ConsoleState,
    ) -> Option<crate::auth::DynTokenValidator> {
        None
    }

    // ── CallApp factory hook ─────────────────────────────────────────────────

    /// Build a call application for the given app name.
    ///
    /// Addons can override this to provide custom call apps (e.g., voicemail,
    /// contact center survey). Called before the built-in app factory, so addons
    /// can override built-in apps like "voicemail".
    async fn build_call_app(
        &self,
        _app_name: &str,
        _params: Option<serde_json::Value>,
        _context: &crate::call::app::ApplicationContext,
    ) -> Option<Box<dyn crate::call::app::CallApp>> {
        None
    }

    // ── Extension lifecycle hooks ────────────────────────────────────────────

    /// Called after an extension is created in the database.
    async fn on_extension_created(
        &self,
        _db: &sea_orm::DatabaseConnection,
        _extension: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Called after an extension is updated in the database.
    async fn on_extension_updated(
        &self,
        _db: &sea_orm::DatabaseConnection,
        _extension: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Called before an extension is deleted from the database.
    /// Implementations should clean up related resources.
    /// Errors are logged but do not block the deletion.
    async fn on_extension_deleting(
        &self,
        _db: &sea_orm::DatabaseConnection,
        _extension: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

pub mod export_reload;
pub mod registry;

#[cfg(feature = "addon-observability")]
pub mod observability;

#[cfg(feature = "addon-acme")]
pub mod acme;
#[cfg(feature = "addon-phonebook")]
pub mod phonebook;
#[cfg(feature = "addon-archive")]
pub mod archive;
#[cfg(feature = "addon-transcript")]
pub mod transcript;
pub mod queue;

#[cfg(test)]
mod locale_dir_tests {
    use super::addon_locales_dir;

    /// In a dev build every built-in addon must resolve to its absolute,
    /// source-tree locales directory containing translations for all
    /// supported languages — independent of the process working directory.
    #[test]
    fn builtin_addon_locales_dirs_resolve_to_source_tree() {
        for id in ["acme", "archive", "queue", "transcript"] {
            let dir = addon_locales_dir(id);
            let path = std::path::Path::new(&dir);
            assert!(
                path.is_absolute(),
                "addon '{}' locales dir is not absolute: {}",
                id,
                dir
            );
            assert!(
                path.join("en.toml").is_file(),
                "addon '{}' missing en.toml at {}",
                id,
                dir
            );
            assert!(
                path.join("zh.toml").is_file(),
                "addon '{}' missing zh.toml at {}",
                id,
                dir
            );
        }
    }
}
