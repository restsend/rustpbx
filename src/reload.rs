//! Unified config-reload pipeline.
//!
//! One registry maps config sections to reload handlers with a single
//! contract (the addon `export_reload` contract, generalized):
//!
//! 1. **Validate first** — a handler must parse and validate everything it
//!    needs *before* mutating live state (fail-closed: a bad section leaves
//!    every other section and the running config untouched);
//! 2. **Swap** — the section's live slots / maps are updated;
//! 3. **Notify** — console pending-reload marks are cleared on success;
//! 4. **Report** — every invocation returns a per-section outcome
//!    (`id` / `display_name` / `class` / `status` / details), never a bare
//!    boolean, so callers can show exactly what applied and what did not.
//!
//! Core config-file sections are registered here; addon sections (queue,
//! IVR, cc-phone, …) come from the addons' [`crate::addons::export_reload`]
//! handlers and are resolved by fall-through, so `POST /ami/v1/reload` can
//! drive the whole server — core and addon sections alike — through one
//! endpoint and one response shape. The legacy per-section endpoints
//! (`/reload/trunks`, `/reload/queues`, …) keep their wire shapes and
//! delegate to the same handlers, so the two entry paths cannot drift.

use crate::app::AppState;
use serde_json::json;
use std::sync::Arc;

/// How a section's changes take effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadClass {
    /// Swapped into live slots; the next request/call observes it.
    Hot,
    /// Read when a new call/session is established; existing calls keep the
    /// value they were created with.
    NewSession,
    /// Built once at startup (listeners, pools, auth backends); changing it
    /// requires `/reload/app` (rolling rebuild) or a process restart.
    RestartRequired,
}

impl ReloadClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            ReloadClass::Hot => "hot",
            ReloadClass::NewSession => "new-session",
            ReloadClass::RestartRequired => "restart-required",
        }
    }
}

/// Static metadata for one reloadable section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReloadSection {
    pub id: &'static str,
    pub display_name: &'static str,
    pub class: ReloadClass,
}

/// One reloadable section. Implementations must be fail-closed (no live
/// mutation before validation succeeds) and idempotent (same config file →
/// same result, so `proxy` + `recording` in one pass is safe).
#[async_trait::async_trait]
pub trait ReloadHandler: Send + Sync {
    fn section(&self) -> ReloadSection;
    async fn reload(&self, app: &AppState) -> Result<serde_json::Value, String>;
}

/// The outcome of invoking one section: owned strings so addon and unknown
/// section ids fit the same shape.
#[derive(Debug)]
pub struct SectionOutcome {
    pub id: String,
    pub display_name: String,
    pub class: &'static str,
    pub outcome: Result<serde_json::Value, String>,
}

impl SectionOutcome {
    pub fn is_ok(&self) -> bool {
        self.outcome.is_ok()
    }

    pub fn to_json(&self) -> serde_json::Value {
        let (status, details, message) = match &self.outcome {
            Ok(details) => ("ok", Some(details.clone()), None),
            Err(message) => ("error", None, Some(message.clone())),
        };
        json!({
            "id": self.id,
            "display_name": self.display_name,
            "class": self.class,
            "status": status,
            "details": details,
            "message": message,
        })
    }
}

/// Overall status across a set of section outcomes.
pub fn overall_status(results: &[SectionOutcome]) -> &'static str {
    let failed = results.iter().filter(|r| !r.is_ok()).count();
    match failed {
        0 => "ok",
        n if n == results.len() => "error",
        _ => "partial",
    }
}

/// Registry of core reload handlers.
pub struct ReloadRegistry {
    handlers: Vec<Box<dyn ReloadHandler>>,
}

impl ReloadRegistry {
    /// The core config-file sections, in a stable order.
    pub fn core() -> Self {
        let mut handlers: Vec<Box<dyn ReloadHandler>> = vec![
            Box::new(TrunksReload),
            Box::new(RoutesReload),
            Box::new(AclReload),
            Box::new(SecurityReload),
        ];
        #[cfg(feature = "console")]
        handlers.push(Box::new(ConsoleAclReload));
        handlers.push(Box::new(RecordingReload));
        handlers.push(Box::new(PlatformReload));
        Self { handlers }
    }

    /// Static metadata for the core sections.
    pub fn sections(&self) -> Vec<ReloadSection> {
        self.handlers.iter().map(|h| h.section()).collect()
    }
}

/// Clear a console pending-reload mark (no-op without the console feature).
/// Indirected through a local enum so console type paths stay feature-gated.
#[derive(Clone, Copy)]
enum PendingTarget {
    Trunks,
    Routes,
    Acl,
}

fn clear_pending(app: &AppState, target: PendingTarget) {
    #[cfg(feature = "console")]
    {
        let target = match target {
            PendingTarget::Trunks => crate::console::ReloadTarget::Trunks,
            PendingTarget::Routes => crate::console::ReloadTarget::Routes,
            PendingTarget::Acl => crate::console::ReloadTarget::Acl,
        };
        if let Some(console) = app.console.as_ref() {
            console.clear_pending_reload(target);
        }
    }
    #[cfg(not(feature = "console"))]
    let _ = (app, target);
}

/// Load the `[proxy]` section from the on-disk configuration (the shared
/// config-override step of the data-context sections). `Ok(None)` when the
/// app runs without a configuration file path.
pub(crate) async fn load_proxy_override(
    app: &AppState,
) -> Result<Option<std::sync::Arc<crate::config::ProxyConfig>>, String> {
    let Some(path) = app.config_path.as_ref() else {
        return Ok(None);
    };
    crate::config::Config::load_async(path)
        .await
        .map(|cfg| Some(std::sync::Arc::new(cfg.proxy)))
        .map_err(|err| format!("Failed to load configuration: {err}"))
}

struct TrunksReload;

#[async_trait::async_trait]
impl ReloadHandler for TrunksReload {
    fn section(&self) -> ReloadSection {
        ReloadSection {
            id: "trunks",
            display_name: "SIP trunks",
            class: ReloadClass::Hot,
        }
    }

    async fn reload(&self, app: &AppState) -> Result<serde_json::Value, String> {
        let config_override = load_proxy_override(app).await?;
        let metrics = app
            .sip_server()
            .inner
            .data_context
            .reload_trunks(true, config_override)
            .await
            .map_err(|error| error.to_string())?;
        clear_pending(app, PendingTarget::Trunks);
        Ok(json!({
            "trunks_reloaded": metrics.total,
            "metrics": metrics,
        }))
    }
}

struct RoutesReload;

#[async_trait::async_trait]
impl ReloadHandler for RoutesReload {
    fn section(&self) -> ReloadSection {
        ReloadSection {
            id: "routes",
            display_name: "Routing rules",
            class: ReloadClass::Hot,
        }
    }

    async fn reload(&self, app: &AppState) -> Result<serde_json::Value, String> {
        let config_override = load_proxy_override(app).await?;
        let metrics = app
            .sip_server()
            .inner
            .data_context
            .reload_routes(true, config_override)
            .await
            .map_err(|error| error.to_string())?;
        clear_pending(app, PendingTarget::Routes);
        Ok(json!({
            "routes_reloaded": metrics.total,
            "metrics": metrics,
        }))
    }
}

struct AclReload;

#[async_trait::async_trait]
impl ReloadHandler for AclReload {
    fn section(&self) -> ReloadSection {
        ReloadSection {
            id: "acl",
            display_name: "ACL rules",
            class: ReloadClass::Hot,
        }
    }

    async fn reload(&self, app: &AppState) -> Result<serde_json::Value, String> {
        let config_override = load_proxy_override(app).await?;
        let metrics = app
            .sip_server()
            .inner
            .data_context
            .reload_acl_rules(true, config_override)
            .await
            .map_err(|error| error.to_string())?;
        clear_pending(app, PendingTarget::Acl);
        Ok(json!({
            "acl_rules_reloaded": metrics.total,
            "metrics": metrics,
            "active_rules": app.sip_server().inner.data_context.acl_rules_snapshot(),
        }))
    }
}

#[cfg(feature = "console")]
struct ConsoleAclReload;

#[cfg(feature = "console")]
#[async_trait::async_trait]
impl ReloadHandler for ConsoleAclReload {
    fn section(&self) -> ReloadSection {
        ReloadSection {
            id: "console_acl",
            display_name: "Console access control",
            class: ReloadClass::Hot,
        }
    }

    async fn reload(&self, app: &AppState) -> Result<serde_json::Value, String> {
        let console = app
            .console
            .clone()
            .ok_or_else(|| "console is not running".to_string())?;
        let path = app
            .config_path
            .clone()
            .ok_or_else(|| "no configuration file path configured".to_string())?;
        let acl = console
            .reload_acl_config(&path)
            .await
            .map_err(|error| error.to_string())?;
        Ok(json!({
            "bootstrap": acl.bootstrap,
            "registration": acl.registration,
        }))
    }
}


struct SecurityReload;

#[async_trait::async_trait]
impl ReloadHandler for SecurityReload {
    fn section(&self) -> ReloadSection {
        ReloadSection {
            id: "security",
            display_name: "Security (auth-failure bans, challenge flood, alerts)",
            class: ReloadClass::Hot,
        }
    }

    async fn reload(&self, app: &AppState) -> Result<serde_json::Value, String> {
        let some_path = app.config_path.clone();
        let Some(path) = some_path else {
            return Err("no configuration file path configured".to_string());
        };
        let config = crate::config::Config::load_async(&path)
            .await
            .map_err(|e| format!("Failed to load configuration: {e}"))?;
        let security = config.security.clone().unwrap_or_default();
        let mail = config.mail.as_ref().and_then(|mail_config| {
            crate::mail::transport_from_config(Some(mail_config))
                .map(|transport| (transport, mail_config.to.clone()))
        });
        let Some(bans) = app.sip_server().inner.bans.clone() else {
            return Err("security ban store is not available".to_string());
        };
        bans.apply_config(&security, mail)
            .await
            .map_err(|e| format!("{e}"))?;
        Ok(ban_store_details(&bans).await)
    }
}

async fn ban_store_details(
    bans: &Arc<crate::security::BanStore>,
) -> serde_json::Value {
    let summary = bans.summary().await;
    json!({
        "enabled": summary.enabled,
        "max_failures": summary.max_failures,
        "window_secs": summary.window_secs,
        "ban_durations_secs": summary.ban_durations_secs,
        "challenge_settle_secs": summary.challenge_settle_secs,
        "reconcile_interval_secs": summary.reconcile_interval_secs,
        "protected_cidrs": summary.protected_cidrs,
        "webhook_configured": summary.webhook_configured,
        "active_bans": summary.active_bans,
    })
}

struct RecordingReload;

#[async_trait::async_trait]
impl ReloadHandler for RecordingReload {
    fn section(&self) -> ReloadSection {
        ReloadSection {
            id: "recording",
            display_name: "Recording policy & upload targets",
            class: ReloadClass::Hot,
        }
    }

    async fn reload(&self, app: &AppState) -> Result<serde_json::Value, String> {
        let path = app
            .config_path
            .clone()
            .ok_or_else(|| "no configuration file path configured".to_string())?;
        let message = app
            .reload_recording_config(&path)
            .await
            .map_err(|error| error.to_string())?;
        Ok(json!({
            "message": message,
            "recorder_path": app.recorder_path(),
        }))
    }
}

struct PlatformReload;

#[async_trait::async_trait]
impl ReloadHandler for PlatformReload {
    fn section(&self) -> ReloadSection {
        ReloadSection {
            id: "platform",
            display_name: "Platform & proxy settings (RTP/SIP contact, codecs, timers, emergency, trust_forward_headers, log_level, [ami])",
            class: ReloadClass::Hot,
        }
    }

    async fn reload(&self, app: &AppState) -> Result<serde_json::Value, String> {
        let path = app
            .config_path
            .clone()
            .ok_or_else(|| "no configuration file path configured".to_string())?;
        let message = app
            .reload_proxy_config(&path)
            .await
            .map_err(|error| error.to_string())?;
        Ok(json!({
            "message": message,
            "trust_forward_headers": crate::handler::middleware::clientaddr::forwarded_headers_trusted(),
            "log_level": crate::log_reload::status(),
        }))
    }
}

/// Invoke the given sections through the unified pipeline. Core sections are
/// handled by [`ReloadRegistry::core`]; addon sections (queue, ivr, cc, …)
/// fall through to the addons' `export_reload` handlers (class `hot`); an id
/// matching neither is reported as an error entry. Duplicate ids are
/// collapsed, preserving order.
pub async fn reload_sections(app: &AppState, ids: &[String]) -> Vec<SectionOutcome> {
    let registry = ReloadRegistry::core();
    let mut results = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        if !seen.insert(id.clone()) {
            continue;
        }
        let outcome = match registry.handlers.iter().find(|h| h.section().id == id) {
            Some(handler) => {
                let section = handler.section();
                let outcome = handler.reload(app).await;
                SectionOutcome {
                    id: section.id.to_string(),
                    display_name: section.display_name.to_string(),
                    class: section.class.as_str(),
                    outcome,
                }
            }
            None => addon_section_outcome(app, id).await,
        };
        results.push(outcome);
    }
    results
}

/// Invoke every known section (core first, then registered addons).
pub async fn reload_all_sections(app: &AppState) -> Vec<SectionOutcome> {
    let registry = ReloadRegistry::core();
    let mut ids: Vec<String> = registry
        .sections()
        .iter()
        .map(|s| s.id.to_string())
        .collect();
    ids.extend(
        app.addon_registry
            .export_reload
            .list()
            .into_iter()
            .map(|(id, _)| id),
    );
    reload_sections(app, &ids).await
}

/// Resolve one non-core section id through the addon export-reload registry.
async fn addon_section_outcome(app: &AppState, id: &str) -> SectionOutcome {
    let display_name = app
        .addon_registry
        .export_reload
        .list()
        .into_iter()
        .find(|(addon_id, _)| addon_id == id)
        .map(|(_, name)| name)
        .unwrap_or_else(|| id.to_string());
    let outcome = match app
        .addon_registry
        .export_reload
        .invoke_selected(std::slice::from_ref(&id.to_string()), app)
        .await
        .into_iter()
        .next()
    {
        Some((_, Ok(details))) => Ok(details),
        Some((_, Err(message))) => Err(message),
        None => Err("unknown reload section".to_string()),
    };
    SectionOutcome {
        id: id.to_string(),
        display_name,
        class: ReloadClass::Hot.as_str(),
        outcome,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_app() -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rustpbx.toml");
        std::fs::write(&path, "[proxy]\naddr = \"0.0.0.0\"\n").unwrap();
        let app = crate::app::AppStateBuilder::new()
            .with_config(crate::config::Config {
                database_url: "sqlite::memory:".into(),
                ami: Some(crate::config::AmiConfig::default()),
                ..Default::default()
            })
            .with_config_metadata(Some(path.to_string_lossy().into_owned()), chrono::Utc::now())
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap();
        (app, dir)
    }

    #[test]
    fn core_registry_lists_stable_sections() {
        let registry = ReloadRegistry::core();
        let sections = registry.sections();
        let ids: Vec<&str> = sections.iter().map(|s| s.id).collect();
        assert!(ids.contains(&"trunks"));
        assert!(ids.contains(&"routes"));
        assert!(ids.contains(&"acl"));
        assert!(ids.contains(&"security"));
        assert!(ids.contains(&"recording"));
        assert!(ids.contains(&"platform"));
        for section in &sections {
            assert_eq!(section.class, ReloadClass::Hot);
        }
    }

    #[tokio::test]
    async fn invoke_runs_data_sections_and_reports_unknown() {
        let _log_guard = crate::log_reload::TestLogFilterGuard::install(
            crate::log_reload::LevelSpec::configured(None),
            None,
        );
        let _trust_guard =
            crate::handler::middleware::clientaddr::TrustForwardedHeadersGuard::set(false);
        let (app, _dir) = test_app().await;

        let results = reload_sections(
            &app,
            &[
                "trunks".into(),
                "routes".into(),
                "acl".into(),
                "security".into(),
                "recording".into(),
                "platform".into(),
                "bogus".into(),
            ],
        )
        .await;
        assert_eq!(results.len(), 7);
        for result in &results[..6] {
            assert!(result.is_ok(), "{} failed: {:?}", result.id, result.outcome);
        }
        assert!(!results[6].is_ok());
        assert_eq!(results[6].outcome.as_ref().unwrap_err(), "unknown reload section");
        let security = &results[3];
        assert_eq!(security.class, "hot");
        assert_eq!(security.outcome.as_ref().unwrap()["enabled"], true);

        // Per-section detail shapes stay stable for the compat endpoints.
        let trunks = &results[0];
        assert_eq!(trunks.class, "hot");
        assert!(
            trunks
                .outcome
                .as_ref()
                .unwrap()
                .get("trunks_reloaded")
                .is_some()
        );

        // Duplicate ids are collapsed.
        let deduped = reload_sections(&app, &["acl".into(), "acl".into()]).await;
        assert_eq!(deduped.len(), 1);

        app.token().cancel();
    }
}
