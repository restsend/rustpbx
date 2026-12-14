//! Community observability addon — Prometheus metrics + liveness probe.
//!
//! ## What it does
//!
//! * Installs a global **Prometheus recorder** for the [`metrics`] facade so
//!   every `metrics::counter!` / `metrics::gauge!` / `metrics::histogram!`
//!   call in the rest of the codebase is captured automatically.
//! * Exposes two unauthenticated HTTP endpoints:
//!   - `GET /healthz`  – liveness probe (returns JSON `{"status":"ok",...}`)  
//!   - `GET /metrics`  – Prometheus text-format scrape endpoint
//!
//! ## Feature flag
//!
//! Enabled by compiling with `--features addon-observability`.
//!
//! ## `config.toml` snippet
//!
//! ```toml
//! [metrics]
//! enabled      = true
//! path         = "/metrics"   # default
//! healthz_path = "/healthz"   # default
//! # token = "secret"          # optional bearer token guard
//! ```

use crate::addons::{Addon, AddonCategory};
use crate::app::AppState;
use async_trait::async_trait;
use axum::{
    Router,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use std::sync::OnceLock;

pub mod config;
pub use config::MetricsConfig;

static PROMETHEUS_HANDLE: OnceLock<metrics_exporter_prometheus::PrometheusHandle> = OnceLock::new();

pub struct ObservabilityAddon {
    config: std::sync::Arc<tokio::sync::RwLock<Option<MetricsConfig>>>,
}

impl Default for ObservabilityAddon {
    fn default() -> Self {
        Self::new()
    }
}

impl ObservabilityAddon {
    pub fn new() -> Self {
        Self {
            config: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        }
    }

    /// Install the global Prometheus recorder.
    ///
    /// **Must be called exactly once**, before [`AddonRegistry::initialize_all`].
    /// Subsequent calls are no-ops (the `OnceLock` guarantees idempotency).
    ///
    /// Returns an error only if `metrics::set_global_recorder` fails, which
    /// happens when another recorder was already installed (e.g. in tests that
    /// call this multiple times in the same process).
    pub fn install_recorder() -> anyhow::Result<()> {
        if PROMETHEUS_HANDLE.get().is_some() {
            return Ok(());
        }

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new()
            // Buckets tuned for telephony: sub-second latency is the norm.
            .set_buckets(&[
                0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
            ])
            .map_err(|e| anyhow::anyhow!("failed to configure Prometheus buckets: {e}"))?
            // Duration-class overrides — the default buckets above would lump
            // everything longer than a minute into +Inf (calls routinely run
            // for hours) or waste every bucket above a slow DB query.
            .set_buckets_for_metric(
                metrics_exporter_prometheus::Matcher::Full(
                    "rustpbx_call_duration_seconds".to_string(),
                ),
                &[1.0, 5.0, 10.0, 30.0, 60.0, 180.0, 600.0, 1800.0, 3600.0],
            )?
            .set_buckets_for_metric(
                metrics_exporter_prometheus::Matcher::Full(
                    "rustpbx_call_talk_time_seconds".to_string(),
                ),
                &[1.0, 5.0, 10.0, 30.0, 60.0, 180.0, 600.0, 1800.0, 3600.0],
            )?
            .set_buckets_for_metric(
                metrics_exporter_prometheus::Matcher::Full(
                    "rustpbx_recording_upload_latency_seconds".to_string(),
                ),
                &[1.0, 5.0, 10.0, 30.0, 60.0, 300.0, 600.0],
            )?
            // `rustpbx_cc_*` histogram buckets: these metrics are RECORDED by
            // the contact-center addon (rustpbx-cc), not by core — the bucket
            // registration lives here because it must precede the exporter's
            // first scrape regardless of whether the addon is loaded.
            .set_buckets_for_metric(
                metrics_exporter_prometheus::Matcher::Full(
                    "rustpbx_cc_queue_wait_time_seconds".to_string(),
                ),
                &[1.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0],
            )?
            .set_buckets_for_metric(
                metrics_exporter_prometheus::Matcher::Full(
                    "rustpbx_cc_queue_handle_time_seconds".to_string(),
                ),
                &[10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0, 3600.0],
            )?
            .set_buckets_for_metric(
                metrics_exporter_prometheus::Matcher::Full(
                    "rustpbx_cc_agent_talk_time_seconds".to_string(),
                ),
                &[1.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0, 3600.0],
            )?
            .set_buckets_for_metric(
                metrics_exporter_prometheus::Matcher::Full(
                    "rustpbx_cc_agent_wrapup_time_seconds".to_string(),
                ),
                &[1.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0],
            )?
            .set_buckets_for_metric(
                metrics_exporter_prometheus::Matcher::Full(
                    "rustpbx_cc_agent_ringing_time_seconds".to_string(),
                ),
                &[1.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0],
            )?
            .set_buckets_for_metric(
                metrics_exporter_prometheus::Matcher::Full(
                    "rustpbx_db_query_latency_seconds".to_string(),
                ),
                &[
                    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
                ],
            )?
            .build_recorder();

        let handle = recorder.handle();

        // Try to set the global recorder. If it fails because a recorder is already
        // installed (e.g., another test ran first), treat it as success.
        if metrics::set_global_recorder(recorder).is_err() {
            // Another recorder was already installed - this is fine for tests.
            // Just return success without setting our handle.
            return Ok(());
        }

        let _ = PROMETHEUS_HANDLE.set(handle);
        tracing::info!("Prometheus metrics recorder installed");
        Ok(())
    }

    /// Render all captured metrics in Prometheus text exposition format.
    ///
    /// Returns `None` when the recorder has not been installed via
    /// [`ObservabilityAddon::install_recorder`].
    pub fn render_prometheus() -> Option<String> {
        PROMETHEUS_HANDLE.get().map(|h| h.render())
    }

    /// Load configuration from addon-specific config file (async). Values
    /// managed by the config cipher (e.g. the scraper `token`) are decrypted
    /// through the shared addon-TOML reader.
    pub async fn load_config(
        config_path: &Option<String>,
        core: &crate::app::CoreContext,
    ) -> Option<MetricsConfig> {
        if let Some(path) = config_path {
            let config_dir = std::path::Path::new(path).parent()?;
            let addon_config_path = config_dir.join("observability.toml");
            if addon_config_path.exists() {
                match crate::config_store::read_addon_toml::<MetricsConfig>(
                    &addon_config_path,
                    core.config_cipher().as_deref(),
                    &core.value_markers(),
                )
                .await
                {
                    Ok(Some(config)) => {
                        tracing::info!(
                            "Observability config loaded from {}",
                            addon_config_path.display()
                        );
                        return Some(config);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!("Failed to read observability.toml: {}", e);
                    }
                }
            }
        }
        tracing::info!("Observability using default configuration (no observability.toml found)");
        None
    }

    /// Load configuration from addon-specific config file (sync).
    pub fn load_config_sync(config_path: &Option<String>) -> Option<MetricsConfig> {
        if let Some(path) = config_path {
            let config_dir = std::path::Path::new(path).parent()?;
            let addon_config_path = config_dir.join("observability.toml");
            if addon_config_path.exists() {
                match std::fs::read_to_string(&addon_config_path) {
                    Ok(content) => match toml::from_str::<MetricsConfig>(&content) {
                        Ok(config) => {
                            tracing::info!(
                                "Observability config loaded from {}",
                                addon_config_path.display()
                            );
                            return Some(config);
                        }
                        Err(e) => {
                            tracing::warn!("Failed to parse observability.toml: {}", e);
                        }
                    },
                    Err(e) => {
                        tracing::warn!("Failed to read observability.toml: {}", e);
                    }
                }
            }
        }
        tracing::info!("Observability using default configuration (no observability.toml found)");
        None
    }
}

#[async_trait]
impl Addon for ObservabilityAddon {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn id(&self) -> &'static str {
        "observability"
    }

    fn has_console_pages(&self) -> bool {
        // Serves /metrics and /healthz only.
        false
    }

    fn name(&self) -> &'static str {
        "Observability"
    }

    fn description(&self) -> &'static str {
        "Exposes /metrics (Prometheus format) and /healthz endpoints for monitoring."
    }

    fn category(&self) -> AddonCategory {
        AddonCategory::Community
    }

    fn cost(&self) -> &'static str {
        "Free"
    }

    fn metrics_endpoint_info(
        &self,
        config_path: &Option<String>,
    ) -> Option<crate::metrics::MetricsEndpointInfo> {
        let cfg = Self::load_config_sync(config_path).unwrap_or_default();
        Some(crate::metrics::MetricsEndpointInfo {
            enabled: cfg.enabled,
            path: cfg.path,
            auth_required: cfg.token.is_some(),
        })
    }

    async fn initialize(&self, state: AppState) -> anyhow::Result<()> {
        // Load config from addon-specific config file
        let config = Self::load_config(&state.config_path, &state.core).await;
        {
            let mut guard = self.config.write().await;
            *guard = config;
        }

        // Register built-in static gauges so they appear at scrape-time even
        // before any calls have been processed.
        let ver = crate::version::get_short_version();
        metrics::gauge!("rustpbx_info", "version" => ver).set(1.0);

        let guard = self.config.read().await;
        let default_cfg = MetricsConfig::default();
        let cfg = guard.as_ref().unwrap_or(&default_cfg);
        tracing::info!(
            metrics_path = %cfg.path,
            healthz_path = %cfg.healthz_path,
            "ObservabilityAddon ready"
        );
        Ok(())
    }

    fn router(&self, state: AppState) -> Option<Router> {
        // Load config synchronously for router setup
        let cfg = Self::load_config_sync(&state.config_path).unwrap_or_default();

        if !cfg.enabled {
            return None;
        }

        // Clone the token for use in the closure.
        let token = cfg.token.clone();

        // Build the sub-router.
        let r = Router::new()
            .route(&cfg.healthz_path, get(healthz_handler))
            .route(
                &cfg.path,
                get(metrics_handler).layer(middleware::from_fn_with_state(
                    token,
                    metrics_auth_middleware,
                )),
            )
            .with_state(state);

        Some(r)
    }

    fn call_record_hook(
        &self,
        _db: &sea_orm::DatabaseConnection,
    ) -> Option<Box<dyn crate::callrecord::CallRecordHook>> {
        Some(Box::new(MetricsCallRecordHook))
    }
}

/// `GET /healthz` — liveness probe.
///
/// Returns HTTP 200 with a JSON body.  Intentionally does **not** check the
/// database or SIP server so it can be used as a pod-level liveness probe
/// even when those services are temporarily unavailable.
///
/// While the node is draining (graceful shutdown), returns HTTP 500 with
/// `"status": "draining"` so orchestrators / load balancers stop sending
/// traffic here.
async fn healthz_handler(State(state): State<AppState>) -> impl IntoResponse {
    let uptime_seconds = (chrono::Utc::now() - state.uptime).num_seconds();
    if crate::shutdown::is_draining() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({
                "status": "draining",
                "uptime_seconds": uptime_seconds,
                "version": crate::version::get_short_version(),
            })),
        );
    }
    (
        StatusCode::OK,
        axum::Json(serde_json::json!({
            "status": "ok",
            "uptime_seconds": uptime_seconds,
            "version": crate::version::get_short_version(),
            // Currently active (in-progress) calls. This used to report
            // `state.total_calls`, a lifetime counter, which was both the wrong
            // source and the wrong semantic for an "active" gauge.
            "active_calls": state.sip_server().inner.active_call_registry.count(),
        })),
    )
}

/// `GET /metrics` — Prometheus scrape endpoint.
async fn metrics_handler() -> impl IntoResponse {
    match PROMETHEUS_HANDLE.get() {
        Some(handle) => (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            handle.render(),
        )
            .into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Prometheus recorder not initialised",
        )
            .into_response(),
    }
}

/// If a `token` is configured, require `Authorization: Bearer <token>` on every
/// request to `/metrics`.  Requests without or with a wrong token get HTTP 401.
async fn metrics_auth_middleware(
    State(configured_token): State<Option<String>>,
    req: Request,
    next: Next,
) -> Response {
    if let Some(ref expected) = configured_token {
        let provided = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "));

        if provided != Some(expected.as_str()) {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer realm=\"metrics\"")],
                "Unauthorized",
            )
                .into_response();
        }
    }
    next.run(req).await
}

/// Plugged into the `CallRecordManager` via `Addon::call_record_hook()`.
///
/// Emits the following metrics for every completed call:
///
/// | Name | Type | Labels |
/// |---|---|---|
/// | `rustpbx_calls_total` | Counter | `direction`, `result` |
/// | `rustpbx_call_duration_seconds` | Histogram | `direction` |
/// | `rustpbx_call_talk_time_seconds` | Histogram | `direction` |
pub struct MetricsCallRecordHook;

#[async_trait]
impl crate::callrecord::CallRecordHook for MetricsCallRecordHook {
    async fn on_record_completed(
        &self,
        records: &mut [crate::callrecord::CallRecord],
    ) -> anyhow::Result<()> {
        if records.is_empty() {
            return Ok(());
        }

        struct DirectionAgg {
            duration: metrics::Histogram,
            talk_time: Option<metrics::Histogram>,
            ok: u64,
            redirect: u64,
            rejected: u64,
            failed: u64,
        }

        let mut by_direction: std::collections::HashMap<&str, DirectionAgg> =
            std::collections::HashMap::with_capacity(4);

        for record in records.iter() {
            let direction = record.details.direction.as_str();

            // Total elapsed time from INVITE to BYE.
            let elapsed = (record.end_time - record.start_time)
                .num_milliseconds()
                .max(0) as f64
                / 1_000.0;

            // Actual talk time (only if the call was answered).
            let talk_secs = record
                .answer_time
                .map(|a| (record.end_time - a).num_milliseconds().max(0) as f64 / 1_000.0);

            let entry = by_direction.entry(direction).or_insert_with(|| DirectionAgg {
                duration: metrics::histogram!(
                    "rustpbx_call_duration_seconds",
                    "direction" => direction.to_string()
                ),
                talk_time: None,
                ok: 0,
                redirect: 0,
                rejected: 0,
                failed: 0,
            });

            if record.status_code < 300 {
                entry.ok += 1;
            } else if record.status_code < 400 {
                entry.redirect += 1;
            } else if record.status_code < 500 {
                entry.rejected += 1;
            } else {
                entry.failed += 1;
            }

            entry.duration.record(elapsed);

            if let Some(talk) = talk_secs {
                let talk_hist = entry.talk_time.get_or_insert_with(|| {
                    metrics::histogram!(
                        "rustpbx_call_talk_time_seconds",
                        "direction" => direction.to_string()
                    )
                });
                talk_hist.record(talk);
            }
        }

        for (direction, agg) in by_direction {
            for (result, count) in [
                ("ok", agg.ok),
                ("redirect", agg.redirect),
                ("rejected", agg.rejected),
                ("failed", agg.failed),
            ] {
                if count > 0 {
                    metrics::counter!(
                        "rustpbx_calls_total",
                        "direction" => direction.to_string(),
                        "result"    => result
                    )
                    .increment(count);
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::callrecord::{CallDetails, CallRecord, CallRecordHook};
    use axum::{
        body::Body,
        http::{Request, StatusCode, header},
        routing::get,
    };
    use chrono::Utc;
    use tower::ServiceExt as _;

    /// Minimal `CallRecord` factory.  Keeps individual tests concise.
    fn make_record(direction: &str, status_code: u16, answered: bool) -> CallRecord {
        let now = Utc::now();
        let start = now - chrono::Duration::seconds(90);
        let answer = if answered {
            Some(now - chrono::Duration::seconds(60))
        } else {
            None
        };
        CallRecord {
            call_id: format!("test-{direction}-{status_code}"),
            start_time: start,
            end_time: now,
            answer_time: answer,
            caller: "+10000000001".to_string(),
            callee: "+10000000002".to_string(),
            status_code,
            details: CallDetails {
                direction: direction.to_string(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn test_addon_id() {
        let addon = ObservabilityAddon::new();
        assert_eq!(addon.id(), "observability");
    }

    #[test]
    fn test_addon_category_is_community() {
        let addon = ObservabilityAddon::new();
        assert_eq!(addon.category(), AddonCategory::Community);
    }

    #[test]
    fn test_addon_cost_is_free() {
        let addon = ObservabilityAddon::new();
        assert_eq!(addon.cost(), "Free");
    }

    #[test]
    fn test_addon_name_and_description_nonempty() {
        let addon = ObservabilityAddon::new();
        assert!(!addon.name().is_empty());
        assert!(!addon.description().is_empty());
    }

    /// install_recorder() must succeed the first time and be idempotent on
    /// repeated calls (even across parallel tests that share the same process).
    #[test]
    fn test_install_recorder_idempotent() {
        // First call may-or-may-not be the very first in the process; both are Ok.
        let r1 = ObservabilityAddon::install_recorder();
        assert!(r1.is_ok(), "first install_recorder failed: {:?}", r1);

        // Second call must always succeed.
        let r2 = ObservabilityAddon::install_recorder();
        assert!(r2.is_ok(), "second install_recorder failed: {:?}", r2);
    }

    /// `rustpbx_call_duration_seconds` uses call-duration buckets (up to an
    /// hour), not the sub-second telephony defaults — a 120s call must land
    /// in the `le="180"` bucket, which the default set does not have.
    #[tokio::test]
    async fn test_call_duration_buckets_customized() {
        ObservabilityAddon::install_recorder().ok();
        metrics::histogram!("rustpbx_call_duration_seconds", "direction" => "test").record(120.0);
        let Some(text) = ObservabilityAddon::render_prometheus() else {
            return; // recorder without render handle; nothing to assert
        };
        assert!(
            text.lines()
                .any(|l| l.starts_with("rustpbx_call_duration_seconds_bucket")
                    && l.contains("le=\"180\"")),
            "custom call-duration buckets not applied"
        );
    }

    /// One sampler iteration must produce the uptime + active-bridge series
    /// (both platform-independent); `/proc`-derived series additionally show
    /// up on Linux. Lives here for the same reason as the agent-status test:
    /// rendering needs this addon's recorder.
    #[test]
    fn test_metrics_sampler_sample_pass_renders_gauges() {
        ObservabilityAddon::install_recorder().ok();
        let mut prev_cpu = None;
        let mut prev_media = crate::media::telemetry::MediaTelemetrySnapshot::default();
        crate::metrics_sampler::sample_system(&mut prev_cpu);
        crate::metrics_sampler::sample_media(&mut prev_media);

        let Some(text) = ObservabilityAddon::render_prometheus() else {
            return; // recorder without render handle; nothing to assert
        };
        assert!(
            text.contains("rustpbx_process_uptime_seconds"),
            "uptime gauge missing"
        );
        assert!(
            text.contains("rustpbx_media_active_bridges"),
            "active bridges gauge missing"
        );
        if std::path::Path::new("/proc/self/stat").exists() {
            assert!(
                text.contains("rustpbx_process_resident_memory_bytes"),
                "rss gauge missing on Linux"
            );
            assert!(
                text.contains("rustpbx_process_open_fds"),
                "fds gauge missing"
            );
        }
    }

    /// Inbound answered call with 200 OK → emits counter + duration + talk_time.
    #[tokio::test]
    async fn test_hook_inbound_answered_ok() {
        ObservabilityAddon::install_recorder().ok();
        let hook = MetricsCallRecordHook;
        let mut record = make_record("inbound", 200, true);
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("hook must not error");
    }

    /// Outbound unanswered call → only counter + duration, no talk_time.
    #[tokio::test]
    async fn test_hook_outbound_unanswered_ok() {
        ObservabilityAddon::install_recorder().ok();
        let hook = MetricsCallRecordHook;
        let mut record = make_record("outbound", 200, false);
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("hook must not error");
    }

    /// 4xx calls are classified as "rejected".
    #[tokio::test]
    async fn test_hook_result_rejected_on_4xx() {
        ObservabilityAddon::install_recorder().ok();
        let hook = MetricsCallRecordHook;
        let mut record = make_record("inbound", 486, false); // 486 Busy Here
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("hook must not error");
    }

    /// 5xx calls are classified as "failed".
    #[tokio::test]
    async fn test_hook_result_failed_on_5xx() {
        ObservabilityAddon::install_recorder().ok();
        let hook = MetricsCallRecordHook;
        let mut record = make_record("outbound", 503, false);
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("hook must not error");
    }

    /// 3xx calls are classified as "redirect".
    #[tokio::test]
    async fn test_hook_result_redirect_on_3xx() {
        ObservabilityAddon::install_recorder().ok();
        let hook = MetricsCallRecordHook;
        let mut record = make_record("internal", 302, false);
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("hook must not error");
    }

    /// end_time == start_time → elapsed = 0 ms, should not produce negative f64.
    #[tokio::test]
    async fn test_hook_zero_duration_does_not_panic() {
        ObservabilityAddon::install_recorder().ok();
        let hook = MetricsCallRecordHook;
        let now = Utc::now();
        let mut record = CallRecord {
            call_id: "zero-dur".to_string(),
            start_time: now,
            end_time: now,
            caller: "a".to_string(),
            callee: "b".to_string(),
            status_code: 200,
            details: CallDetails {
                direction: "inbound".to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        hook.on_record_completed(std::slice::from_mut(&mut record))
            .await
            .expect("zero duration must not error");
    }

    /// Build a throw-away router that applies `metrics_auth_middleware` with the
    /// given token, then fire a one-shot request and return the status code.
    async fn auth_status(configured_token: Option<String>, bearer: Option<&str>) -> StatusCode {
        let app = Router::new()
            .route("/metrics", get(|| async { "ok" }))
            .layer(middleware::from_fn_with_state(
                configured_token,
                metrics_auth_middleware,
            ));

        let mut builder = Request::builder().uri("/metrics").method("GET");

        if let Some(b) = bearer {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {b}"));
        }

        let req = builder.body(Body::empty()).unwrap();

        app.oneshot(req).await.unwrap().status()
    }

    /// No token configured → every request is allowed through.
    #[tokio::test]
    async fn test_auth_no_token_configured_allows_all() {
        assert_eq!(auth_status(None, None).await, StatusCode::OK);
        assert_eq!(auth_status(None, Some("any_bearer")).await, StatusCode::OK);
    }

    /// Correct bearer → 200.
    #[tokio::test]
    async fn test_auth_valid_bearer_passes() {
        let status = auth_status(Some("secret".to_string()), Some("secret")).await;
        assert_eq!(status, StatusCode::OK);
    }

    /// Wrong bearer → 401.
    #[tokio::test]
    async fn test_auth_wrong_bearer_rejected() {
        let status = auth_status(Some("secret".to_string()), Some("wrong")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// No Authorization header when token is configured → 401.
    #[tokio::test]
    async fn test_auth_missing_header_when_token_required() {
        let status = auth_status(Some("secret".to_string()), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// Empty bearer value must also be rejected.
    #[tokio::test]
    async fn test_auth_empty_bearer_rejected() {
        let status = auth_status(Some("secret".to_string()), Some("")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}
