use crate::addons::Addon;
use crate::addons::export_reload::ExportReloadRegistry;
use crate::app::AppState;
use std::sync::Arc;

/// Replace `/static` prefix in a URL with the configured static_path.
fn normalize_static_url(url: &str, config: &crate::config::Config) -> String {
    let prefix = config.static_path();
    if url.starts_with("/static/") && prefix != "/static" {
        format!("{}{}", prefix, &url["/static".len()..])
    } else {
        url.to_string()
    }
}

pub struct AddonRegistry {
    addons: Vec<Box<dyn Addon>>,
    pub export_reload: ExportReloadRegistry,
}

impl Default for AddonRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AddonRegistry {
    pub fn new() -> Self {
        let mut addons: Vec<Box<dyn Addon>> = Vec::new();

        // Observability addon (/metrics + /healthz)
        #[cfg(feature = "addon-observability")]
        {
            super::observability::ObservabilityAddon::install_recorder().ok();
            addons.push(Box::new(super::observability::ObservabilityAddon::new()));
        }

        // ACME Addon (Free/Built-in for now as per request)
        #[cfg(feature = "addon-acme")]
        addons.push(Box::new(super::acme::AcmeAddon::new()));

        // Archive Addon
        #[cfg(feature = "addon-archive")]
        addons.push(Box::new(super::archive::ArchiveAddon::new()));

        // Wholesale Addon
        #[cfg(feature = "addon-wholesale")]
        addons.push(Box::new(super::wholesale::WholesaleAddon::new()));

        // Transcript Addon
        #[cfg(feature = "addon-transcript")]
        addons.push(Box::new(super::transcript::TranscriptAddon::new()));

        // Voicemail Addon (Commercial)
        #[cfg(feature = "addon-voicemail")]
        addons.push(Box::new(super::voicemail::VoicemailAddon::new()));

        // IVR Editor Addon (Commercial)
        #[cfg(feature = "addon-ivr-editor")]
        addons.push(Box::new(super::ivr_editor::IvrEditorAddon::new()));

        // Queue Addon
        addons.push(Box::new(super::queue::QueueAddon::new()));

        // CC Addon (Contact Center)
        #[cfg(feature = "addon-cc")]
        addons.push(Box::new(super::cc::CcAddon::new()));

        // Collect export/reload handlers from addons (not gated by feature)
        let mut export_reload = ExportReloadRegistry::default();
        for addon in &addons {
            if let Some(handler) = addon.export_reload_handler() {
                export_reload.register(handler);
            }
        }

        Self {
            addons,
            export_reload,
        }
    }

    pub async fn initialize_all(&self, state: AppState) -> anyhow::Result<()> {
        let config = state.config();
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) {
                tracing::info!("Addon {} is disabled", addon.name());
                continue;
            }
            tracing::info!("Initializing addon: {}", addon.name());
            // Commercial addons would check license here
            if let Err(e) = addon.initialize(state.clone()).await {
                tracing::error!("Failed to initialize addon {}: {}", addon.name(), e);
            }
        }
        Ok(())
    }

    pub async fn seed_all_fixtures(&self, state: AppState) -> anyhow::Result<()> {
        let config = state.config();
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) {
                continue;
            }
            if let Err(e) = addon.seed_fixtures(state.clone()).await {
                tracing::error!("Failed to seed fixtures for addon {}: {}", addon.name(), e);
            }
        }
        Ok(())
    }

    pub fn get_routers(&self, state: AppState) -> axum::Router {
        let config = state.config();
        let mut router = axum::Router::new();
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) {
                continue;
            }
            if let Some(r) = addon.router(state.clone()) {
                router = router.merge(r);
            }
        }
        router
    }

    /// The first enabled addon that overrides the ICE servers endpoint, if any.
    pub fn get_ice_servers_route(&self, state: AppState) -> Option<axum::Router> {
        let config = state.config();
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) {
                continue;
            }
            if let Some(r) = addon.ice_servers_route(state.clone()) {
                return Some(r);
            }
        }
        None
    }

    /// Collect AMI-relative routes from enabled addons (merged under AMI auth).
    pub fn get_ami_routes(&self, state: AppState) -> axum::Router<AppState> {
        let config = state.config();
        let mut router = axum::Router::new();
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) {
                continue;
            }
            if let Some(r) = addon.ami_routes(state.clone()) {
                router = router.merge(r);
            }
        }
        router
    }
}

/// Merge every compiled-in addon's error catalog into `reg`.
///
/// Prefer [`AddonRegistry::merge_error_catalogs_into`] when a live registry is
/// available (app startup). This free function remains for tests that cannot
/// construct a full registry.
#[cfg(any(feature = "addon-wholesale", test))]
pub fn merge_compiled_addon_error_catalogs(reg: &mut crate::call_errors::CallErrRegistry) {
    let _ = &reg;
    #[cfg(feature = "addon-wholesale")]
    {
        use super::Addon;
        reg.merge_slice(super::wholesale::WholesaleAddon::new().error_catalog());
    }
}

impl AddonRegistry {
    pub fn get_injected_scripts(&self, path: &str, config: &crate::config::Config) -> Vec<String> {
        let mut scripts = Vec::new();
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) {
                continue;
            }
            for injection in addon.inject_scripts() {
                if let Ok(re) = regex::Regex::new(injection.url_path_regex)
                    && re.is_match(path)
                {
                    scripts.push(normalize_static_url(&injection.script_url, config));
                }
            }
        }
        scripts
    }

    pub fn get_sidebar_items(&self, state: AppState) -> Vec<super::SidebarItem> {
        let config = state.config();
        self.addons
            .iter()
            .filter(|a| self.is_enabled(a.id(), config))
            .flat_map(|a| a.sidebar_items(state.clone()))
            .collect()
    }

    pub fn get_template_dirs(&self, state: AppState) -> Vec<String> {
        let config = state.config();
        self.addons
            .iter()
            .filter(|a| self.is_enabled(a.id(), config))
            .flat_map(|a| {
                [
                    format!("src/addons/{}/templates", a.id()),
                    format!("templates/{}", a.id()),
                ]
            })
            .collect()
    }

    /// IDs of enabled addons with NO resolvable template directory — neither
    /// the source tree (`src/addons/<id>/templates`, dev checkouts) nor the
    /// deployed layout (`templates/<id>`, packaged images). Their console
    /// pages render 500 TemplateNotFound; the images are mis-packaged.
    pub fn enabled_addons_missing_templates(
        &self,
        config: &crate::config::Config,
    ) -> Vec<String> {
        self.addons
            .iter()
            .filter(|a| self.is_enabled(a.id(), config))
            .filter(|a| {
                let dirs = [
                    format!("src/addons/{}/templates", a.id()),
                    format!("templates/{}", a.id()),
                ];
                !dirs.iter().any(|d| std::path::Path::new(d).is_dir())
            })
            .map(|a| a.id().to_string())
            .collect()
    }

    /// Return locale directories for all addons that provide translations (not just enabled ones).
    /// This is needed because the admin UI needs to display all addons even if not enabled.
    pub fn get_locale_dirs(&self, _state: AppState) -> Vec<(String, String)> {
        self.addons
            .iter()
            .filter_map(|a| a.locales_dir().map(|dir| (a.id().to_string(), dir)))
            .collect()
    }

    pub fn list_addons(&self, state: AppState) -> Vec<super::AddonInfo> {
        let config = state.config().clone();
        self.addons
            .iter()
            .map(|a| {
                let config_url = a.config_url(state.clone());

                super::AddonInfo {
                    id: a.id().to_string(),
                    name: a.name().to_string(),
                    description: a.description().to_string(),
                    enabled: false, // Caller should set this
                    config_url,
                    category: a.category(),
                    bundle: a.bundle().map(|s| s.to_string()),
                    developer: a.developer().to_string(),
                    website: a.website().to_string(),
                    cost: a.cost().to_string(),
                    screenshots: a
                        .screenshots()
                        .iter()
                        .map(|s| normalize_static_url(s, &config))
                        .collect(),
                    restart_required: false, // Caller should set this
                    #[cfg(feature = "commerce")]
                    license_status: None,
                    #[cfg(feature = "commerce")]
                    license_expiry: None,
                    #[cfg(feature = "commerce")]
                    license_plan: None,
                }
            })
            .collect()
    }

    pub fn is_enabled(&self, id: &str, config: &crate::config::Config) -> bool {
        if let Some(addons) = &config.proxy.addons {
            return addons.iter().any(|a| a == id);
        }
        false
    }

    /// Collect routing-stack metadata from enabled addons.
    pub fn routing_contributions(
        &self,
        config: &crate::config::Config,
    ) -> Vec<crate::proxy::routing::stack::RoutingContribution> {
        let mut out = Vec::new();
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) {
                continue;
            }
            out.extend(addon.routing_contributions(config));
        }
        out
    }

    // ── Console route hooks ──────────────────────────────────────────────────

    /// Collect console page routes from all enabled addons.
    #[cfg(feature = "console")]
    pub fn get_console_page_routes(
        &self,
        state: &crate::console::ConsoleState,
        config: &crate::config::Config,
    ) -> Vec<axum::Router<Arc<crate::console::ConsoleState>>> {
        let mut routers = Vec::new();
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) {
                continue;
            }
            if let Some(r) = addon.console_page_routes(state) {
                routers.push(r);
            }
        }
        routers
    }

    /// Collect console API routes from addons.
    ///
    /// Mounted when the addon is enabled in `[proxy].addons`, or when the addon
    /// opts into [`Addon::console_api_always_mounted`] (e.g. queue).
    #[cfg(feature = "console")]
    pub fn get_console_api_routes(
        &self,
        state: &crate::console::ConsoleState,
        config: &crate::config::Config,
    ) -> Vec<axum::Router<Arc<crate::console::ConsoleState>>> {
        let mut routers = Vec::new();
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) && !addon.console_api_always_mounted() {
                continue;
            }
            if let Some(r) = addon.console_api_routes(state) {
                routers.push(r);
            }
        }
        routers
    }

    /// Ask every compiled-in addon to promote cookie extensions onto `dialplan`.
    /// Independent of `[proxy].addons` enablement — matches prior
    /// `cfg(feature = "addon-…")` behavior for CDR early-reject paths.
    pub fn promote_cookie_extensions(
        &self,
        cookie: &crate::call::TransactionCookie,
        dialplan: &mut crate::call::Dialplan,
    ) {
        for addon in &self.addons {
            addon.promote_cookie_extensions(cookie, dialplan);
        }
    }

    /// Merge each addon's error catalog into `reg` (live registry instance).
    pub fn merge_error_catalogs_into(&self, reg: &mut crate::call_errors::CallErrRegistry) {
        for addon in &self.addons {
            let cat = addon.error_catalog();
            if !cat.is_empty() {
                reg.merge_slice(cat);
            }
        }
    }

    /// Collect update-check phone-home params from all addons.
    pub async fn collect_update_check_params(
        &self,
        state: &crate::app::AppState,
    ) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for addon in &self.addons {
            out.extend(addon.update_check_params(state).await);
        }
        out
    }

    /// First non-empty tenant list from any addon (wholesale).
    pub async fn list_trunk_tenants(
        &self,
        db: &sea_orm::DatabaseConnection,
    ) -> Vec<serde_json::Value> {
        for addon in &self.addons {
            let list = addon.list_trunk_tenants(db).await;
            if !list.is_empty() {
                return list;
            }
        }
        Vec::new()
    }

    pub async fn get_trunk_tenant_id(
        &self,
        db: &sea_orm::DatabaseConnection,
        trunk_id: i64,
    ) -> Option<i64> {
        for addon in &self.addons {
            if let Some(id) = addon.get_trunk_tenant_id(db, trunk_id).await {
                return Some(id);
            }
        }
        None
    }

    pub async fn set_trunk_tenant(
        &self,
        db: &sea_orm::DatabaseConnection,
        trunk_id: i64,
        tenant_id: Option<i64>,
        clear: bool,
    ) -> Result<(), sea_orm::DbErr> {
        for addon in &self.addons {
            addon
                .set_trunk_tenant(db, trunk_id, tenant_id, clear)
                .await?;
        }
        Ok(())
    }

    /// First metrics endpoint info from any addon (observability).
    pub fn metrics_endpoint_info(
        &self,
        config_path: &Option<String>,
    ) -> Option<crate::metrics::MetricsEndpointInfo> {
        for addon in &self.addons {
            if let Some(info) = addon.metrics_endpoint_info(config_path) {
                return Some(info);
            }
        }
        None
    }

    /// Get the first phone auth token validator from any enabled addon.
    #[cfg(feature = "console")]
    pub fn get_phone_auth_validator(
        &self,
        state: &crate::console::ConsoleState,
        config: &crate::config::Config,
    ) -> Option<crate::auth::DynTokenValidator> {
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) {
                continue;
            }
            if let Some(validator) = addon.phone_auth_validator(state) {
                return Some(validator);
            }
        }
        None
    }

    pub fn get_call_record_hooks(
        &self,
        config: &crate::config::Config,
        db: &sea_orm::DatabaseConnection,
    ) -> Vec<Box<dyn crate::callrecord::CallRecordHook>> {
        self.addons
            .iter()
            .filter(|a| self.is_enabled(a.id(), config))
            .filter_map(|a| a.call_record_hook(db))
            .collect()
    }

    pub fn get_call_record_overflow_handler(
        &self,
        config: &crate::config::Config,
    ) -> Option<Arc<dyn crate::callrecord::CallRecordOverflowHandler>> {
        self.addons
            .iter()
            .filter(|a| self.is_enabled(a.id(), config))
            .find_map(|a| a.call_record_overflow_handler(config))
    }

    pub fn get_addon(&self, id: &str) -> Option<&dyn Addon> {
        self.addons
            .iter()
            .find(|a| a.id() == id)
            .map(|a| a.as_ref())
    }

    pub async fn authenticate_all(
        &self,
        state: AppState,
        identifier: &str,
        password: &str,
    ) -> anyhow::Result<Option<crate::models::user::Model>> {
        let config = state.config();
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) {
                continue;
            }
            if let Some(user) = addon
                .authenticate(state.clone(), identifier, password)
                .await?
            {
                return Ok(Some(user));
            }
        }
        Ok(None)
    }

    pub async fn apply_proxy_server_hooks(
        &self,
        mut builder: crate::proxy::server::SipServerBuilder,
        ctx: Arc<crate::app::CoreContext>,
    ) -> crate::proxy::server::SipServerBuilder {
        let config = &ctx.config;
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) {
                continue;
            }
            builder = addon.proxy_server_hook(builder, ctx.clone()).await;
            if let Some(entry) = addon.dialplan_inspector_entry(config) {
                builder = builder.with_dialplan_inspector_entry(entry);
            }
            if let Some(enricher) = addon.queue_location_enricher() {
                builder = builder.with_queue_location_enricher(enricher);
            }
        }
        builder
    }

    // ── Extension lifecycle hooks ───────────────────────────────────────────

    pub async fn on_extension_created(
        &self,
        config: &crate::config::Config,
        db: &sea_orm::DatabaseConnection,
        extension: &str,
    ) {
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) {
                continue;
            }
            if let Err(e) = addon.on_extension_created(db, extension).await {
                tracing::warn!(
                    addon = %addon.id(),
                    extension = %extension,
                    error = %e,
                    "on_extension_created hook failed"
                );
            }
        }
    }

    pub async fn on_extension_updated(
        &self,
        config: &crate::config::Config,
        db: &sea_orm::DatabaseConnection,
        extension: &str,
    ) {
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) {
                continue;
            }
            if let Err(e) = addon.on_extension_updated(db, extension).await {
                tracing::warn!(
                    addon = %addon.id(),
                    extension = %extension,
                    error = %e,
                    "on_extension_updated hook failed"
                );
            }
        }
    }

    pub async fn on_extension_deleting(
        &self,
        config: &crate::config::Config,
        db: &sea_orm::DatabaseConnection,
        extension: &str,
    ) {
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), config) {
                continue;
            }
            if let Err(e) = addon.on_extension_deleting(db, extension).await {
                tracing::warn!(
                    addon = %addon.id(),
                    extension = %extension,
                    error = %e,
                    "on_extension_deleting hook failed"
                );
            }
        }
    }

    /// Build a call app from the first enabled addon that handles the app name.
    pub async fn build_call_app(
        &self,
        app_name: &str,
        params: Option<serde_json::Value>,
        context: &crate::call::app::ApplicationContext,
    ) -> Option<Box<dyn crate::call::app::CallApp>> {
        for addon in &self.addons {
            if !self.is_enabled(addon.id(), &context.config) {
                continue;
            }
            if let Some(app) = addon
                .build_call_app(app_name, params.clone(), context)
                .await
            {
                return Some(app);
            }
        }
        None
    }

    /// Shutdown all addons, releasing resources.
    pub async fn shutdown_all(&self) {
        for addon in &self.addons {
            addon.shutdown().await;
        }
    }

    /// Run database migrations for all enabled addons.
    pub async fn run_migrations(&self, db: &sea_orm::DatabaseConnection) -> anyhow::Result<()> {
        let manager = sea_orm_migration::SchemaManager::new(db);
        for addon in &self.addons {
            for migration in addon.migrations() {
                if let Err(e) = migration.up(&manager).await {
                    return Err(anyhow::anyhow!(
                        "Migration '{}' for addon '{}' failed: {}",
                        migration.name(),
                        addon.name(),
                        e
                    ));
                }
            }
        }
        Ok(())
    }
}
