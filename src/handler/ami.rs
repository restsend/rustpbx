use crate::rwi::RwiGatewayRef;
use crate::{
    app::AppState,
    handler::middleware::clientaddr::ClientAddr,
    preflight,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::TimeZone;
use serde::{Deserialize, Serialize};
#[cfg(test)]
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::time::{Duration, sleep};
use tracing::{info, warn};

pub fn ami_router(app_state: AppState) -> Router<AppState> {
    let ami_path = app_state
        .config()
        .proxy
        .ami_path
        .clone()
        .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());
    let r = Router::new()
        .route("/health", get(health_handler))
        .route("/dialogs", get(list_dialogs))
        .route("/hangup/{id}", get(hangup_dialog))
        .route("/transactions", get(list_transactions))
        .route("/shutdown", post(shutdown_handler))
        .route("/reload/trunks", post(reload_trunks_handler))
        .route("/trunk_registrations", get(trunk_registrations_handler))
        .route("/reload/routes", post(reload_routes_handler))
        .route("/reload/acl", post(reload_acl_handler))
        .route(
            "/reload",
            get(reload_sections_list_handler).post(reload_pipeline_handler),
        )
        .route("/reload/proxy", post(reload_proxy_handler))
        .route("/reload/recording", post(reload_recording_handler))
        .route(
            "/log_level",
            get(log_level_status_handler)
                .put(log_level_update_handler)
                .delete(log_level_restore_handler),
        );
    #[cfg(feature = "console")]
    let r = r.route("/reload/console_acl", post(reload_console_acl_handler));
    let r = r
        .route("/reload/app", post(reload_app_handler))
        .route("/reload/queues", post(reload_queues_handler))
        .route("/reload/ivr", post(reload_ivr_handler))
        .route(
            "/frequency_limits",
            get(list_frequency_limits).delete(clear_frequency_limits),
        )
        .route(
            "/bans",
            get(list_bans).delete(release_ban),
        )
        .route("/sipflow/flow/{call_id}", get(query_sipflow_flow))
        .route("/sipflow/media/{call_id}", get(query_sipflow_media));
    #[cfg(feature = "commerce")]
    let r = r.route("/calls", get(calls_query_handler));

    // Outbound dial SSE endpoint — config-gated.
    let r = if app_state
        .config()
        .outbound
        .as_ref()
        .is_some_and(|c| c.enabled)
    {
        r.route("/outbound/dial", post(outbound_dial_handler))
    } else {
        r
    };

    #[cfg(feature = "commerce")]
    let r = r
        .route("/cluster/ping", post(cluster_ping_handler))
        .route("/cluster/reload_config", get(cluster_reload_config_handler))
        .route("/cluster/reload_sync", post(cluster_reload_sync_handler))
        .route(
            "/cluster/evaluate_route",
            post(cluster_evaluate_route_handler),
        )
        .route(
            "/cluster/dispatch_command",
            post(cluster_dispatch_command_handler),
        )
        .route("/cluster/forward_sip", post(cluster_forward_sip_handler))
        .route(
            "/cluster/query_transfer_target_dialog",
            post(cluster_query_transfer_target_dialog_handler),
        )
        .route(
            "/cluster/show_session/{session_id}",
            get(cluster_show_session_handler),
        )
        .route(
            "/cluster/session_owner/{call_id}",
            get(cluster_session_owner_handler),
        )
        .route("/cluster/list_calls", get(cluster_list_calls_handler))
        .route("/cluster/logs/recent", get(cluster_logs_recent_handler))
        .route("/cluster/logs/follow", get(cluster_logs_follow_handler))
        .route("/cluster/logs/search", get(cluster_logs_search_handler));
    // Addon-owned AMI routes (e.g. CC `/cc/admin_cmd` collect-logs/screenshot,
    // `/cluster/cc_owner_op`) — core stays free of addon path knowledge.
    // NOT commerce-gated: any enabled addon may contribute routes (the trait
    // default contributes none), and the cc console needs them in plain
    // `contact-center` builds too.
    let r = r.merge(app_state.addon_registry.get_ami_routes(app_state.clone()));

    // Cluster event sync endpoints (AMI HTTP replaces old SIP MESSAGE).
    // NOT commerce-gated: the broadcast side initializes for ANY build with
    // `[cluster].peers` set, so every cluster node must be able to receive.
    // Paths derive from the same `event_etags` constants the broadcast side
    // uses — the URL/route pairing cannot silently drift again.
    use crate::proxy::cluster_event::event_etags;
    let r = r
        .route(
            &format!("/cluster/event/{}", event_etags::PRESENCE),
            post(cluster_event_presence),
        )
        .route(
            &format!("/cluster/event/{}", event_etags::LOCATOR),
            post(cluster_event_locator),
        )
        .route(
            &format!("/cluster/event/{}", event_etags::AGENT_STATUS),
            post(cluster_event_agent_status),
        )
        .route(
            &format!("/cluster/event/{}", event_etags::QUEUE),
            post(cluster_event_queue),
        )
        .route(
            &format!("/cluster/event/{}", event_etags::USER_DATA),
            post(cluster_event_user_data),
        )
        .route(
            &format!("/cluster/event/{}", event_etags::SECURITY_BAN),
            post(cluster_event_security_ban),
        )
        // Owner-routed session user-data ops: a peer that does not host the
        // session forwards `PUT/GET /calls/active/{id}/userdata` here.
        .route("/cluster/set_userdata", post(cluster_set_userdata))
        .route("/cluster/get_userdata", post(cluster_get_userdata))
        // Owner-routed call vars: same contract — TERMINAL, apply locally.
        .route("/cluster/set_var", post(cluster_set_var))
        .route("/cluster/get_var", post(cluster_get_var))
        // Generic owner-routed RWI command envelope (terminal = local
        // process_command; see `processor::execute_session_op_local`).
        .route("/cluster/session_op", post(cluster_session_op));

    let r = r.layer(middleware::from_fn_with_state(
        app_state.clone(),
        crate::rolling::ami_forward_middleware,
    ));
    let r = r.layer(middleware::from_fn_with_state(
        app_state.clone(),
        crate::handler::middleware::ami_auth::ami_auth_middleware,
    ));
    Router::new().nest(&ami_path, r).with_state(app_state)
}

/// Thin adapter that builds an `OutboundContext` from `AppState` and delegates
/// to the outbound module's SSE handler.
async fn outbound_dial_handler(
    State(app): State<AppState>,
    Json(req): Json<crate::outbound::DialRequest>,
) -> Response {
    match crate::outbound::OutboundContext::from_app_state(&app) {
        Some(ctx) => crate::outbound::api::execute_dial_response(ctx, req).await,
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "outbound module not enabled (set [outbound] enabled = true)"
            })),
        )
            .into_response(),
    }
}

pub(super) async fn health_handler(State(state): State<AppState>) -> Response {
    let tx_stats = state.sip_server().inner.endpoint.inner.get_stats();
    let app_tasks = {
        let mut map = serde_json::Map::new();
        map.insert(
            "total".to_string(),
            serde_json::json!(crate::utils::active_task_count()),
        );
        // Flat "spawn location: live task count" entries — sorted by count
        // descending so the hottest spawn sites read first.
        let mut metrics: Vec<(String, usize)> =
            crate::utils::task_metrics_snapshot().into_iter().collect();
        metrics.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (loc, count) in metrics {
            map.insert(loc, serde_json::json!(count));
        }
        map
    };

    let sip = state.sip_server();
    let sipserver_stats = serde_json::json!({
        "transactions": serde_json::json!({
            "running": tx_stats.running_transactions,
            "finished": tx_stats.finished_transactions,
            "waiting_ack": tx_stats.waiting_ack,
        }),
        "dialogs": sip.inner.dialog_layer.len(),
        "calls": sip.inner.active_call_registry.count(),
        "running_tx": sip.inner.runnings_tx.load(Ordering::Relaxed),
        "transport_connections": sip
            .inner
            .endpoint
            .inner
            .transport_layer
            .connections_count(),
        "leak": serde_json::json!({
            "handles_by_dialog": sip.inner.active_call_registry.handles_by_dialog_count(),
            "dialogs_by_session": sip.inner.active_call_registry.dialog_by_session_count(),
        }),
        "dashmaps": serde_json::json!({
            "trunks": sip.inner.data_context.trunks.len(),
            "queues": sip.inner.data_context.queues.len(),
            "debug_routes": sip.inner.data_context.debug_routes.len(),
            "presence_states": sip.inner.presence_manager.states_len(),
            "presence_subscribers": sip.inner.presence_manager.subscribers_len(),
            "mwi_subscribers": sip.inner.presence_manager.mwi_subscribers_len(),
        }),
    });

    let callrecord_stats = match state.core.callrecord_stats {
        Some(ref stats) => serde_json::json!(stats.as_ref() as &crate::callrecord::CallRecordStats),
        None => {
            serde_json::json!({})
        }
    };

    let rwi_meta_store_size = state
        .core
        .rwi_gateway
        .as_ref()
        .map(|gw| gw.read().meta_store.len())
        .unwrap_or(0);
    let rwi_gateway_configured = state.core.rwi_gateway.is_some();

    let locator_stats = match sip.inner.locator.online_stats().await {
        Ok(stats) => serde_json::to_value(stats).unwrap_or_else(|_| serde_json::json!({})),
        Err(e) => serde_json::json!({ "error": e.to_string() }),
    };

    let health = serde_json::json!({
        "status": if crate::shutdown::is_draining() { "draining" } else { "running" },
        "uptime": state.uptime,
        "version": crate::version::get_version_info(),
        "total": state.total_calls.load(Ordering::Relaxed),
        "failed": state.total_failed_calls.load(Ordering::Relaxed),
        "tasks": app_tasks,
        "tokio": crate::utils::tokio_runtime_metrics(),
        "sipserver": sipserver_stats,
        "callrecord": callrecord_stats,
        "locator": locator_stats,
        "rwi": {
            "gateway_configured": rwi_gateway_configured,
            "meta_store_size": rwi_meta_store_size,
        },
    });
    if crate::shutdown::is_draining() {
        // A draining node reports 500 so load balancers / cluster peers
        // (e.g. siprouted health checks) stop sending new traffic here.
        (StatusCode::INTERNAL_SERVER_ERROR, Json(health)).into_response()
    } else {
        Json(health).into_response()
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ShutdownRequest {
    /// Immediate cancel-and-exit (bypasses the drain).
    force: bool,
    /// Max seconds to wait for active calls to finish before force
    /// exiting. `None` waits indefinitely.
    timeout_secs: Option<u64>,
}

async fn shutdown_handler(
    State(state): State<AppState>,
    client_ip: ClientAddr,
    body: Option<Json<ShutdownRequest>>,
) -> Response {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    if req.force {
        warn!(%client_ip, "Force shutdown initiated via /shutdown endpoint");
        state.token().cancel();
        return Json(serde_json::json!({"status": "shutdown initiated"})).into_response();
    }

    let active_calls = state.sip_server().inner.active_call_registry.count();
    if crate::shutdown::is_draining() {
        // Idempotent: already draining, just report current status.
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "status": "draining",
                "active_calls": active_calls,
            })),
        )
            .into_response();
    }

    crate::shutdown::initiate();
    info!(
        %client_ip,
        active_calls,
        timeout_secs = req.timeout_secs,
        "Graceful shutdown initiated: draining, new calls rejected (REGISTER/CANCEL pass), \
         WS upgrades refused, idle connections evicted, health/OPTIONS report 500 until exit"
    );

    let drain_state = state.clone();
    tokio::spawn(async move {
        // Explicit request timeout wins; otherwise the configured
        // [graceful_shutdown].drain_timeout_secs (default 300s).
        let timeout = req
            .timeout_secs
            .map(Duration::from_secs)
            .or_else(|| drain_state.config().graceful_shutdown_timeout());
        crate::shutdown::drain_and_stop(&drain_state, timeout).await;
    });

    Json(serde_json::json!({
        "status": "draining",
        "active_calls": active_calls,
    }))
    .into_response()
}

trait DialogInfo {
    fn to_json(&self) -> serde_json::Value;
}

impl DialogInfo for rsipstack::dialog::dialog::Dialog {
    fn to_json(&self) -> serde_json::Value {
        let state = self.state();
        serde_json::json!({
            "state": state.to_string(),
            "from": self.from().to_string(),
            "to": self.to().to_string()
        })
    }
}

async fn list_dialogs(State(state): State<AppState>) -> Response {
    let mut result = Vec::new();
    // Typed identities: the Display form is ambiguous when the wire
    // Call-ID itself contains '-' (queue re-dial legs dial `{base}-rN`).
    let ids = state.sip_server().inner.dialog_layer.dialog_ids();
    for id in ids {
        if let Some(dialog) = state.sip_server().inner.dialog_layer.get_dialog(&id) {
            result.push(dialog.to_json());
        }
    }
    Json(result).into_response()
}

async fn hangup_dialog(Path(id): Path<String>, State(state): State<AppState>) -> Response {
    if let Some(dlg) = state.sip_server.inner.dialog_layer.get_dialog_with(&id) {
        match dlg.hangup().await {
            Ok(()) => {
                return Json(serde_json::json!({
                    "status": "ok",
                    "message": format!("Dialog with id '{}' hangup initiated", id),
                }))
                .into_response();
            }
            Err(err) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "status": "error",
                        "message": format!("Failed to hangup dialog with id '{}': {}", id, err),
                    })),
                )
                    .into_response();
            }
        }
    }
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({
            "status": "error",
            "message": format!("Dialog with id '{}' not found", id),
        })),
    )
        .into_response()
}

async fn list_transactions(State(state): State<AppState>) -> Response {
    let mut result = Vec::new();
    if let Some(ids) = state
        .sip_server()
        .inner
        .endpoint
        .inner
        .get_running_transactions()
    {
        result.extend(ids)
    }
    let result: Vec<String> = result.iter().map(|key| key.to_string()).collect();
    Json(result).into_response()
}

/// Finalize a trunks/routes reload response, optionally fanning the reload out
/// to every configured cluster peer.
///
/// When `sync_cluster` is true (commerce feature), the supplied payload is
/// broadcast via [`fanout_reload_to_peers`] and `"synced"` / `"peers"` keys
/// are added to the response (same shape as `/reload/queues`).
#[cfg_attr(not(feature = "commerce"), allow(unused_variables))]
async fn finish_trunk_route_reload(
    state: &AppState,
    body: serde_json::Value,
    sync_cluster: bool,
    trunks: bool,
    routes: bool,
) -> Response {
    #[cfg(feature = "commerce")]
    if sync_cluster {
        let payload = PingReloadPayload {
            trunks,
            routes,
            addons: Vec::new(),
            sections: Vec::new(),
        };
        let peers = fanout_reload_to_peers(state, &payload).await;
        let peers_json = serde_json::to_value(&peers).unwrap_or(serde_json::json!([]));
        let mut body = body;
        if let Some(obj) = body.as_object_mut() {
            obj.insert("synced".into(), serde_json::Value::Bool(true));
            obj.insert("peers".into(), peers_json);
        }
        return Json(body).into_response();
    }

    #[cfg(not(feature = "commerce"))]
    if sync_cluster {
        let mut body = body;
        if let Some(obj) = body.as_object_mut() {
            obj.insert("synced".into(), serde_json::Value::Bool(false));
            obj.insert("peers".into(), serde_json::json!([]));
            obj.insert(
                "note".into(),
                serde_json::Value::String(
                    "cluster sync requires the 'commerce' feature".to_string(),
                ),
            );
        }
        return Json(body).into_response();
    }

    Json(body).into_response()
}

async fn reload_trunks_handler(
    State(state): State<AppState>,
    client_ip: ClientAddr,
    Query(params): Query<ReloadAddonParams>,
) -> Response {
    info!(
        %client_ip,
        sync_cluster = params.sync_cluster,
        "Reload SIP trunks via /reload/trunks endpoint"
    );

    match run_single_section(&state, "trunks").await {
        Ok(details) => {
            finish_trunk_route_reload(&state, set_section_ok(details), params.sync_cluster, true, false)
                .await
        }
        Err(message) => {
            warn!(%client_ip, error = %message, "Trunk reload failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "status": "error",
                    "message": message,
                })),
            )
                .into_response()
        }
    }
}

async fn trunk_registrations_handler(State(state): State<AppState>) -> Response {
    let statuses = state
        .sip_server()
        .inner
        .data_context
        .trunk_registrar()
        .get_statuses();
    Json(serde_json::json!({
        "registrations": statuses,
    }))
    .into_response()
}

/// Maximum auto-revert window accepted on `PUT /log_level` (24 hours).
const MAX_TEMPORARY_LOG_LEVEL_SECS: u64 = 86_400;

#[derive(Debug, Default, serde::Deserialize)]
struct LogLevelUpdateParams {
    /// Also set the level on every configured cluster peer.
    #[serde(default)]
    sync_cluster: bool,
}

/// Body of `PUT /log_level`:
///
/// - `level`: filter directives to put in force, e.g. `"debug"` or
///   `"info,rustpbx::proxy=debug"`; an explicit `null` restores the configured
///   level; omitted keeps the level in force.
/// - `revert_after_secs`: keep it only for a while, then restore the configured
///   level (`1..=86400`); `0` drops any pending revert timer; omitted = keep
///   until changed again.
///
/// `{"level": "debug", "revert_after_secs": 600}` is the diagnostic session:
/// debug for ten minutes, then back to the configured level even if the
/// operator walks away. `{"revert_after_secs": 600}` re-arms the timer of the
/// level in force. `{"level": null}` (or `DELETE /log_level`) restores the
/// configured level now.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LogLevelUpdatePayload {
    #[serde(default, with = "serde_with::rust::double_option")]
    level: Option<Option<String>>,
    #[serde(default)]
    revert_after_secs: Option<u64>,
}

enum LevelChange {
    /// Keep these directives for a while, then restore the configured level.
    Temporary(String, std::time::Duration),
    /// Replace the configured level.
    Persistent(String),
    /// Restore the configured level, ending a temporary one.
    Restore,
    /// Keep the level in force, re-arming its timer (`None` = drop the timer
    /// and keep the level as the configured one).
    Retime(Option<std::time::Duration>),
}

fn plan_level_change(payload: LogLevelUpdatePayload) -> Result<LevelChange, String> {
    if let Some(secs) = payload.revert_after_secs
        && secs > MAX_TEMPORARY_LOG_LEVEL_SECS
    {
        return Err(format!(
            "revert_after_secs must not exceed {MAX_TEMPORARY_LOG_LEVEL_SECS}"
        ));
    }
    match (payload.level, payload.revert_after_secs) {
        (Some(Some(level)), Some(secs)) if secs > 0 => {
            crate::log_reload::validate_level(&level)?;
            Ok(LevelChange::Temporary(
                level,
                std::time::Duration::from_secs(secs),
            ))
        }
        (Some(Some(level)), _) => {
            crate::log_reload::validate_level(&level)?;
            Ok(LevelChange::Persistent(level))
        }
        (Some(None), _) => Ok(LevelChange::Restore),
        (None, Some(secs)) if secs > 0 => Ok(LevelChange::Retime(Some(
            std::time::Duration::from_secs(secs),
        ))),
        (None, Some(0)) => Ok(LevelChange::Retime(None)),
        (None, None) => Err("nothing to change: give level or revert_after_secs".to_string()),
        (None, Some(_)) => unreachable!(),
    }
}

fn log_level_response(status: &crate::log_reload::LogLevelStatus) -> serde_json::Value {
    let mut body = serde_json::to_value(status).unwrap_or_default();
    if let Some(obj) = body.as_object_mut() {
        obj.insert("status".into(), serde_json::Value::String("ok".into()));
    }
    body
}

/// The level in force, the configured level and whether a temporary one is
/// active — so an operator (or the console) can see that a diagnostic level
/// is still on and when it reverts.
async fn log_level_status_handler(State(_state): State<AppState>, client: ClientAddr) -> Response {
    tracing::debug!(%client, "Log level status via /log_level endpoint");
    Json(log_level_response(&crate::log_reload::status())).into_response()
}

/// Restore the configured log level now, ending any temporary diagnostic level.
async fn log_level_restore_handler(
    State(state): State<AppState>,
    client: ClientAddr,
    Query(params): Query<LogLevelUpdateParams>,
) -> Response {
    info!(%client, sync_cluster = params.sync_cluster, "Restore log level via DELETE /log_level");
    let status = match crate::log_reload::restore_persistent_level() {
        Ok(status) => status,
        Err(error) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "status": "error", "message": error })),
            )
                .into_response();
        }
    };
    let mut body = log_level_response(&status);
    if params.sync_cluster {
        let payload = LogLevelUpdatePayload {
            level: Some(None),
            revert_after_secs: None,
        };
        let peers = fanout_log_level_to_peers(&state, &payload).await;
        if let Some(obj) = body.as_object_mut() {
            obj.insert("peers".into(), serde_json::Value::Array(peers));
        }
    }
    Json(body).into_response()
}

/// Change the log level at runtime. This node only, unless `sync_cluster=true`
/// fans the same change out to every configured cluster peer (each node owns
/// its own log filter).
async fn log_level_update_handler(
    State(state): State<AppState>,
    client: ClientAddr,
    Query(params): Query<LogLevelUpdateParams>,
    body: Option<Json<serde_json::Value>>,
) -> Response {
    info!(%client, sync_cluster = params.sync_cluster, "Update log level via /log_level endpoint");
    let payload: LogLevelUpdatePayload = match body {
        Some(Json(body)) => match serde_json::from_value(body) {
            Ok(payload) => payload,
            Err(error) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(serde_json::json!({ "status": "invalid", "message": error.to_string() })),
                )
                    .into_response();
            }
        },
        None => LogLevelUpdatePayload::default(),
    };
    let change = match plan_level_change(payload.clone()) {
        Ok(change) => change,
        Err(error) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({ "status": "invalid", "message": error })),
            )
                .into_response();
        }
    };

    let result = match change {
        LevelChange::Temporary(level, revert_after) => {
            crate::log_reload::apply_temporary_log_level(&level, revert_after)
        }
        LevelChange::Persistent(level) => {
            crate::log_reload::apply_log_level(&level).map(|()| crate::log_reload::status())
        }
        LevelChange::Restore => crate::log_reload::restore_persistent_level(),
        LevelChange::Retime(revert_after) => {
            crate::log_reload::retime_level_in_force(revert_after)
        }
    };
    let status = match result {
        Ok(status) => status,
        Err(error) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "status": "error", "message": error })),
            )
                .into_response();
        }
    };

    let mut body = log_level_response(&status);
    if params.sync_cluster {
        let peers = fanout_log_level_to_peers(&state, &payload).await;
        if let Some(obj) = body.as_object_mut() {
            obj.insert("peers".into(), serde_json::Value::Array(peers));
        }
    }
    Json(body).into_response()
}

/// PUT the same change to every configured cluster peer and report each.
async fn fanout_log_level_to_peers(
    state: &AppState,
    payload: &LogLevelUpdatePayload,
) -> Vec<serde_json::Value> {
    let Some(cluster) = state.config().cluster.as_ref() else {
        return Vec::new();
    };
    let ami_path = state
        .config()
        .proxy
        .ami_path
        .clone()
        .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());
    // Preserve the omitted vs explicit-null distinction for `level`.
    let mut peer_map = serde_json::Map::new();
    if let Some(ref level_opt) = payload.level {
        peer_map.insert(
            "level".into(),
            match level_opt {
                Some(s) => serde_json::Value::String(s.clone()),
                None => serde_json::Value::Null,
            },
        );
    }
    if let Some(secs) = payload.revert_after_secs {
        peer_map.insert("revert_after_secs".into(), serde_json::Value::from(secs));
    }
    let peer_payload = serde_json::Value::Object(peer_map);
    let opts = crate::http_util::HttpFetchOptions::new()
        .with_timeout(std::time::Duration::from_secs(30));
    let mut results = Vec::new();
    for peer in &cluster.peers {
        let label = format!("{}:{}", peer.addr, peer.ami_port);
        let url = format!("http://{}:{}{}/log_level", peer.addr, peer.ami_port, ami_path);
        let req = state.http_client().put(&url).json(&peer_payload);
        let entry = match crate::http_util::execute_request(req, &opts.headers, opts.timeout).await
        {
            Ok(resp) if resp.status().is_success() => {
                let applied = resp.json::<serde_json::Value>().await.ok();
                serde_json::json!({ "peer": label, "status": "ok", "applied": applied })
            }
            Ok(resp) => serde_json::json!({
                "peer": label, "status": "error", "code": resp.status().as_u16(),
            }),
            Err(error) => serde_json::json!({
                "peer": label, "status": "error", "error": error.to_string(),
            }),
        };
        results.push(entry);
    }
    results
}

/// Hot-reload live proxy and top-level platform settings (`trust_forward_headers`,
/// `log_level`, RTP/SIP contact/codecs/timers/emergency/rwi_webhook) from the
/// on-disk configuration without restarting listeners. Fail-closed on parse or
/// validation errors.
/// Copy the requested per-section endpoints' contract onto unified-pipeline
/// results: `status = "ok"` rides inside the details object exactly as the
/// pre-pipeline handlers emitted it.
fn set_section_ok(mut details: serde_json::Value) -> serde_json::Value {
    if let Some(obj) = details.as_object_mut() {
        obj.insert("status".into(), serde_json::Value::String("ok".into()));
    }
    details
}

/// Run exactly one unified-pipeline section and return its details (compat
/// wrapper for the per-section `/reload/*` endpoints).
async fn run_single_section(
    state: &AppState,
    id: &str,
) -> Result<serde_json::Value, String> {
    let mut results = crate::reload::reload_sections(state, &[id.to_string()]).await;
    match results.pop() {
        Some(result) => result.outcome,
        None => Err(format!("unknown reload section {id}")),
    }
}

/// `GET /ami/v1/reload` — the reloadable sections this node offers (core
/// config-file sections first, then addon export-reload handlers), each with
/// its effect class, so operators can discover the pipeline without docs.
async fn reload_sections_list_handler(State(state): State<AppState>) -> Response {
    let registry = crate::reload::ReloadRegistry::core();
    let mut sections: Vec<serde_json::Value> = registry
        .sections()
        .iter()
        .map(|s| {
            serde_json::json!({
                "id": s.id,
                "display_name": s.display_name,
                "class": s.class.as_str(),
            })
        })
        .collect();
    for (id, display_name) in state.addon_registry.export_reload.list() {
        sections.push(serde_json::json!({
            "id": id,
            "display_name": display_name,
            "class": "hot",
        }));
    }
    Json(serde_json::json!({
        "status": "ok",
        "sections": sections,
    }))
    .into_response()
}

/// Body of `POST /ami/v1/reload`. Unknown fields are rejected so a typo like
/// `"section"` cannot silently mean "reload everything".
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReloadPipelineBody {
    /// Sections to reload; empty or omitted = every known section
    /// (core + addon). Addon ids (queue/ivr/cc/…) resolve through the
    /// export-reload registry.
    #[serde(default)]
    sections: Vec<String>,
    #[serde(default)]
    sync_cluster: bool,
}

/// `POST /ami/v1/reload` — the unified config-reload pipeline: run the
/// selected sections (validate → swap → notify → detail) and report one
/// outcome per section. An empty body reloads every known section. With
/// `sync_cluster=true` (commerce builds) the same section set is applied to
/// every configured cluster peer via `/cluster/reload_sync`.
///
/// Fail-closed per section: a section that fails validation reports
/// `"status": "error"` with its message and leaves the running config for
/// that section untouched; other sections still apply (overall status
/// `partial`). `/reload/app` remains the listener/pool-level rebuild path.
async fn reload_pipeline_handler(
    State(state): State<AppState>,
    client_ip: ClientAddr,
    Query(params): Query<ReloadAddonParams>,
    body: Option<Json<serde_json::Value>>,
) -> Response {
    let body: ReloadPipelineBody = match body {
        Some(Json(body)) => match serde_json::from_value(body) {
            Ok(body) => body,
            Err(error) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(serde_json::json!({ "status": "invalid", "message": error.to_string() })),
                )
                    .into_response();
            }
        },
        None => ReloadPipelineBody::default(),
    };
    let sync_cluster = params.sync_cluster || body.sync_cluster;
    info!(
        %client_ip,
        sections = ?body.sections,
        sync_cluster,
        "Reload config sections via /reload endpoint"
    );

    let results = if body.sections.is_empty() {
        crate::reload::reload_all_sections(&state).await
    } else {
        crate::reload::reload_sections(&state, &body.sections).await
    };
    let overall = crate::reload::overall_status(&results);
    let sections_json: Vec<serde_json::Value> =
        results.iter().map(|result| result.to_json()).collect();

    let mut body = serde_json::json!({
        "status": overall,
        "sections": sections_json,
    });

    #[cfg(feature = "commerce")]
    if sync_cluster {
        let payload = PingReloadPayload {
            trunks: false,
            routes: false,
            addons: Vec::new(),
            sections: body
                .get("sections")
                .and_then(|s| s.as_array())
                .map(|array| {
                    array
                        .iter()
                        .filter_map(|s| s.get("id").and_then(|id| id.as_str()).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        };
        let peers = fanout_reload_to_peers(&state, &payload).await;
        if let Some(obj) = body.as_object_mut() {
            obj.insert("synced".into(), serde_json::Value::Bool(true));
            obj.insert(
                "peers".into(),
                serde_json::to_value(&peers).unwrap_or(serde_json::json!([])),
            );
        }
    }

    #[cfg(not(feature = "commerce"))]
    if sync_cluster {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("synced".into(), serde_json::Value::Bool(false));
            obj.insert("peers".into(), serde_json::json!([]));
            obj.insert(
                "note".into(),
                serde_json::Value::String(
                    "cluster sync requires the 'commerce' feature".to_string(),
                ),
            );
        }
    }

    Json(body).into_response()
}

async fn reload_proxy_handler(State(state): State<AppState>, client_ip: ClientAddr) -> Response {
    info!(%client_ip, "Reload proxy/platform config via /reload/proxy endpoint");
    let Some(path) = state.config_path.clone() else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "status": "invalid",
                "message": "no configuration file path configured",
            })),
        )
            .into_response();
    };

    match state.reload_proxy_config(&path).await {
        Ok(message) => Json(serde_json::json!({
            "status": "ok",
            "message": message,
            "trust_forward_headers": crate::handler::middleware::clientaddr::forwarded_headers_trusted(),
            "log_level": crate::log_reload::status(),
        }))
        .into_response(),
        Err(error) => {
            warn!(%client_ip, error = %error, "Proxy config reload failed");
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({
                    "status": "invalid",
                    "message": error.to_string(),
                })),
            )
                .into_response()
        }
    }
}

/// Hot-reload `[recording]` settings (path, scopes, S3/HTTP upload targets,
/// retry worker parameters) from the on-disk configuration without restarting.
/// Fail-closed if an enabled upload target cannot be constructed.
async fn reload_recording_handler(State(state): State<AppState>, client_ip: ClientAddr) -> Response {
    info!(%client_ip, "Reload recording settings via /reload/recording endpoint");
    let Some(path) = state.config_path.clone() else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "status": "invalid",
                "message": "no configuration file path configured",
            })),
        )
            .into_response();
    };

    match state.reload_recording_config(&path).await {
        Ok(message) => Json(serde_json::json!({
            "status": "ok",
            "message": message,
            "recorder_path": state.recorder_path(),
        }))
        .into_response(),
        Err(error) => {
            warn!(%client_ip, error = %error, "Recording settings reload failed");
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({
                    "status": "invalid",
                    "message": error.to_string(),
                })),
            )
                .into_response()
        }
    }
}

async fn reload_routes_handler(
    State(state): State<AppState>,
    client_ip: ClientAddr,
    Query(params): Query<ReloadAddonParams>,
) -> Response {
    info!(
        %client_ip,
        sync_cluster = params.sync_cluster,
        "Reload routing rules via /reload/routes endpoint"
    );

    match run_single_section(&state, "routes").await {
        Ok(details) => {
            finish_trunk_route_reload(&state, set_section_ok(details), params.sync_cluster, false, true)
                .await
        }
        Err(message) => {
            warn!(%client_ip, error = %message, "Route reload failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "status": "error",
                    "message": message,
                })),
            )
                .into_response()
        }
    }
}

async fn reload_acl_handler(State(state): State<AppState>, client_ip: ClientAddr) -> Response {
    info!(%client_ip, "Reload ACL rules via /reload/acl endpoint");

    match run_single_section(&state, "acl").await {
        Ok(details) => Json(set_section_ok(details)).into_response(),
        Err(message) => {
            warn!(%client_ip, error = %message, "ACL reload failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "status": "error",
                    "message": message,
                })),
            )
                .into_response()
        }
    }
}

/// Apply `[console.acl]` from the on-disk configuration to the running
/// console (first-account bootstrap + registration source restrictions).
/// Delegates to the unified pipeline's `console_acl` section — the config
/// file is re-parsed in full first: a malformed file aborts the reload with
/// 422 and leaves the running ACL untouched (fail-closed).
#[cfg(feature = "console")]
async fn reload_console_acl_handler(
    State(state): State<AppState>,
    client_ip: ClientAddr,
) -> Response {
    info!(%client_ip, "Reload console ACL via /reload/console_acl endpoint");
    match run_single_section(&state, "console_acl").await {
        Ok(details) => Json(set_section_ok(details)).into_response(),
        Err(message) => {
            warn!(%client_ip, error = %message, "console ACL reload failed");
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({
                    "status": "invalid",
                    "message": message,
                })),
            )
                .into_response()
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct ReloadAppParams {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    check_only: bool,
    #[serde(default)]
    dry_run: bool,
}

async fn reload_app_handler(
    State(state): State<AppState>,
    client_ip: ClientAddr,
    Query(params): Query<ReloadAppParams>,
) -> Response {
    let requested_mode = params.mode.as_deref();
    let check_only = params.check_only
        || params.dry_run
        || matches!(requested_mode, Some(mode) if mode.eq_ignore_ascii_case("check") || mode.eq_ignore_ascii_case("validate"));

    info!(%client_ip, check_only, "Reload application via /reload/app endpoint");

    let Some(config_path) = state.config_path.clone() else {
        warn!(%client_ip, "Reload rejected: configuration path unknown");
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "status": "error",
                "message": "Application was started without a configuration file path; reload is unavailable.",
            })),
        )
            .into_response();
    };

    let proposed = match crate::config::Config::load_async(&config_path).await {
        Ok(cfg) => cfg,
        Err(err) => {
            warn!(%client_ip, path = %config_path, error = %err, "Configuration reload failed during parsing");
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({
                    "status": "invalid",
                    "errors": [{
                        "field": "config",
                        "message": format!("Failed to load configuration: {}", err),
                    }],
                })),
            )
                .into_response();
        }
    };

    if let Err(preflight_error) = preflight::validate_reload(&state, &proposed).await {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "status": "invalid",
                "errors": preflight_error.issues,
            })),
        )
            .into_response();
    }

    if check_only {
        return Json(serde_json::json!({
            "status": "ok",
            "mode": "check",
            "message": "Configuration validated. Services not restarted.",
        }))
        .into_response();
    }

    state.reload_requested.store(true, Ordering::Relaxed);
    let cancel_token = state.token().clone();
    crate::utils::spawn(async move {
        sleep(Duration::from_millis(200)).await;
        cancel_token.cancel();
    });

    Json(serde_json::json!({
        "status": "ok",
        "message": "Configuration validated. Restarting services with updated configuration.",
    }))
    .into_response()
}

/// Query/body params for the addon-scoped reload endpoints
/// (`/reload/queues`, `/reload/ivr`).
#[derive(Debug, Default, Deserialize)]
pub struct ReloadAddonParams {
    /// When true, after the local export+reload the request is fanned out to
    /// every configured cluster peer via `POST /ami/v1/cluster/reload_sync`.
    /// Defaults to `false` (local-only). Requires the `commerce` feature;
    /// otherwise it is ignored with a note in the response.
    #[serde(default)]
    pub sync_cluster: bool,
}

/// Reload call queues (export DB -> TOML -> in-memory) on this node and,
/// optionally, on every cluster peer.
///
/// Reuses the `"queue"` export-reload handler registered by the Queue addon.
/// Addon CRUD is unchanged — callers continue to use the existing
/// `/api/queues/*` console endpoints to edit queues, then hit this endpoint
/// to publish the changes.
pub async fn reload_queues_handler(
    State(state): State<AppState>,
    client_ip: ClientAddr,
    Query(params): Query<ReloadAddonParams>,
) -> Response {
    info!(
        %client_ip,
        sync_cluster = params.sync_cluster,
        "Reload queues via /reload/queues endpoint"
    );
    let result = reload_addons_with_sync(&state, &["queue"], params.sync_cluster).await;
    Json(result).into_response()
}

/// Reload IVR projects (build TOML -> reload routes) on this node and,
/// optionally, on every cluster peer.
///
/// Reuses the `"ivr"` export-reload handler registered by the IVR Editor
/// addon. When the `addon-ivr-editor` feature is disabled, the local handler
/// is absent and the response reports "Handler not found".
pub async fn reload_ivr_handler(
    State(state): State<AppState>,
    client_ip: ClientAddr,
    Query(params): Query<ReloadAddonParams>,
) -> Response {
    info!(
        %client_ip,
        sync_cluster = params.sync_cluster,
        "Reload IVR via /reload/ivr endpoint"
    );
    let result = reload_addons_with_sync(&state, &["ivr"], params.sync_cluster).await;
    Json(result).into_response()
}

#[derive(Deserialize)]
struct FrequencyLimitQuery {
    policy_id: Option<String>,
    scope: Option<String>,
    scope_value: Option<String>,
    limit_type: Option<String>,
}

#[derive(Deserialize)]
struct BanReleaseQuery {
    ip: String,
}

async fn list_bans(State(state): State<AppState>) -> Response {
    let Some(bans) = state.sip_server().inner.bans.as_ref() else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(serde_json::json!({
                "status": "unavailable",
                "reason": "ban_store_not_configured",
            })),
        )
            .into_response();
    };

    match bans.list_active().await {
        Ok(records) => Json(records).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "status": "error",
                "message": err.to_string(),
            })),
        )
            .into_response(),
    }
}

async fn release_ban(
    State(state): State<AppState>,
    Query(params): Query<BanReleaseQuery>,
) -> Response {
    let Some(bans) = state.sip_server().inner.bans.as_ref() else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(serde_json::json!({
                "status": "unavailable",
                "reason": "ban_store_not_configured",
            })),
        )
            .into_response();
    };

    match bans.release(&params.ip, "api").await {
        Ok(released) => Json(serde_json::json!({
            "status": "ok",
            "released": released,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "status": "error",
                "message": err.to_string(),
            })),
        )
            .into_response(),
    }
}

async fn list_frequency_limits(
    State(state): State<AppState>,
    Query(params): Query<FrequencyLimitQuery>,
) -> Response {
    let Some(limiter) = state.sip_server().inner.frequency_limiter.as_ref() else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(serde_json::json!({
                "status": "unavailable",
                "reason": "frequency_limiter_not_configured",
            })),
        )
            .into_response();
    };

    match limiter
        .list_limits(
            params.policy_id,
            params.scope,
            params.scope_value,
            params.limit_type,
        )
        .await
    {
        Ok(limits) => Json(limits).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "status": "error",
                "message": err.to_string(),
            })),
        )
            .into_response(),
    }
}

async fn clear_frequency_limits(
    State(state): State<AppState>,
    Query(params): Query<FrequencyLimitQuery>,
) -> Response {
    let Some(limiter) = state.sip_server().inner.frequency_limiter.as_ref() else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(serde_json::json!({
                "status": "unavailable",
                "reason": "frequency_limiter_not_configured",
            })),
        )
            .into_response();
    };

    match limiter
        .clear_limits(
            params.policy_id,
            params.scope,
            params.scope_value,
            params.limit_type,
        )
        .await
    {
        Ok(deleted_count) => Json(serde_json::json!({
            "status": "ok",
            "deleted_count": deleted_count,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "status": "error",
                "message": err.to_string(),
            })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct SipFlowQueryParams {
    #[serde(default)]
    start: Option<String>,
    #[serde(default)]
    end: Option<String>,
    /// Set to `0`/`false` to skip the pre-query flush (stale-but-fast reads).
    #[serde(default)]
    flush: Option<String>,
}

impl SipFlowQueryParams {
    fn flush_enabled(&self) -> bool {
        !matches!(self.flush.as_deref(), Some("0") | Some("false"))
    }
}

async fn query_sipflow_flow(
    State(state): State<AppState>,
    Path(call_id): Path<String>,
    Query(params): Query<SipFlowQueryParams>,
) -> Response {
    use crate::models::call_record::{Column as CallRecordColumn, Entity as CallRecordEntity};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let sip_server = state.sip_server();

    let sipflow = match &sip_server.inner.sip_flow {
        Some(flow) => flow,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "SipFlow not enabled"
                })),
            )
                .into_response();
        }
    };

    let backend = match sipflow.backend() {
        Some(backend) => backend,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "SipFlow backend not configured"
                })),
            )
                .into_response();
        }
    };

    // Parse time range
    let flush_enabled = params.flush_enabled();
    let now = chrono::Local::now();
    let mut start_time = params.start.and_then(|s| parse_datetime(&s));
    let mut end_time = params.end.and_then(|s| parse_datetime(&s));

    // Try to get time range from call record if not provided
    if (start_time.is_none() || end_time.is_none())
        && let Ok(Some(record)) = CallRecordEntity::find()
            .filter(CallRecordColumn::CallId.eq(&call_id))
            .one(state.db())
            .await
    {
        if start_time.is_none() {
            start_time = Some(
                record.started_at.with_timezone(&chrono::Local) - chrono::Duration::minutes(10),
            );
        }
        if end_time.is_none() {
            end_time = Some(
                record
                    .ended_at
                    .unwrap_or(record.started_at)
                    .with_timezone(&chrono::Local)
                    + chrono::Duration::hours(1),
            );
        }
    }

    let start_time = start_time.unwrap_or_else(|| now - chrono::Duration::hours(1));
    let end_time = end_time.unwrap_or(now);

    // A query issued right after a call ends must see the tail messages
    // still in the write pipeline: flush first (bounded), then query.
    if flush_enabled {
        crate::callrecord::sipflow::flush_with_deadline(sipflow).await;
    }

    match backend.query_flow(&call_id, start_time, end_time).await {
        Ok(items) => {
            if items.is_empty() {
                return (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({
                        "error": "Call flow not found"
                    })),
                )
                    .into_response();
            }

            let json_items: Vec<serde_json::Value> = items
                .iter()
                .map(|item| {
                    serde_json::json!({
                        "seq": item.seq,
                        "timestamp": item.timestamp,
                        "msg_type": format!("{:?}", item.msg_type),
                        "src_addr": item.src_addr,
                        "dst_addr": item.dst_addr,
                        "raw_message": String::from_utf8_lossy(&item.payload),
                    })
                })
                .collect();

            Json(serde_json::json!({
                "status": "success",
                "call_id": call_id,
                "start_time": start_time.to_rfc3339(),
                "end_time": end_time.to_rfc3339(),
                "flow": json_items
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("Failed to query flow: {}", e)
            })),
        )
            .into_response(),
    }
}

async fn query_sipflow_media(
    State(state): State<AppState>,
    Path(call_id): Path<String>,
    Query(params): Query<SipFlowQueryParams>,
) -> Response {
    use crate::models::call_record::{Column as CallRecordColumn, Entity as CallRecordEntity};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let sip_server = state.sip_server();

    let sipflow = match &sip_server.inner.sip_flow {
        Some(flow) => flow,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "SipFlow not enabled"
                })),
            )
                .into_response();
        }
    };

    let backend = match sipflow.backend() {
        Some(backend) => backend,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "SipFlow backend not configured"
                })),
            )
                .into_response();
        }
    };

    let now = chrono::Local::now();
    let mut start_time = params.start.and_then(|s| parse_datetime(&s));
    let mut end_time = params.end.and_then(|s| parse_datetime(&s));

    // Try to get time range from call record if not provided
    if (start_time.is_none() || end_time.is_none())
        && let Ok(Some(record)) = CallRecordEntity::find()
            .filter(CallRecordColumn::CallId.eq(&call_id))
            .one(state.db())
            .await
    {
        if start_time.is_none() {
            start_time = Some(
                record.started_at.with_timezone(&chrono::Local) - chrono::Duration::minutes(10),
            );
        }
        if end_time.is_none() {
            end_time = Some(
                record
                    .ended_at
                    .unwrap_or(record.started_at)
                    .with_timezone(&chrono::Local)
                    + chrono::Duration::hours(1),
            );
        }
    }

    let start_time = start_time.unwrap_or_else(|| now - chrono::Duration::hours(1));
    let end_time = end_time.unwrap_or(now);

    match backend.query_media(&call_id, start_time, end_time).await {
        Ok(data) => {
            if data.is_empty() {
                return (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({
                        "error": "Call media not found"
                    })),
                )
                    .into_response();
            }

            use axum::http::header;

            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "audio/wav")
                .header(
                    header::CONTENT_DISPOSITION,
                    format!(
                        "attachment; filename=\"{}.wav\"",
                        crate::utils::sanitize_header_value(&call_id)
                    ),
                )
                .body(axum::body::Body::from(data))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("Failed to query media: {}", e)
            })),
        )
            .into_response(),
    }
}

fn parse_datetime(s: &str) -> Option<chrono::DateTime<chrono::Local>> {
    // Try ISO 8601 format
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&chrono::Local));
    }

    // Try Unix timestamp
    if let Ok(ts) = s.parse::<i64>()
        && let Some(dt) = chrono::Local.timestamp_opt(ts, 0).single()
    {
        return Some(dt);
    }

    None
}

// ── Active-call query endpoint ───────────────────────────────────────────────

/// Query parameters for `GET {ami_path}/calls`.
#[cfg(feature = "commerce")]
#[derive(Debug, Clone, Deserialize)]
struct CallsQuery {
    /// Exact match against the proxy session id or a dialog Call-ID alias.
    call_id: Option<String>,
    /// Case-insensitive substring match on the caller (number or URI).
    caller: Option<String>,
    /// Case-insensitive substring match on the callee (number or URI).
    callee: Option<String>,
    /// Max entries returned. Default 50, clamped to 1..=500.
    limit: Option<usize>,
    /// When false, only this node answers. Set internally when fanning out to
    /// peers so a query never cascades cluster-wide more than once.
    #[serde(default)]
    remote: Option<bool>,
}

#[cfg(feature = "commerce")]
/// Default cap applied when `limit` is absent.
const CALLS_QUERY_DEFAULT_LIMIT: usize = 50;
#[cfg(feature = "commerce")]
/// Hard cap for `limit` — protects both the local scan and peer fan-out.
const CALLS_QUERY_MAX_LIMIT: usize = 500;

/// `GET {ami_path}/calls?call_id=&caller=&callee=&limit=&remote=`
///
/// Lists active calls matching the given filters with per-entry summary
/// fields. When `remote` is true (default) and `[cluster] peers` are
/// configured, the query is fanned out to every peer's `/calls` endpoint
/// (with `remote=false`) and results are merged, deduplicated by session id,
/// newest first.
///
/// Peer failures are reported in `errors` and never fail the whole query.
#[cfg(feature = "commerce")]
async fn calls_query_handler(
    State(state): State<AppState>,
    Query(query): Query<CallsQuery>,
) -> Response {
    let started = std::time::Instant::now();
    let limit = query
        .limit
        .unwrap_or(CALLS_QUERY_DEFAULT_LIMIT)
        .clamp(1, CALLS_QUERY_MAX_LIMIT);
    let registry = state.sip_server().inner.active_call_registry.clone();

    // A dialog Call-ID alias resolves to the owning proxy session id.
    let mut alias_session_ids: Vec<String> = Vec::new();
    if let Some(cid) = query.call_id.as_deref()
        && let Some(handle) = registry.get_handle_by_call_id(cid)
    {
        alias_session_ids.push(handle.session_id().to_string());
    }

    let mut entries: Vec<serde_json::Value> = registry
        .list_recent(usize::MAX)
        .iter()
        .filter(|e| calls_query_entry_matches(e, &query, &alias_session_ids))
        .map(|e| calls_query_entry_json(e, "local"))
        .collect();

    let mut errors: Vec<String> = Vec::new();
    let peers: Vec<crate::config::ClusterPeer> = if query.remote.unwrap_or(true) {
        state
            .config()
            .cluster
            .as_ref()
            .map(|c| c.peers.clone())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    if !peers.is_empty() {
        let local_ips = crate::utils::local_ips();
        let ami_path = state
            .config()
            .proxy
            .ami_path
            .clone()
            .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());
        let qs = calls_query_peer_query_string(&query);
        let client = state.http_client.clone();

        let mut handles = Vec::new();
        for peer in &peers {
            // Skip self (configs may list every member including this node).
            if local_ips.contains(&peer.addr) {
                continue;
            }
            let node = format!("{}:{}", peer.addr, peer.sip_port);
            let url = format!(
                "{}/calls?{}",
                crate::proxy::cluster_forward::peer_ami_base(peer, &ami_path),
                qs
            );
            let client = client.clone();
            handles.push((
                node,
                tokio::spawn(async move {
                    crate::proxy::cluster_forward::forward_json(
                        &client,
                        &url,
                        reqwest::Method::GET,
                        None,
                    )
                    .await
                }),
            ));
        }

        for (node, handle) in handles {
            match handle.await {
                Ok(Some((status, body))) if status.is_success() => {
                    match body.get("data").and_then(|d| d.as_array()).cloned() {
                        Some(items) => {
                            for mut item in items {
                                item["node"] = serde_json::Value::String(node.clone());
                                entries.push(item);
                            }
                        }
                        None => errors.push(format!("{}: malformed response", node)),
                    }
                }
                Ok(Some((status, _))) => errors.push(format!("{}: HTTP {}", node, status)),
                Ok(None) => errors.push(format!("{}: unreachable or timed out", node)),
                Err(e) => errors.push(format!("{}: {}", node, e)),
            }
        }
    }

    calls_query_finalize(&mut entries, limit);

    Json(serde_json::json!({
        "success": true,
        "total": entries.len(),
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "data": entries,
        "errors": errors,
    }))
    .into_response()
}

/// Filter predicate: exact `call_id` (session id or dialog alias), plus
/// case-insensitive substring matches on caller/callee.
#[cfg(feature = "commerce")]
fn calls_query_entry_matches(
    entry: &crate::proxy::active_call_registry::ActiveProxyCallEntry,
    query: &CallsQuery,
    alias_session_ids: &[String],
) -> bool {
    if let Some(cid) = query.call_id.as_deref()
        && entry.session_id != cid
        && !alias_session_ids.iter().any(|a| a == &entry.session_id)
    {
        return false;
    }
    if let Some(want) = query.caller.as_deref()
        && !calls_query_contains_ci(entry.caller.as_deref(), want)
    {
        return false;
    }
    if let Some(want) = query.callee.as_deref()
        && !calls_query_contains_ci(entry.callee.as_deref(), want)
    {
        return false;
    }
    true
}

#[cfg(feature = "commerce")]
fn calls_query_contains_ci(field: Option<&str>, needle: &str) -> bool {
    field.is_some_and(|v| v.to_lowercase().contains(&needle.to_lowercase()))
}

#[cfg(feature = "commerce")]
fn calls_query_entry_json(
    entry: &crate::proxy::active_call_registry::ActiveProxyCallEntry,
    node: &str,
) -> serde_json::Value {
    let mut v = serde_json::to_value(entry).unwrap_or_default();
    v["node"] = serde_json::Value::String(node.to_string());
    v
}

/// Query string sent to peers: same filters with `remote=false` so a query
/// never cascades through the cluster more than once.
#[cfg(feature = "commerce")]
fn calls_query_peer_query_string(query: &CallsQuery) -> String {
    fn encode_pair(k: &str, v: &str) -> String {
        serde_urlencoded::to_string([(k, v)]).unwrap_or_default()
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(v) = &query.call_id {
        parts.push(encode_pair("call_id", v));
    }
    if let Some(v) = &query.caller {
        parts.push(encode_pair("caller", v));
    }
    if let Some(v) = &query.callee {
        parts.push(encode_pair("callee", v));
    }
    if let Some(v) = query.limit {
        parts.push(format!("limit={v}"));
    }
    parts.push("remote=false".to_string());
    parts.join("&")
}

/// Merge step shared by the local result set and peer payloads: dedupe by
/// session id (first wins — local entries are inserted before peer ones),
/// sort newest first, cap at `limit`.
#[cfg(feature = "commerce")]
fn calls_query_finalize(entries: &mut Vec<serde_json::Value>, limit: usize) {
    let mut seen = std::collections::HashSet::new();
    entries.retain(|e| {
        e.get("session_id")
            .and_then(|s| s.as_str())
            .map(|s| seen.insert(s.to_string()))
            .unwrap_or(true)
    });
    entries.sort_by(|a, b| {
        let ka = a.get("started_at").and_then(|v| v.as_str()).unwrap_or("");
        let kb = b.get("started_at").and_then(|v| v.as_str()).unwrap_or("");
        kb.cmp(ka)
    });
    entries.truncate(limit);
}

// ── Cluster endpoints ─────────────────────────────────────────────────────────

/// Shared payload type used by both the SSE reload (console) and sync (AMI) endpoints.
#[cfg(feature = "commerce")]
#[derive(Debug, Clone, serde::Serialize)]
pub struct PingReloadPayload {
    #[serde(default)]
    pub trunks: bool,
    #[serde(default)]
    pub routes: bool,
    #[serde(default)]
    pub addons: Vec<String>,
    /// Unified-pipeline section ids (`POST /ami/v1/reload` fan-out). Peers
    /// running the unified pipeline apply them via `reload_sections`; peers
    /// on older builds ignore the field (their deserializer skips unknown
    /// keys), which keeps rolling upgrades safe.
    #[serde(default)]
    pub sections: Vec<String>,
}

#[cfg(feature = "commerce")]
impl<'de> serde::Deserialize<'de> for PingReloadPayload {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{self, MapAccess, Visitor};

        struct PayloadVisitor;

        impl<'de> Visitor<'de> for PayloadVisitor {
            type Value = PingReloadPayload;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a query string with trunks and addons")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut trunks = false;
                let mut routes = false;
                let mut addons: Vec<String> = Vec::new();
                let mut sections: Vec<String> = Vec::new();

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "trunks" => {
                            let v = map.next_value_seed(TrunksSeed)?;
                            trunks = v;
                        }
                        "routes" => {
                            let v = map.next_value_seed(TrunksSeed)?;
                            routes = v;
                        }
                        "addons" => {
                            let v = map.next_value_seed(AddonsSeed)?;
                            addons.extend(v);
                        }
                        "sections" => {
                            let v = map.next_value_seed(AddonsSeed)?;
                            sections.extend(v);
                        }
                        _ => {
                            let _ = map.next_value::<de::IgnoredAny>()?;
                        }
                    }
                }

                Ok(PingReloadPayload {
                    trunks,
                    routes,
                    addons,
                    sections,
                })
            }
        }

        d.deserialize_map(PayloadVisitor)
    }
}

/// Seed that accepts a boolean or string for the `trunks` field.
#[cfg(feature = "commerce")]
struct TrunksSeed;

#[cfg(feature = "commerce")]
impl<'de> serde::de::DeserializeSeed<'de> for TrunksSeed {
    type Value = bool;

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        struct TrunksVisitor;
        impl<'de> serde::de::Visitor<'de> for TrunksVisitor {
            type Value = bool;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a boolean or 'true'/'false' string")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(v)
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(v == "true" || v == "1")
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(v == "true" || v == "1")
            }
        }
        d.deserialize_any(TrunksVisitor)
    }
}

/// Seed that produces a Vec<String> from either a single string or a sequence.
#[cfg(feature = "commerce")]
struct AddonsSeed;

#[cfg(feature = "commerce")]
impl<'de> serde::de::DeserializeSeed<'de> for AddonsSeed {
    type Value = Vec<String>;

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        struct AddonsVisitor;

        impl<'de> serde::de::Visitor<'de> for AddonsVisitor {
            type Value = Vec<String>;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a string or sequence of strings")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(vec![v.to_string()])
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(vec![v])
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(s) = seq.next_element::<String>()? {
                    out.push(s);
                }
                Ok(out)
            }
        }

        d.deserialize_any(AddonsVisitor)
    }
}

/// Ping all configured cluster peers (simple JSON, no SSE needed).
#[cfg(feature = "commerce")]
async fn cluster_ping_handler(State(state): State<AppState>) -> Response {
    use std::time::Instant;

    let peers = state
        .config()
        .cluster
        .as_ref()
        .map(|c| c.peers.clone())
        .unwrap_or_default();

    if peers.is_empty() {
        return Json(serde_json::json!({
            "status": "ok",
            "peers": [],
            "message": "No cluster peers configured",
        }))
        .into_response();
    }

    let mut results: Vec<serde_json::Value> = Vec::new();

    let ami_path = state
        .config()
        .proxy
        .ami_path
        .clone()
        .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());

    for peer in &peers {
        let url = format!("http://{}:{}{}/health", peer.addr, peer.ami_port, ami_path);
        let start = Instant::now();
        let opts = crate::http_util::HttpFetchOptions::new()
            .with_timeout(std::time::Duration::from_secs(5));
        match crate::http_util::execute_request(
            state.http_client().get(&url),
            &opts.headers,
            opts.timeout,
        )
        .await
        {
            Ok(resp) => {
                let latency = start.elapsed().as_millis() as u64;
                let mut entry = serde_json::json!({
                    "peer": format!("{}:{}", peer.addr, peer.sip_port),
                    "ami_addr": format!("{}:{}", peer.addr, peer.ami_port),
                    "reachable": true,
                    "latency_ms": latency,
                });

                // Parse health response for version/uptime/calls info
                if let Ok(body) = resp.json::<serde_json::Value>().await {
                    if let Some(obj) = body.as_object() {
                        if let Some(version) = obj.get("version") {
                            entry["version"] = version.clone();
                        }
                        if let Some(uptime) = obj.get("uptime") {
                            entry["uptime"] = uptime.clone();
                        }
                        if let Some(total) = obj.get("total") {
                            entry["total_calls"] = total.clone();
                        }
                        if let Some(sip) = obj.get("sipserver") {
                            if let Some(calls) = sip.get("calls") {
                                entry["active_calls"] = calls.clone();
                            }
                        }
                    }
                }

                results.push(entry);
            }
            Err(e) => {
                results.push(serde_json::json!({
                    "peer": format!("{}:{}", peer.addr, peer.sip_port),
                    "ami_addr": format!("{}:{}", peer.addr, peer.ami_port),
                    "reachable": false,
                    "latency_ms": null,
                    "error": e.to_string(),
                }));
            }
        }
    }

    Json(serde_json::json!({
        "status": "ok",
        "peers": results,
    }))
    .into_response()
}

/// SSE-based reload that processes current node + all peers sequentially.
/// Called with GET and query params (trunks=true&addons=queue&addons=ivr).
/// Uses a channel to stream events from a background task.
#[cfg(feature = "commerce")]
async fn cluster_reload_config_handler(
    State(state): State<AppState>,
    Query(query): Query<PingReloadPayload>,
) -> Response {
    use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
    use futures::stream;
    use std::convert::Infallible;

    let payload = query;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<SseEvent, Infallible>>();

    crate::utils::spawn(async move {
        let send_event = |event_type: &'static str, data: serde_json::Value| {
            let tx = tx.clone();
            async move {
                let _ = tx.send(Ok(SseEvent::default()
                    .event(event_type)
                    .data(data.to_string())));
            }
        };

        // Process trunks on current node
        if payload.trunks {
            send_event(
                "progress",
                serde_json::json!({"type": "addon_start", "node": "current", "addon": "trunks"}),
            )
            .await;
            let result = reload_trunks_on_node(&state, "current").await;
            send_event("progress", serde_json::json!({"type": "addon_complete", "node": "current", "addon": "trunks", "result": result})).await;
        }

        // Process routes on current node
        if payload.routes {
            send_event(
                "progress",
                serde_json::json!({"type": "addon_start", "node": "current", "addon": "routes"}),
            )
            .await;
            let result = reload_routes_on_node(&state, "current").await;
            send_event("progress", serde_json::json!({"type": "addon_complete", "node": "current", "addon": "routes", "result": result})).await;
        }

        // Process addon-based handlers on current node
        for addon_id in &payload.addons {
            send_event(
                "progress",
                serde_json::json!({"type": "addon_start", "node": "current", "addon": addon_id}),
            )
            .await;
            let results = state
                .addon_registry
                .export_reload
                .invoke_selected(&[addon_id.clone()], &state)
                .await;
            let json_result = match results.into_iter().next() {
                Some((_, Ok(v))) => serde_json::json!({ "status": "ok", "details": v }),
                Some((_, Err(e))) => serde_json::json!({ "status": "error", "message": e }),
                None => serde_json::json!({ "status": "error", "message": "Handler not found" }),
            };
            send_event("progress", serde_json::json!({"type": "addon_complete", "node": "current", "addon": addon_id, "result": json_result})).await;
        }

        // Process peer nodes
        let peers = state
            .config()
            .cluster
            .as_ref()
            .map(|c| c.peers.clone())
            .unwrap_or_default();

        let ami_path = state
            .config()
            .proxy
            .ami_path
            .clone()
            .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());

        let mut peer_results_summary: Vec<serde_json::Value> = Vec::new();
        let mut any_error = false;

        for peer in &peers {
            let peer_label = format!("{}:{}", peer.addr, peer.ami_port);
            send_event(
                "progress",
                serde_json::json!({"type": "node_start", "node": &peer_label}),
            )
            .await;

            let url = format!(
                "http://{}:{}{}/cluster/reload_sync",
                peer.addr, peer.ami_port, ami_path
            );
            let opts = crate::http_util::HttpFetchOptions::new()
                .with_timeout(std::time::Duration::from_secs(120));

            let start = std::time::Instant::now();
            let req = state.http_client().post(&url).json(&payload);
            match crate::http_util::execute_request(req, &opts.headers, opts.timeout).await {
                Ok(resp) => {
                    let elapsed_ms = start.elapsed().as_millis() as u64;
                    match resp.json::<serde_json::Value>().await {
                        Ok(peer_results) => {
                            send_event("progress", serde_json::json!({"type": "node_complete", "node": &peer_label, "elapsed_ms": elapsed_ms, "result": peer_results})).await;
                            peer_results_summary.push(serde_json::json!({"node": &peer_label, "status": "ok", "elapsed_ms": elapsed_ms}));
                        }
                        Err(e) => {
                            send_event("progress", serde_json::json!({"type": "node_error", "node": &peer_label, "elapsed_ms": elapsed_ms, "error": format!("Invalid response: {}", e)})).await;
                            any_error = true;
                            peer_results_summary.push(serde_json::json!({"node": &peer_label, "status": "error", "elapsed_ms": elapsed_ms, "error": format!("Invalid response: {}", e)}));
                        }
                    }
                }
                Err(e) => {
                    let elapsed_ms = start.elapsed().as_millis() as u64;
                    send_event("progress", serde_json::json!({"type": "node_error", "node": &peer_label, "elapsed_ms": elapsed_ms, "error": format!("Connection failed: {}", e)})).await;
                    any_error = true;
                    peer_results_summary.push(serde_json::json!({"node": &peer_label, "status": "error", "elapsed_ms": elapsed_ms, "error": format!("Connection failed: {}", e)}));
                }
            }
        }

        let overall_status = if any_error { "error" } else { "ok" };
        send_event("complete", serde_json::json!({"type": "complete", "overall_status": overall_status, "peers": peer_results_summary})).await;
    });

    let stream = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|event| (event, rx))
    });
    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response()
}

/// Synchronous JSON reload endpoint for peer-to-peer communication.
/// Processes only the current node and returns JSON results.

/// Synchronous JSON reload endpoint for peer-to-peer communication.
/// Processes only the current node and returns JSON results.
#[cfg(feature = "commerce")]
async fn cluster_reload_sync_handler(
    State(state): State<AppState>,
    Json(payload): Json<PingReloadPayload>,
) -> Response {
    let mut results: Vec<serde_json::Value> = Vec::new();

    // Unified-pipeline sections (`POST /ami/v1/reload?sync_cluster=true`
    // fan-out): core + addon sections applied through one registry.
    if !payload.sections.is_empty() {
        for result in crate::reload::reload_sections(&state, &payload.sections).await {
            results.push(result.to_json());
        }
    }

    if payload.trunks {
        let r = reload_trunks_on_node(&state, "current").await;
        results.push(r);
    }

    if payload.routes {
        let r = reload_routes_on_node(&state, "current").await;
        results.push(r);
    }

    for addon_id in &payload.addons {
        let result = state
            .addon_registry
            .export_reload
            .invoke_selected(&[addon_id.clone()], &state)
            .await;
        let json_result = match result.into_iter().next() {
            Some((_, Ok(v))) => {
                serde_json::json!({ "addon": addon_id, "status": "ok", "details": v })
            }
            Some((_, Err(e))) => {
                serde_json::json!({ "addon": addon_id, "status": "error", "message": e })
            }
            None => {
                serde_json::json!({ "addon": addon_id, "status": "error", "message": "Handler not found" })
            }
        };
        results.push(json_result);
    }

    Json(serde_json::json!({ "status": "completed", "results": results })).into_response()
}

/// Runtime route evaluation on this node only — the receiving end of the
/// console diagnostics cluster comparison.
///
/// Peer calls land here via the AMI peer-IP trust list. The payload matches
/// the console `POST /diagnostics/routes/evaluate` body; the runtime
/// (in-memory) dataset is always used regardless of the `dataset` field.
#[cfg(all(feature = "commerce", feature = "console"))]
async fn cluster_evaluate_route_handler(
    State(state): State<AppState>,
    Json(payload): Json<crate::console::handlers::diagnostics::RouteEvaluationPayload>,
) -> Response {
    use crate::console::handlers::diagnostics::{RouteEvalError, evaluate_route_with_snapshots};

    let server = state.sip_server();
    let data_context = server.inner.data_context.clone();
    let default_host = server
        .inner
        .proxy_config
        .load_full()
        .realms
        .clone()
        .and_then(|realms| realms.into_iter().next())
        .unwrap_or_else(|| "localhost".to_string());

    let trunks = data_context.trunks_snapshot();
    let routes = data_context.routes_snapshot();

    match evaluate_route_with_snapshots(data_context, &default_host, &payload, trunks, routes).await
    {
        Ok(resp) => Json(resp).into_response(),
        Err(RouteEvalError::BadRequest(msg)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "message": msg })),
        )
            .into_response(),
        Err(RouteEvalError::Internal(msg)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "message": msg })),
        )
            .into_response(),
    }
}

// ── Shared helpers ────────────────────────────────────────────────────────────

#[cfg(feature = "commerce")]
async fn reload_trunks_on_node(state: &AppState, _node: &str) -> serde_json::Value {
    match run_single_section(state, "trunks").await {
        Ok(details) => serde_json::json!({
            "addon": "trunks",
            "status": "ok",
            "reloaded": details.get("trunks_reloaded").cloned().unwrap_or_default(),
        }),
        Err(message) => serde_json::json!({ "addon": "trunks", "status": "error", "message": message }),
    }
}

#[cfg(feature = "commerce")]
async fn reload_routes_on_node(state: &AppState, _node: &str) -> serde_json::Value {
    match run_single_section(state, "routes").await {
        Ok(details) => serde_json::json!({
            "addon": "routes",
            "status": "ok",
            "reloaded": details.get("routes_reloaded").cloned().unwrap_or_default(),
        }),
        Err(message) => serde_json::json!({ "addon": "routes", "status": "error", "message": message }),
    }
}

// ── Addon-scoped reload helpers (queues / IVR + optional cluster sync) ───────

/// Outcome of reloading a single cluster peer.
#[derive(Debug, Clone, Serialize)]
pub struct PeerReloadResult {
    /// `"{addr}:{ami_port}"` of the peer.
    pub node: String,
    /// `"ok"` or `"error"`.
    pub status: String,
    /// Round-trip latency in milliseconds.
    pub elapsed_ms: u64,
    /// Error message when `status == "error"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Fan out a reload request to every configured cluster peer.
///
/// Each peer receives `POST {ami_path}/cluster/reload_sync` with the supplied
/// payload (the same endpoint used by the console SSE cluster-reload flow).
/// Peers are processed sequentially with a 120s per-peer timeout.
///
/// Returns one [`PeerReloadResult`] per peer, in peer-config order. An empty
/// slice means no peers are configured.
#[cfg(feature = "commerce")]
pub async fn fanout_reload_to_peers(
    app: &AppState,
    payload: &PingReloadPayload,
) -> Vec<PeerReloadResult> {
    let peers = app
        .config()
        .cluster
        .as_ref()
        .map(|c| c.peers.clone())
        .unwrap_or_default();
    let ami_path = app
        .config()
        .proxy
        .ami_path
        .clone()
        .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());

    let mut results = Vec::with_capacity(peers.len());
    for peer in &peers {
        let node = format!("{}:{}", peer.addr, peer.ami_port);
        let url = format!(
            "http://{}:{}{}/cluster/reload_sync",
            peer.addr, peer.ami_port, ami_path
        );
        let opts = crate::http_util::HttpFetchOptions::new()
            .with_timeout(std::time::Duration::from_secs(120));
        let start = std::time::Instant::now();
        let req = app.http_client().post(&url).json(&payload);
        match crate::http_util::execute_request(req, &opts.headers, opts.timeout).await {
            Ok(resp) => {
                let elapsed_ms = start.elapsed().as_millis() as u64;
                match resp.json::<serde_json::Value>().await {
                    Ok(_body) => results.push(PeerReloadResult {
                        node,
                        status: "ok".into(),
                        elapsed_ms,
                        error: None,
                    }),
                    Err(e) => results.push(PeerReloadResult {
                        node,
                        status: "error".into(),
                        elapsed_ms,
                        error: Some(format!("Invalid response: {e}")),
                    }),
                }
            }
            Err(e) => {
                let elapsed_ms = start.elapsed().as_millis() as u64;
                results.push(PeerReloadResult {
                    node,
                    status: "error".into(),
                    elapsed_ms,
                    error: Some(format!("Connection failed: {e}")),
                });
            }
        }
    }
    results
}

/// Pure helper: turn a set of registry results into the `"local"` JSON object.
///
/// Requested handlers that produced no result (not registered) are reported as
/// `{"status":"error","message":"Handler not found"}` so callers always get a
/// deterministic key set. Extracted for unit testing.
fn build_local_reload_map(
    requested: &[String],
    results: Vec<(&str, Result<serde_json::Value, String>)>,
) -> serde_json::Value {
    let mut local_map = serde_json::Map::new();
    for (id, result) in results {
        let value = match result {
            Ok(v) => serde_json::json!({ "status": "ok", "details": v }),
            Err(e) => serde_json::json!({ "status": "error", "message": e }),
        };
        local_map.insert(id.to_string(), value);
    }
    for id in requested {
        if !local_map.contains_key(id) {
            local_map.insert(
                id.clone(),
                serde_json::json!({ "status": "error", "message": "Handler not found" }),
            );
        }
    }
    serde_json::Value::Object(local_map)
}

/// Reload the given addons via the [`ExportReloadRegistry`] on this node and,
/// when `sync_cluster` is true, fan the reload out to all cluster peers.
///
/// This is the shared engine behind `/reload/queues` and `/reload/ivr`.
/// It is safe to call without the `commerce` feature: the cluster fan-out is
/// skipped (with an explanatory note) and only the local reload runs.
///
/// Returns a JSON object of the shape:
/// ```json
/// {
///   "local": { "<addon_id>": { "status": "ok"|"error", ... }, ... },
///   "synced": false,
///   "peers": [ { "node": "...", "status": "ok", "elapsed_ms": 0 }, ... ]
/// }
/// ```
pub async fn reload_addons_with_sync(
    app: &AppState,
    addon_ids: &[&str],
    sync_cluster: bool,
) -> serde_json::Value {
    let selected: Vec<String> = addon_ids.iter().map(|s| s.to_string()).collect();

    // ── Local: invoke each addon's export+reload handler ──
    let local_results = app
        .addon_registry
        .export_reload
        .invoke_selected(&selected, app)
        .await;
    let local_json = build_local_reload_map(&selected, local_results);

    // ── Cluster fan-out (commerce only) ──
    #[cfg(feature = "commerce")]
    if sync_cluster {
        let payload = PingReloadPayload {
            trunks: false,
            routes: false,
            addons: selected.clone(),
            sections: Vec::new(),
        };
        let peers = fanout_reload_to_peers(app, &payload).await;
        let peers_json = serde_json::to_value(&peers).unwrap_or(serde_json::json!([]));
        return serde_json::json!({
            "local": local_json,
            "synced": true,
            "peers": peers_json,
        });
    }

    #[cfg(not(feature = "commerce"))]
    if sync_cluster {
        return serde_json::json!({
            "local": local_json,
            "synced": false,
            "peers": [],
            "note": "cluster sync requires the 'commerce' feature",
        });
    }

    serde_json::json!({
        "local": local_json,
        "synced": false,
        "peers": [],
    })
}

/// Audit one forwarded call command. The AMI plane has no per-request
/// principal; the allowlisted source address is the recorded actor.
#[cfg(feature = "commerce")]
fn submit_call_command_audit(
    state: &AppState,
    actor_ip: &str,
    action: &str,
    session_id: &str,
    outcome: &str,
    message: Option<String>,
) {
    state.audit.submit(crate::audit::AuditEvent {
        actor: Some(actor_ip.to_string()),
        action: format!("call_command.{action}"),
        resource: "call".into(),
        resource_id: Some(session_id.to_string()),
        method: None,
        path: None,
        status: None,
        source_ip: Some(actor_ip.to_string()),
        before: None,
        after: Some(serde_json::json!({
            "outcome": outcome,
            "message": message,
        })),
    });
}

#[cfg(feature = "commerce")]
async fn cluster_dispatch_command_handler(
    State(state): State<AppState>,
    client: crate::handler::middleware::clientaddr::ClientAddr,
    Json(req): Json<serde_json::Value>,
) -> Response {
    let session_id = match req.get("session_id").and_then(|v| v.as_str()) {
        Some(id) => id.to_string(),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "message": "Missing session_id" })),
            )
                .into_response();
        }
    };

    let payload: crate::console::handlers::call_control::CallCommandPayload =
        match serde_json::from_value(
            req.get("payload")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        ) {
            Ok(p) => p,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "message": format!("Invalid payload: {}", e) })),
                )
                    .into_response();
            }
        };

    let action = payload.action_name();
    tracing::info!(
        audit_event = "call_command",
        action = action,
        session_id = %session_id,
        source = "cluster_forward",
        result = "received",
        "Cluster forwarded command received"
    );

    let registry = state.sip_server().inner.active_call_registry.clone();
    // Accept proxy session id or B-leg dialog Call-ID (CC CTI contract).
    let resolved_id = if registry.get_handle(&session_id).is_some() {
        session_id.clone()
    } else if let Some(handle) = registry.get_handle_by_call_id(&session_id) {
        handle.session_id().to_string()
    } else {
        tracing::info!(
            audit_event = "call_command",
            action = action,
            session_id = %session_id,
            source = "cluster_forward",
            result = "not_found",
            "Call not found on this node"
        );
        submit_call_command_audit(&state, &client.ip().to_string(), &action, &session_id, "not_found", None);
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "message": "Call not found" })),
        )
            .into_response();
    };

    use crate::call::runtime::dispatch_console_command;

    match dispatch_console_command(&registry, &resolved_id, payload) {
        Ok(result) => {
            if result.success {
                tracing::info!(
                    audit_event = "call_command",
                    action = action,
                    session_id = %session_id,
                    source = "cluster_forward",
                    result = "success",
                    "Command dispatched locally from cluster forward"
                );
                submit_call_command_audit(&state, &client.ip().to_string(), &action, &session_id, "success", None);
                let mut resp = serde_json::json!({ "message": "Command dispatched" });
                if let Some(data) = result.data {
                    resp.as_object_mut().unwrap().insert("data".into(), data);
                }
                Json(resp).into_response()
            } else {
                tracing::info!(
                    audit_event = "call_command",
                    action = action,
                    session_id = %session_id,
                    source = "cluster_forward",
                    result = "failure",
                    message = %result.message.as_deref().unwrap_or(""),
                    "Cluster forwarded command failed"
                );
                submit_call_command_audit(
                    &state,
                    &client.ip().to_string(),
                    &action,
                    &session_id,
                    "failure",
                    result.message.clone(),
                );
                (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "message": result.message })),
                )
                    .into_response()
            }
        }
        Err(e) => {
            tracing::info!(
                audit_event = "call_command",
                action = action,
                session_id = %session_id,
                source = "cluster_forward",
                result = "failure",
                message = %e,
                "Cluster forwarded command delivery failed"
            );
            submit_call_command_audit(
                &state,
                &client.ip().to_string(),
                &action,
                &session_id,
                "delivery_failed",
                Some(format!("{e}")),
            );
            (
                StatusCode::CONFLICT,
                Json(serde_json::json!({ "message": format!("Failed to deliver command: {}", e) })),
            )
                .into_response()
        }
    }
}

/// Receive a forwarded in-dialog SIP request and inject it into the local
/// dialog layer. Used when an agent re-registers on another node mid-call.
#[cfg(feature = "commerce")]
async fn cluster_forward_sip_handler(
    State(state): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> Response {
    let dialog_call_id = match req.get("dialog_call_id").and_then(|v| v.as_str()) {
        Some(id) => id,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "message": "Missing dialog_call_id" })),
            )
                .into_response();
        }
    };
    let message = match req.get("message").and_then(|v| v.as_str()) {
        Some(m) => m,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "message": "Missing message" })),
            )
                .into_response();
        }
    };

    let registry = state.sip_server().inner.active_call_registry.clone();
    let handle = registry
        .get_handle_by_call_id(dialog_call_id)
        .or_else(|| registry.get_handle(dialog_call_id));
    let Some(handle) = handle else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "message": "Dialog/session not found" })),
        )
            .into_response();
    };

    // Best-effort: parse method from the first line and map common mid-call
    // controls onto CallCommand. Full SIP re-injection would require a
    // transport-level replay; for BYE/INFO we translate to session commands.
    let first_line = message.lines().next().unwrap_or("");
    let result = if first_line.starts_with("BYE ") {
        handle.send_command(crate::call::domain::CallCommand::Hangup(
            crate::call::domain::HangupCommand::local(
                "cluster_forward_sip",
                Some(crate::callrecord::CallRecordHangupReason::BySystem),
                Some(200),
            ),
        ))
    } else if first_line.contains("INFO ") {
        // Hold/unhold INFO bodies are handled by the session when delivered
        // over the real dialog; for forwarded INFO we accept and no-op the
        // media path so the caller gets a 200-equivalent.
        Ok(())
    } else {
        Err(anyhow::anyhow!("unsupported forwarded method"))
    };

    match result {
        Ok(()) => Json(serde_json::json!({
            "success": true,
            "session_id": handle.session_id(),
        }))
        .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "message": e.to_string() })),
        )
            .into_response(),
    }
}

/// Cross-node REFER-Replaces takeover (terminal): scan THIS node's sessions
/// for the transfer target's REAL dialog — the one the target UA holds with
/// this node (never a cluster hop leg). Body:
/// `{"root_session_id": "...", "target_user": "1004"}`.
/// Answers 200 `{dialog: TransferTargetDialog}` or 404.
#[cfg(feature = "commerce")]
async fn cluster_query_transfer_target_dialog_handler(
    State(state): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> Response {
    let root_session_id = req
        .get("root_session_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let Some(target_user) = req.get("target_user").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "message": "Missing target_user" })),
        )
            .into_response();
    };
    let registry = state.sip_server().inner.active_call_registry.clone();
    for handle in registry.handles_snapshot() {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if handle
            .send_command(crate::call::domain::CallCommand::QueryTransferTargetDialog {
                target_user: target_user.to_string(),
                reply: reply_tx,
            })
            .is_err()
        {
            continue;
        }
        let Ok(Some(info)) = reply_rx.await else {
            continue;
        };
        // Only the REAL target-facing dialog qualifies (shared rule with
        // the asking side).
        if !crate::proxy::cluster_forward::accepts_peer_transfer_target_dialog(
            &info,
            &root_session_id,
        ) {
            info!(
                session_id = %handle.session_id(),
                dialog = %info.call_id,
                endpoint_matched = info.endpoint_matched,
                remote_registered = info.remote_registered,
                answer_root = %info.root_session_id,
                query_root = %root_session_id,
                "Transfer target dialog answer rejected by the peer acceptance rule"
            );
            continue;
        }
        return Json(serde_json::json!({ "dialog": info })).into_response();
    }
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "message": "No local dialog toward the transfer target" })),
    )
        .into_response()
}

#[cfg(feature = "commerce")]
async fn cluster_show_session_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Response {
    let registry = state.sip_server().inner.active_call_registry.clone();

    let Some(handle) = registry.get_handle(&session_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "message": "Call not found" })),
        )
            .into_response();
    };

    Json(serde_json::json!({
        "data": {
            "node": state.sip_server().inner.cluster_self_addr.as_ref().map(|addr| addr.to_string())
                .unwrap_or_else(|| "local".to_string()),
            "meta": registry.get(&session_id),
            "state": handle.snapshot(),
        }
    }))
    .into_response()
}

/// GET /cluster/session_owner/{call_id} — which cluster node owns this call?
///
/// Answers from the session registry (`"addr:sip_port"`, matching the
/// `[cluster].peers` entries) so supervisor / RWI / load-balancer callers
/// can redirect call-scoped operations to the hosting node. `local` means
/// the call is hosted on this node (or single-node mode); 404 when the
/// registry has no record.
#[cfg(feature = "commerce")]
async fn cluster_session_owner_handler(
    State(state): State<AppState>,
    Path(call_id): Path<String>,
) -> Response {
    let session_registry = state.sip_server().inner.session_registry.clone();
    match session_registry.lookup_owner(&call_id).await {
        Some(owner) => Json(serde_json::json!({ "data": { "call_id": call_id, "node": owner } }))
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "message": "No registry record for call" })),
        )
            .into_response(),
    }
}

#[cfg(feature = "commerce")]
#[derive(Deserialize)]
struct ClusterListCallsQuery {
    #[serde(default)]
    limit: Option<usize>,
}

#[cfg(feature = "commerce")]
async fn cluster_list_calls_handler(
    State(state): State<AppState>,
    Query(query): Query<ClusterListCallsQuery>,
) -> Response {
    let registry = state.sip_server().inner.active_call_registry.clone();
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let entries = registry.list_recent(limit);

    let payload: Vec<_> = entries
        .into_iter()
        .map(|entry| {
            let sid = entry.session_id.clone();
            let snapshot: Option<_> = registry.get_handle(&sid).and_then(|h| h.snapshot());
            serde_json::json!({
                "meta": entry,
                "state": snapshot,
            })
        })
        .collect();

    Json(serde_json::json!({ "data": payload })).into_response()
}

#[cfg(feature = "commerce")]
#[derive(Deserialize, Default)]
struct ClusterLogsQuery {
    #[serde(default)]
    file_identity: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    position: Option<u64>,
}

#[cfg(feature = "commerce")]
async fn cluster_logs_search_handler(
    State(state): State<AppState>,
    Query(query): Query<crate::log_viewer::SearchQuery>,
) -> Response {
    crate::log_viewer::search_response(
        crate::log_viewer::log_file_path_from_config(state.config()),
        query,
    ).await
}

#[cfg(feature = "commerce")]
async fn cluster_logs_recent_handler(
    State(state): State<AppState>,
    Query(query): Query<ClusterLogsQuery>,
) -> Response {
    let limit = crate::log_viewer::normalize_log_limit(query.limit);
    let path = crate::log_viewer::log_file_path_from_config(state.config());
    match crate::log_viewer::recent_log_payload(path.as_deref(), limit).await {
        Ok(mut payload) => {
            payload["logging"] = crate::log_viewer::logging_metadata_from_config(state.config());
            Json(payload).into_response()
        }
        Err(message) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "status": "error", "message": message })),
        )
            .into_response(),
    }
}

#[cfg(feature = "commerce")]
async fn cluster_logs_follow_handler(
    State(state): State<AppState>,
    Query(query): Query<ClusterLogsQuery>,
) -> Response {
    if query.file_identity.as_deref().is_some_and(|identity| !crate::log_viewer::valid_file_identity(identity)) {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({
            "status": "error", "message": "Invalid log file identity",
        }))).into_response();
    }
    let position = query.position.unwrap_or(0);
    let limit = crate::log_viewer::normalize_log_limit(query.limit);
    let path = crate::log_viewer::log_file_path_from_config(state.config());
    match crate::log_viewer::follow_log_payload(path.as_deref(), position, limit, query.file_identity.as_deref()).await {
        Ok(payload) => Json(payload).into_response(),
        Err(message) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "status": "error", "message": message })),
        )
            .into_response(),
    }
}

// ── AMI cluster event receivers (replace old SIP MESSAGE handlers) ────────

async fn cluster_event_presence(
    State(state): State<AppState>,
    client: ClientAddr,
    Json(msg): Json<crate::proxy::cluster_event::ClusterPresenceMessage>,
) -> Response {
    if let Some(ref hub) = state.sip_server().inner.cluster_event_hub {
        if let Some(new_state) = msg.to_state() {
            let source = crate::proxy::cluster_event::EventSource::Remote(
                std::net::SocketAddr::new(client.addr.ip(), 0),
            );
            hub.on_remote_presence_change(&msg.identity(), &new_state, &source)
                .await;
        }
    }
    StatusCode::OK.into_response()
}

async fn cluster_event_locator(
    State(state): State<AppState>,
    client: ClientAddr,
    Json(msg): Json<crate::proxy::cluster_event::ClusterLocatorMessage>,
) -> Response {
    if let Some(ref hub) = state.sip_server().inner.cluster_event_hub {
        if let Some(event) = msg.to_event() {
            let source = crate::proxy::cluster_event::EventSource::Remote(
                std::net::SocketAddr::new(client.addr.ip(), 0),
            );
            hub.on_remote_locator_event(event, source).await;
        }
    }
    StatusCode::OK.into_response()
}

async fn cluster_event_agent_status(
    State(state): State<AppState>,
    client: ClientAddr,
    Json(msg): Json<crate::proxy::cluster_event::ClusterAgentStatusMessage>,
) -> Response {
    if let Some(ref hub) = state.sip_server().inner.cluster_event_hub {
        let source = crate::proxy::cluster_event::EventSource::Remote(std::net::SocketAddr::new(
            client.addr.ip(),
            0,
        ));
        hub.on_remote_agent_status(msg, source).await;
    }
    StatusCode::OK.into_response()
}

async fn cluster_event_queue(
    State(state): State<AppState>,
    client: ClientAddr,
    Json(msg): Json<crate::proxy::cluster_event::ClusterQueueEventMessage>,
) -> Response {
    if let Some(ref hub) = state.sip_server().inner.cluster_event_hub {
        let source = crate::proxy::cluster_event::EventSource::Remote(std::net::SocketAddr::new(
            client.addr.ip(),
            0,
        ));
        hub.on_remote_queue_event(msg, source).await;
    }
    StatusCode::OK.into_response()
}

/// Session user-data change replicated from a peer node.
///
/// Applies the value to this node's RWI gateway so its own subsequent events
/// (`queue_joined` / `call_ringing` / `call_answered` / `call_hangup`, …) enrich
/// with the business context, then notifies addon handlers. Core owns the
/// gateway write (the hub has no gateway handle), so it happens here.
async fn cluster_event_user_data(
    State(state): State<AppState>,
    client: ClientAddr,
    Json(msg): Json<crate::proxy::cluster_event::ClusterUserDataMessage>,
) -> Response {
    let server = state.sip_server();
    if let Some(ref gateway) = server.inner.rwi_gateway {
        gateway
            .write()
            .apply_remote_user_data(&msg.session_id, msg.data.clone());
    }
    if let Some(ref hub) = server.inner.cluster_event_hub {
        let source = crate::proxy::cluster_event::EventSource::Remote(std::net::SocketAddr::new(
            client.addr.ip(),
            0,
        ));
        hub.on_remote_user_data(msg, source).await;
    }
    StatusCode::OK.into_response()
}

async fn cluster_event_security_ban(
    State(state): State<AppState>,
    _client: ClientAddr,
    Json(msg): Json<crate::security::SecurityEvent>,
) -> Response {
    if let Some(bans) = state.sip_server().inner.bans.clone() {
        bans.apply_cluster_event(msg).await;
    }
    StatusCode::OK.into_response()
}

// ── Terminal owner-node cores ──────────────────────────────────────────────
//
// These apply a cluster-routed session operation on THIS node's gateway and
// are TERMINAL by contract: they never consult the session registry and never
// forward — a request that reaches here stops here (loop-safety invariant ①).
// `pub` so the two-node integration tests can bind them to their own gateway
// instances.

/// Terminal: replace the whole user-data object of a session hosted here.
pub fn apply_userdata_set_local(
    gateway: &RwiGatewayRef,
    session_id: &str,
    data: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let Some(map) = data.as_object().cloned() else {
        return (
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "message": "user data must be a JSON object" }),
        );
    };
    let result = gateway.write().set_user_data(&session_id.to_string(), map);
    match result {
        Ok(()) => {
            let stored = gateway.read().get_user_data(&session_id.to_string());
            (
                StatusCode::OK,
                serde_json::json!({
                    "message": "User data updated",
                    "data": serde_json::Value::Object(stored),
                }),
            )
        }
        Err(e) => {
            let status = match e {
                crate::rwi::SetUserDataError::SessionNotFound => StatusCode::NOT_FOUND,
                crate::rwi::SetUserDataError::TooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
                // The forwarding layer treats non-404 errors as the owner's
                // answer; a refusal here is terminal for the root-keyed
                // write (the forwarding layer cannot fix it either).
                crate::rwi::SetUserDataError::AdoptedLegKey => StatusCode::CONFLICT,
            };
            (status, serde_json::json!({ "message": e.to_string() }))
        }
    }
}

/// Terminal: read the whole user-data object of a session hosted here.
///
/// A session this node does not host is not found — the answer the set
/// terminal already gives. In the fan-out fallback (owner down / node_id
/// unmatched), that 404 lets another node win; the owner-routed single-cast
/// itself passes any owner answer — 404 included — through as final, instead
/// of probing peers for a node that is actually hosting the call. A hosted
/// session with no object is a different fact and still reads as an empty
/// object.
pub fn apply_userdata_get_local(
    gateway: &RwiGatewayRef,
    session_id: &str,
) -> (StatusCode, serde_json::Value) {
    let gw = gateway.read();
    let Some(meta) = gw.meta_store.get_sync(session_id) else {
        return (
            StatusCode::NOT_FOUND,
            serde_json::json!({ "message": "Call not found" }),
        );
    };
    if meta.is_adopted_root_key(session_id) {
        return (
            StatusCode::NOT_FOUND,
            serde_json::json!({ "message": "Call not found" }),
        );
    }
    let data = gw.get_user_data(&session_id.to_string());
    (
        StatusCode::OK,
        serde_json::json!({ "data": serde_json::Value::Object(data) }),
    )
}

/// Terminal: set a call var on a session hosted here.
pub fn apply_call_var_set_local(
    gateway: &RwiGatewayRef,
    session_id: &str,
    key: String,
    value: String,
) -> (StatusCode, serde_json::Value) {
    gateway
        .write()
        .set_call_var(&session_id.to_string(), key, value);
    (
        StatusCode::OK,
        serde_json::json!({ "message": "Call var updated" }),
    )
}

/// Terminal: read a call var of a session hosted here.
pub fn apply_call_var_get_local(
    gateway: &RwiGatewayRef,
    session_id: &str,
    key: String,
) -> (StatusCode, serde_json::Value) {
    let value = gateway.read().get_call_var(&session_id.to_string(), &key);
    (StatusCode::OK, serde_json::json!({ "value": value }))
}

#[derive(Deserialize)]
struct ClusterSetUserDataBody {
    session_id: String,
    data: serde_json::Value,
}

#[derive(Deserialize)]
struct ClusterGetUserDataBody {
    session_id: String,
}

#[derive(Deserialize)]
struct ClusterSetVarBody {
    session_id: String,
    key: String,
    value: String,
}

#[derive(Deserialize)]
struct ClusterGetVarBody {
    session_id: String,
    key: String,
}

/// Apply a session user-data update forwarded by a peer node that does not
/// host the session. Replace-all semantics; mirrors `PUT
/// /calls/active/{session_id}/userdata` on the owner. Success also triggers
/// the gateway's cluster replication hook, so every peer converges.
async fn cluster_set_userdata(
    State(state): State<AppState>,
    Json(body): Json<ClusterSetUserDataBody>,
) -> Response {
    let server = state.sip_server();
    let Some(ref gateway) = server.inner.rwi_gateway else {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "message": "RWI gateway is not available" })),
        )
            .into_response();
    };
    let (status, body) = apply_userdata_set_local(gateway, &body.session_id, body.data);
    (status, Json(body)).into_response()
}

/// Read a session's user-data object on behalf of a forwarding peer.
async fn cluster_get_userdata(
    State(state): State<AppState>,
    Json(body): Json<ClusterGetUserDataBody>,
) -> Response {
    let server = state.sip_server();
    let Some(ref gateway) = server.inner.rwi_gateway else {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "message": "RWI gateway is not available" })),
        )
            .into_response();
    };
    let (status, body) = apply_userdata_get_local(gateway, &body.session_id);
    (status, Json(body)).into_response()
}

/// Terminal: set a call var on a session hosted on THIS node (never routed).
async fn cluster_set_var(
    State(state): State<AppState>,
    Json(body): Json<ClusterSetVarBody>,
) -> Response {
    let server = state.sip_server();
    let Some(ref gateway) = server.inner.rwi_gateway else {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "message": "RWI gateway is not available" })),
        )
            .into_response();
    };
    let (status, body) =
        apply_call_var_set_local(gateway, &body.session_id, body.key, body.value);
    (status, Json(body)).into_response()
}

/// Terminal: read a call var on a session hosted on THIS node (never routed).
async fn cluster_get_var(
    State(state): State<AppState>,
    Json(body): Json<ClusterGetVarBody>,
) -> Response {
    let server = state.sip_server();
    let Some(ref gateway) = server.inner.rwi_gateway else {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "message": "RWI gateway is not available" })),
        )
            .into_response();
    };
    let (status, body) = apply_call_var_get_local(gateway, &body.session_id, body.key);
    (status, Json(body)).into_response()
}

#[derive(Deserialize)]
struct ClusterSessionOpBody {
    session_id: String,
    command: serde_json::Value,
    #[serde(default)]
    hops: u8,
}

/// Terminal: execute a session-scoped RWI command on the node that hosts the
/// session.  This is the owner-routing envelope for the whole command plane —
/// loop-safety lives inside `execute_session_op_local` (consistency check,
/// allowlist, hop canary; the local execution NEVER re-routes).
async fn cluster_session_op(
    State(state): State<AppState>,
    Json(body): Json<ClusterSessionOpBody>,
) -> Response {
    let server = state.sip_server();
    let Some(ref gateway) = server.inner.rwi_gateway else {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "message": "RWI gateway is not available" })),
        )
            .into_response();
    };
    let command: crate::rwi::RwiCommandPayload = match serde_json::from_value(body.command) {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("invalid command: {e}") })),
            )
                .into_response();
        }
    };
    let processor = crate::rwi::RwiCommandProcessor::new(
        server.inner.active_call_registry.clone(),
        gateway.clone(),
        server.inner.conference_manager.clone(),
    )
    .with_sip_server(server.inner.clone())
    .with_audit(state.audit.clone(), None);
    match crate::rwi::processor::execute_session_op_local(
        &processor,
        &body.session_id,
        body.hops,
        command,
    )
    .await
    {
        Ok(result) => {
            let result = serde_json::to_value(&result).unwrap_or(serde_json::Value::Null);
            (
                StatusCode::OK,
                Json(serde_json::json!({ "ok": true, "result": result })),
            )
                .into_response()
        }
        Err(e) => {
            let status = match &e {
                crate::rwi::processor::CommandError::CallNotFound(_)
                | crate::rwi::processor::CommandError::NotRegistered(_) => StatusCode::NOT_FOUND,
                crate::rwi::processor::CommandError::Forbidden(_) => StatusCode::FORBIDDEN,
                crate::rwi::processor::CommandError::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
                crate::rwi::processor::CommandError::CommandFailed(msg)
                    if msg.contains("hop limit") =>
                {
                    StatusCode::INTERNAL_SERVER_ERROR
                }
                crate::rwi::processor::CommandError::CommandFailed(_) => StatusCode::BAD_REQUEST,
            };
            (
                status,
                Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod reload_addon_tests {
    use super::*;

    #[test]
    fn reload_addon_params_defaults_to_no_sync() {
        // No query string => sync_cluster defaults to false.
        let params = ReloadAddonParams::default();
        assert!(!params.sync_cluster);
    }

    #[test]
    fn reload_addon_params_parses_sync_cluster_true() {
        // Query-string deserialization mirrors how axum::Query feeds the struct.
        let qs = "sync_cluster=true";
        let params: ReloadAddonParams = serde_urlencoded::from_str(qs).unwrap();
        assert!(params.sync_cluster);
    }

    #[test]
    fn reload_addon_params_parses_sync_cluster_false() {
        let qs = "sync_cluster=false";
        let params: ReloadAddonParams = serde_urlencoded::from_str(qs).unwrap();
        assert!(!params.sync_cluster);
    }

    #[test]
    fn build_local_reload_map_ok_result() {
        let requested = vec!["queue".to_string()];
        let results = vec![("queue", Ok(serde_json::json!({"queues_reloaded": 3})))];
        let map = build_local_reload_map(&requested, results);
        let entry = map.get("queue").expect("queue key present");
        assert_eq!(entry["status"], "ok");
        assert_eq!(entry["details"]["queues_reloaded"], 3);
    }

    #[test]
    fn build_local_reload_map_error_result() {
        let requested = vec!["ivr".to_string()];
        let results = vec![("ivr", Err("build failed: no provider url".to_string()))];
        let map = build_local_reload_map(&requested, results);
        let entry = map.get("ivr").expect("ivr key present");
        assert_eq!(entry["status"], "error");
        assert_eq!(entry["message"], "build failed: no provider url");
    }

    #[test]
    fn build_local_reload_map_reports_missing_handler() {
        // Handler requested but not registered (e.g. addon-ivr-editor disabled).
        let requested = vec!["ivr".to_string()];
        let results: Vec<(&str, Result<serde_json::Value, String>)> = vec![];
        let map = build_local_reload_map(&requested, results);
        let entry = map.get("ivr").expect("ivr key present");
        assert_eq!(entry["status"], "error");
        assert_eq!(entry["message"], "Handler not found");
    }

    #[test]
    fn build_local_reload_map_multiple_addons() {
        let requested = vec!["queue".to_string(), "ivr".to_string()];
        let results = vec![
            ("queue", Ok(serde_json::json!({"reloaded": 5}))),
            ("ivr", Err("nope".to_string())),
        ];
        let map = build_local_reload_map(&requested, results);
        assert_eq!(map.as_object().unwrap().len(), 2);
        assert_eq!(map["queue"]["status"], "ok");
        assert_eq!(map["ivr"]["status"], "error");
    }

    #[test]
    fn build_local_reload_map_empty() {
        let map = build_local_reload_map(&[], vec![]);
        assert!(map.as_object().unwrap().is_empty());
    }
}

#[cfg(feature = "commerce")]
#[cfg(test)]
mod calls_query_tests {
    use super::*;
    use crate::proxy::active_call_registry::{ActiveProxyCallEntry, ActiveProxyCallStatus};

    fn entry(session_id: &str, caller: Option<&str>, callee: Option<&str>) -> ActiveProxyCallEntry {
        ActiveProxyCallEntry {
            session_id: session_id.to_string(),
            caller: caller.map(|s| s.to_string()),
            callee: callee.map(|s| s.to_string()),
            direction: "inbound".to_string(),
            started_at: chrono::Utc::now(),
            answered_at: None,
            status: ActiveProxyCallStatus::Talking,
        }
    }

    fn no_filters() -> CallsQuery {
        CallsQuery {
            call_id: None,
            caller: None,
            callee: None,
            limit: None,
            remote: None,
        }
    }

    #[test]
    fn matches_without_filters() {
        let q = no_filters();
        let e = entry("s1", Some("sip:1001@x"), Some("sip:2002@y"));
        assert!(calls_query_entry_matches(&e, &q, &[]));
    }

    #[test]
    fn matches_call_id_direct_session() {
        let q = CallsQuery {
            call_id: Some("s1".into()),
            ..no_filters()
        };
        let e = entry("s1", None, None);
        assert!(calls_query_entry_matches(&e, &q, &[]));
        let other = entry("s2", None, None);
        assert!(!calls_query_entry_matches(&other, &q, &[]));
    }

    #[test]
    fn matches_call_id_via_dialog_alias() {
        let q = CallsQuery {
            call_id: Some("dlg-call-id@host".into()),
            ..no_filters()
        };
        let e = entry("s1", None, None);
        // Alias resolution maps the dialog Call-ID to session "s1" beforehand.
        assert!(calls_query_entry_matches(&e, &q, &["s1".to_string()]));
    }

    #[test]
    fn matches_caller_callee_case_insensitive_substring() {
        let q_caller = CallsQuery {
            caller: Some("1001".into()),
            ..no_filters()
        };
        let e = entry("s1", Some("sip:1001@x"), None);
        assert!(calls_query_entry_matches(&e, &q_caller, &[]));
        let q_upper = CallsQuery {
            caller: Some("SIP:1001".into()),
            ..no_filters()
        };
        assert!(calls_query_entry_matches(&e, &q_upper, &[]));
        let q_miss = CallsQuery {
            caller: Some("9999".into()),
            ..no_filters()
        };
        assert!(!calls_query_entry_matches(&e, &q_miss, &[]));

        let q_callee = CallsQuery {
            callee: Some("2002".into()),
            ..no_filters()
        };
        let e2 = entry("s2", None, Some("sip:2002@y"));
        assert!(calls_query_entry_matches(&e2, &q_callee, &[]));
        // None field never matches a filter.
        assert!(!calls_query_entry_matches(&e, &q_callee, &[]));
    }

    #[test]
    fn peer_query_string_appends_remote_false_and_encodes() {
        let q = CallsQuery {
            call_id: Some("abc@host".into()),
            caller: Some("1001".into()),
            callee: None,
            limit: Some(10),
            remote: Some(true),
        };
        let qs = calls_query_peer_query_string(&q);
        assert!(qs.contains("call_id=abc%40host"), "qs: {qs}");
        assert!(qs.contains("caller=1001"));
        assert!(qs.contains("limit=10"));
        assert!(qs.contains("remote=false"));
        assert!(!qs.contains("callee"));
    }

    #[test]
    fn finalize_dedupes_keeps_first_sorts_and_truncates() {
        let mut entries = vec![
            serde_json::json!({"session_id": "a", "started_at": "2026-01-01T00:00:00Z"}),
            serde_json::json!({"session_id": "b", "started_at": "2026-01-03T00:00:00Z"}),
            // Duplicate "a" (peer echo of the local entry) — first wins.
            serde_json::json!({"session_id": "a", "started_at": "2026-01-01T00:00:00Z"}),
            serde_json::json!({"session_id": "c", "started_at": "2026-01-02T00:00:00Z"}),
        ];
        calls_query_finalize(&mut entries, 2);
        let ids: Vec<&str> = entries
            .iter()
            .map(|e| e["session_id"].as_str().unwrap())
            .collect();
        // Newest first after merge, capped at limit.
        assert_eq!(ids, vec!["b", "c"]);
    }

    #[test]
    fn finalize_keeps_entries_without_session_id() {
        let mut entries = vec![serde_json::json!({"foo": 1})];
        calls_query_finalize(&mut entries, 10);
        assert_eq!(entries.len(), 1);
    }
}

#[cfg(test)]
#[cfg(feature = "commerce")]
mod cluster_tests {
    use super::*;

    #[tokio::test]
    async fn cluster_logs_recent_reports_owner_active_logging() {
        use tower::ServiceExt;

        for enabled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("runtime.log");
            std::fs::write(&log, "owner-log-row\n").unwrap();
            let app = crate::app::AppStateBuilder::new()
                .with_config(crate::config::Config {
                    database_url: "sqlite::memory:".into(),
                    ami: Some(crate::config::AmiConfig::default()),
                    log_file: Some(log.to_string_lossy().into_owned()),
                    log_level: Some("debug".into()),
                    media: Some(crate::config::MediaSection {
                        quality_stats: crate::media::quality_stats::QualityStatsConfig {
                            enabled,
                            sample_interval_ms: 500,
                            window_ms: 2000,
                            log_interval_ms: 2000,
                        },
                        volume_stats: crate::media::volume_stats::VolumeStatsConfig { enabled },
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .with_skip_sip_bind()
                .build()
                .await
                .unwrap();
            let router = ami_router(app.clone()).with_state(app);
            for (ip, status) in [
                ("203.0.113.42:8080", StatusCode::FORBIDDEN),
                ("127.0.0.1:8080", StatusCode::OK),
            ] {
                let response = router
                    .clone()
                    .oneshot(
                        axum::http::Request::builder()
                            .uri("/ami/v1/cluster/logs/recent?limit=1")
                            .extension(axum::extract::ConnectInfo(
                                ip.parse::<std::net::SocketAddr>().unwrap(),
                            ))
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), status);
                if status != StatusCode::OK {
                    continue;
                }
                let bytes = axum::body::to_bytes(response.into_body(), 65536)
                    .await
                    .unwrap();
                let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(payload["lines"], serde_json::json!(["owner-log-row"]));
                assert_eq!(payload["logging"]["quality_stats"]["enabled"], enabled);
                assert_eq!(
                    payload["logging"]["quality_stats"]["sample_interval_ms"],
                    500
                );
                assert_eq!(payload["logging"]["volume_stats"]["enabled"], enabled);
                assert_eq!(payload["logging"]["sipflow_configured"], false);
                assert_eq!(payload["logging"]["log_level"], "debug");
                assert_eq!(payload["logging"]["revision"], env!("GIT_COMMIT_HASH"));
            }
        }
    }

    #[test]
    fn test_deserialize_ping_payload_single_addon() {
        let qs = "trunks=true&addons=ivr";
        let payload: PingReloadPayload = serde_urlencoded::from_str(qs).unwrap();
        assert!(payload.trunks);
        assert_eq!(payload.addons, vec!["ivr"]);
    }

    #[test]
    fn test_deserialize_ping_payload_multi_addon() {
        let qs = "trunks=false&addons=queue&addons=ivr";
        let payload: PingReloadPayload = serde_urlencoded::from_str(qs).unwrap();
        assert!(!payload.trunks);
        assert_eq!(payload.addons, vec!["queue", "ivr"]);
    }

    #[test]
    fn test_deserialize_ping_payload_no_addons() {
        let qs = "trunks=true";
        let payload: PingReloadPayload = serde_urlencoded::from_str(qs).unwrap();
        assert!(payload.trunks);
        assert!(payload.addons.is_empty());
    }

    #[test]
    fn test_deserialize_ping_payload_empty() {
        let qs = "";
        let payload: PingReloadPayload = serde_urlencoded::from_str(qs).unwrap();
        assert!(!payload.trunks);
        assert!(payload.addons.is_empty());
    }

    #[test]
    fn ping_payload_sections_roundtrip_and_unknown_keys_ignored() {
        // The unified-pipeline fan-out carries `sections`; peers on older
        // builds ignore it, and the console SSE query-string form keeps
        // working unchanged.
        let payload = PingReloadPayload {
            trunks: false,
            routes: false,
            addons: vec![],
            sections: vec!["recording".into(), "platform".into()],
        };
        let json_str = serde_json::to_string(&payload).unwrap();
        let decoded: PingReloadPayload = serde_json::from_str(&json_str).unwrap();
        assert_eq!(decoded.sections, vec!["recording", "platform"]);
        assert!(decoded.addons.is_empty());

        // Unknown keys stay ignored (rolling-upgrade compatibility).
        let decoded: PingReloadPayload =
            serde_json::from_str(r#"{"sections":["acl"],"future_field":1}"#).unwrap();
        assert_eq!(decoded.sections, vec!["acl"]);
    }

    #[test]
    fn test_json_roundtrip() {
        // Use JSON for roundtrip instead of serde_urlencoded which has
        // known limitations with Vec serialization.
        let payload = PingReloadPayload {
            trunks: true,
            routes: false,
            addons: vec!["queue".into(), "ivr".into()],
            sections: Vec::new(),
        };
        let json_str = serde_json::to_string(&payload).unwrap();
        let decoded: PingReloadPayload = serde_json::from_str(&json_str).unwrap();
        assert_eq!(decoded.trunks, true);
        assert_eq!(decoded.addons, vec!["queue", "ivr"]);
    }

    #[test]
    fn peer_reload_result_ok_omits_error_field() {
        let r = PeerReloadResult {
            node: "10.0.0.2:8080".into(),
            status: "ok".into(),
            elapsed_ms: 42,
            error: None,
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(v["node"], "10.0.0.2:8080");
        assert_eq!(v["status"], "ok");
        assert_eq!(v["elapsed_ms"], 42);
        // error must be skipped when None.
        assert!(v.get("error").is_none());
    }

    #[test]
    fn peer_reload_result_error_includes_message() {
        let r = PeerReloadResult {
            node: "10.0.0.3:8080".into(),
            status: "error".into(),
            elapsed_ms: 120003,
            error: Some("Connection failed: timeout".into()),
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(v["status"], "error");
        assert_eq!(v["error"], "Connection failed: timeout");
    }

    #[test]
    fn fanout_payload_serializes_for_queue_reload() {
        // Verifies the payload shape POSTed to peer /cluster/reload_sync.
        let payload = PingReloadPayload {
            trunks: false,
            routes: false,
            addons: vec!["queue".into()],
            sections: Vec::new(),
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&payload).unwrap()).unwrap();
        assert_eq!(v["trunks"], false);
        assert_eq!(v["routes"], false);
        assert_eq!(v["addons"][0], "queue");
    }
}

#[cfg(test)]
mod log_level_and_proxy_reload_tests {
    use super::*;
    use tower::ServiceExt;

    async fn send_ami(
        router: &Router,
        method: axum::http::Method,
        uri: &str,
        body: Option<serde_json::Value>,
        extra_headers: &[(&str, &str)],
    ) -> (StatusCode, serde_json::Value) {
        let mut req = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .extension(axum::extract::ConnectInfo(
                "127.0.0.1:8080".parse::<std::net::SocketAddr>().unwrap(),
            ));
        for (name, val) in extra_headers {
            req = req.header(*name, *val);
        }
        let body = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                axum::body::Body::from(serde_json::to_vec(&v).unwrap())
            }
            None => axum::body::Body::empty(),
        };
        let response = router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    #[tokio::test]
    async fn ami_log_level_lifecycle_and_cluster_fanout() {
        let (_log_guard, _layer) = crate::log_reload::TestLogFilterGuard::install(
            crate::log_reload::LevelSpec::configured(None),
            None,
        );
        let _trust_guard =
            crate::handler::middleware::clientaddr::TrustForwardedHeadersGuard::set(false);

        // Start a mock cluster peer that records every PUT /ami/v1/log_level body.
        let received = Arc::new(parking_lot::Mutex::new(Vec::<serde_json::Value>::new()));
        let received_clone = received.clone();
        let peer_app = Router::new().route(
            "/ami/v1/log_level",
            axum::routing::put(move |Json(body): Json<serde_json::Value>| {
                let received = received_clone.clone();
                async move {
                    received.lock().push(body);
                    Json(serde_json::json!({ "status": "ok" }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_port = listener.local_addr().unwrap().port();
        let peer_task = tokio::spawn(async move {
            let _ = axum::serve(listener, peer_app).await;
        });

        let app = crate::app::AppStateBuilder::new()
            .with_config(crate::config::Config {
                database_url: "sqlite::memory:".into(),
                ami: Some(crate::config::AmiConfig::default()),
                cluster: Some(crate::config::ClusterConfig {
                    peers: vec![crate::config::ClusterPeer {
                        addr: "127.0.0.1".into(),
                        sip_port: 5060,
                        ami_port: peer_port,
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            })
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap();
        let router = ami_router(app.clone()).with_state(app.clone());

        // GET reports initial state.
        let (code, body) = send_ami(&router, axum::http::Method::GET, "/ami/v1/log_level", None, &[]).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["active"], "info");
        assert_eq!(body["configured"], "info");
        assert_eq!(body["temporary"], false);
        assert!(body.get("expires_at").is_none());

        // Validation errors: empty body, invalid directive, excessive TTL.
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"level": "info,bad["}),
            serde_json::json!({"level": "debug", "revert_after_secs": 999_999}),
        ] {
            let (code, _) = send_ami(
                &router,
                axum::http::Method::PUT,
                "/ami/v1/log_level",
                Some(bad),
                &[],
            )
            .await;
            assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
        }

        // Temporary debug with cluster fanout.
        let (code, body) = send_ami(
            &router,
            axum::http::Method::PUT,
            "/ami/v1/log_level?sync_cluster=true",
            Some(serde_json::json!({"level": "debug", "revert_after_secs": 300})),
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["active"], "debug");
        assert_eq!(body["configured"], "info");
        assert_eq!(body["temporary"], true);
        assert!(body["expires_at"].is_string());
        assert_eq!(body["peers"][0]["status"], "ok");

        // Re-arm timer only: peer must NOT receive `"level": null` (which would restore!).
        let (code, body) = send_ami(
            &router,
            axum::http::Method::PUT,
            "/ami/v1/log_level?sync_cluster=true",
            Some(serde_json::json!({"revert_after_secs": 600})),
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["active"], "debug");
        assert_eq!(body["temporary"], true);

        // DELETE restores configured level and fans out `{"level": null}` to peers.
        let (code, body) = send_ami(
            &router,
            axum::http::Method::DELETE,
            "/ami/v1/log_level?sync_cluster=true",
            None,
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["active"], "info");
        assert_eq!(body["temporary"], false);
        assert_eq!(body["peers"][0]["status"], "ok");

        // Verify the exact payloads forwarded to the peer.
        let forwarded = received.lock().clone();
        assert_eq!(forwarded.len(), 3, "{forwarded:?}");
        assert_eq!(
            forwarded[0],
            serde_json::json!({"level": "debug", "revert_after_secs": 300})
        );
        assert_eq!(forwarded[1], serde_json::json!({"revert_after_secs": 600}));
        assert_eq!(forwarded[2], serde_json::json!({"level": null}));

        // Persistent change + explicit null restore.
        let (code, body) = send_ami(
            &router,
            axum::http::Method::PUT,
            "/ami/v1/log_level",
            Some(serde_json::json!({"level": "warn"})),
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["active"], "warn");
        assert_eq!(body["configured"], "warn");
        assert_eq!(body["temporary"], false);

        let (code, _) = send_ami(
            &router,
            axum::http::Method::PUT,
            "/ami/v1/log_level",
            Some(serde_json::json!({"level": "debug", "revert_after_secs": 300})),
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        let (code, body) = send_ami(
            &router,
            axum::http::Method::PUT,
            "/ami/v1/log_level",
            Some(serde_json::json!({"level": null})),
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["active"], "warn");
        assert_eq!(body["temporary"], false);

        peer_task.abort();
        app.token().cancel();
    }

    /// Hot-reloading `trust_forward_headers` through `POST /ami/v1/reload/proxy`
    /// changes live `ClientAddr` + `ami_auth_middleware` enforcement immediately,
    /// without restarting the process.
    #[tokio::test]
    async fn ami_reload_proxy_hot_switches_trust_forward_headers_live() {
        let (_log_guard, _layer) = crate::log_reload::TestLogFilterGuard::install(
            crate::log_reload::LevelSpec::configured(None),
            None,
        );
        let _trust_guard =
            crate::handler::middleware::clientaddr::TrustForwardedHeadersGuard::set(false);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rustpbx.toml");
        std::fs::write(
            &path,
            "trust_forward_headers = false\n[proxy]\naddr = \"0.0.0.0\"\n",
        )
        .unwrap();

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
        let router = ami_router(app.clone()).with_state(app.clone());

        // 1. With trust_forward_headers = false, X-Forwarded-For is ignored -> 127.0.0.1 allowed.
        let (code, _) = send_ami(
            &router,
            axum::http::Method::GET,
            "/ami/v1/health",
            None,
            &[("x-forwarded-for", "203.0.113.7")],
        )
        .await;
        assert_eq!(code, StatusCode::OK);

        // 2. Flip trust_forward_headers = true in config.toml and reload via AMI.
        std::fs::write(
            &path,
            "trust_forward_headers = true\nlog_level = \"debug\"\n[proxy]\naddr = \"0.0.0.0\"\n",
        )
        .unwrap();
        let (code, body) = send_ami(
            &router,
            axum::http::Method::POST,
            "/ami/v1/reload/proxy",
            None,
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["trust_forward_headers"], true);
        assert_eq!(body["log_level"]["active"], "debug");

        // 3. The exact same request is now seen as 203.0.113.7 and rejected by AMI allowlist.
        let (code, _) = send_ami(
            &router,
            axum::http::Method::GET,
            "/ami/v1/health",
            None,
            &[("x-forwarded-for", "203.0.113.7")],
        )
        .await;
        assert_eq!(code, StatusCode::FORBIDDEN);

        // 4. Flip back off and reload -> spoofed header ignored again.
        std::fs::write(
            &path,
            "trust_forward_headers = false\n[proxy]\naddr = \"0.0.0.0\"\n",
        )
        .unwrap();
        let (code, body) = send_ami(
            &router,
            axum::http::Method::POST,
            "/ami/v1/reload/proxy",
            None,
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["trust_forward_headers"], false);
        assert_eq!(body["log_level"]["active"], "info");

        let (code, _) = send_ami(
            &router,
            axum::http::Method::GET,
            "/ami/v1/health",
            None,
            &[("x-forwarded-for", "203.0.113.7")],
        )
        .await;
        assert_eq!(code, StatusCode::OK);

        app.token().cancel();
    }

    #[tokio::test]
    async fn ami_reload_recording_updates_recorder_path_clears_policy_and_fails_closed() {
        let (_log_guard, _layer) = crate::log_reload::TestLogFilterGuard::install(
            crate::log_reload::LevelSpec::configured(None),
            None,
        );
        let _trust_guard =
            crate::handler::middleware::clientaddr::TrustForwardedHeadersGuard::set(false);

        let dir = tempfile::tempdir().unwrap();
        let rec1 = dir.path().join("rec1");
        let rec2 = dir.path().join("rec2");
        let path = dir.path().join("rustpbx.toml");
        std::fs::write(
            &path,
            format!(
                "[proxy]\naddr = \"0.0.0.0\"\n\n[recording]\nenabled = true\ntype = \"local\"\npath = {:?}\n",
                rec1.to_string_lossy()
            ),
        )
        .unwrap();

        let cfg = crate::config::Config::load(path.to_str().unwrap()).unwrap();
        let app = crate::app::AppStateBuilder::new()
            .with_config(crate::config::Config {
                database_url: "sqlite::memory:".into(),
                ami: Some(crate::config::AmiConfig::default()),
                ..cfg
            })
            .with_config_metadata(Some(path.to_string_lossy().into_owned()), chrono::Utc::now())
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap();
        let router = ami_router(app.clone()).with_state(app.clone());

        assert_eq!(app.recorder_path(), rec1.to_string_lossy());
        assert!(app.get_recorder_file("call-1").starts_with(rec1.to_str().unwrap()));

        // 1. Hot-reload to a new recorder path.
        std::fs::write(
            &path,
            format!(
                "[proxy]\naddr = \"0.0.0.0\"\n\n[recording]\nenabled = true\ntype = \"local\"\npath = {:?}\n",
                rec2.to_string_lossy()
            ),
        )
        .unwrap();
        let (code, body) = send_ami(
            &router,
            axum::http::Method::POST,
            "/ami/v1/reload/recording",
            None,
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["recorder_path"], rec2.to_string_lossy().as_ref());
        assert_eq!(app.recorder_path(), rec2.to_string_lossy());
        assert!(app.get_recorder_file("call-2").starts_with(rec2.to_str().unwrap()));

        // 2. Broken enabled S3 policy fails closed without touching live state.
        std::fs::write(
            &path,
            "[proxy]\naddr = \"0.0.0.0\"\n\n[recording]\nenabled = true\ntype = \"s3\"\nbucket = \"\"\n",
        )
        .unwrap();
        let (code, _) = send_ami(
            &router,
            axum::http::Method::POST,
            "/ami/v1/reload/recording",
            None,
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(app.recorder_path(), rec2.to_string_lossy());

        // 3. Clearing [recording] clears BOTH recording_policy and proxy_config.recording
        //    so callers cannot fall back to the stale boot policy.
        std::fs::write(&path, "[proxy]\naddr = \"0.0.0.0\"\n").unwrap();
        let (code, body) = send_ami(
            &router,
            axum::http::Method::POST,
            "/ami/v1/reload/recording",
            None,
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert!(
            body["message"]
                .as_str()
                .is_some_and(|m| m.contains("cleared")),
            "{body}"
        );
        assert!(app.sip_server().inner.recording_policy.load().is_none());
        assert!(app.sip_server().inner.proxy_config.load().recording.is_none());

        app.token().cancel();
    }

    #[tokio::test]
    async fn ami_reload_proxy_hot_reloads_ami_allowlist_live() {
        let (_log_guard, _layer) = crate::log_reload::TestLogFilterGuard::install(
            crate::log_reload::LevelSpec::configured(None),
            None,
        );
        let _trust_guard =
            crate::handler::middleware::clientaddr::TrustForwardedHeadersGuard::set(false);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rustpbx.toml");
        std::fs::write(
            &path,
            "[ami]\nallows = [\"127.0.0.1\"]\n[proxy]\naddr = \"0.0.0.0\"\n",
        )
        .unwrap();

        let app = crate::app::AppStateBuilder::new()
            .with_config(crate::config::Config {
                database_url: "sqlite::memory:".into(),
                ami: Some(crate::config::AmiConfig {
                    allows: Some(vec!["127.0.0.1".into()]),
                }),
                ..Default::default()
            })
            .with_config_metadata(Some(path.to_string_lossy().into_owned()), chrono::Utc::now())
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap();
        let router = ami_router(app.clone()).with_state(app.clone());

        let check_from = |ip: &'static str| {
            let router = router.clone();
            async move {
                let req = axum::http::Request::builder()
                    .method(axum::http::Method::GET)
                    .uri("/ami/v1/health")
                    .extension(axum::extract::ConnectInfo(
                        format!("{ip}:9000").parse::<std::net::SocketAddr>().unwrap(),
                    ))
                    .body(axum::body::Body::empty())
                    .unwrap();
                router.oneshot(req).await.unwrap().status()
            }
        };

        assert_eq!(check_from("10.9.8.7").await, StatusCode::FORBIDDEN);

        // Allow 10.9.8.7 in config.toml and hot-reload via /reload/proxy.
        std::fs::write(
            &path,
            "[ami]\nallows = [\"127.0.0.1\", \"10.9.8.7\"]\n[proxy]\naddr = \"0.0.0.0\"\n",
        )
        .unwrap();
        let (code, body) = send_ami(
            &router,
            axum::http::Method::POST,
            "/ami/v1/reload/proxy",
            None,
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert!(
            body["message"].as_str().is_some_and(|m| m.contains("ami")),
            "{body}"
        );
        assert_eq!(check_from("10.9.8.7").await, StatusCode::OK);

        // Revoke 10.9.8.7 and hot-reload again.
        std::fs::write(
            &path,
            "[ami]\nallows = [\"127.0.0.1\"]\n[proxy]\naddr = \"0.0.0.0\"\n",
        )
        .unwrap();
        let (code, _) = send_ami(
            &router,
            axum::http::Method::POST,
            "/ami/v1/reload/proxy",
            None,
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(check_from("10.9.8.7").await, StatusCode::FORBIDDEN);

        app.token().cancel();
    }

    /// `GET /ami/v1/reload` lists the sections; `POST /ami/v1/reload` runs the
    /// unified pipeline with per-section outcomes (all / subset / unknown id)
    /// and reports an honest overall status.
    #[tokio::test]
    async fn ami_unified_reload_pipeline_lifecycle() {
        let (_log_guard, _layer) = crate::log_reload::TestLogFilterGuard::install(
            crate::log_reload::LevelSpec::configured(None),
            None,
        );
        let _trust_guard =
            crate::handler::middleware::clientaddr::TrustForwardedHeadersGuard::set(false);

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
        let router = ami_router(app.clone()).with_state(app.clone());

        // 1. GET lists core sections (recording + platform included).
        let (code, body) = send_ami(&router, axum::http::Method::GET, "/ami/v1/reload", None, &[]).await;
        assert_eq!(code, StatusCode::OK);
        let ids: Vec<&str> = body["sections"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["id"].as_str())
            .collect();
        for expected in ["trunks", "routes", "acl", "recording", "platform"] {
            assert!(ids.contains(&expected), "{ids:?}");
        }
        let platform = body["sections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "platform")
            .unwrap();
        assert_eq!(platform["class"], "hot");

        // 2. Explicit core-section subset: all ok, details stable.
        let (code, body) = send_ami(
            &router,
            axum::http::Method::POST,
            "/ami/v1/reload",
            Some(serde_json::json!({
                "sections": ["trunks", "routes", "acl", "recording", "platform"]
            })),
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["status"], "ok");
        let entries = body["sections"].as_array().unwrap();
        assert_eq!(entries.len(), 5);
        for entry in entries {
            assert_eq!(entry["status"], "ok", "{entry}");
        }
        // Per-section detail survived the pipeline (metrics etc.).
        let trunks = entries.iter().find(|s| s["id"] == "trunks").unwrap();
        assert!(trunks["details"]["trunks_reloaded"].is_u64());
        let platform = entries.iter().find(|s| s["id"] == "platform").unwrap();
        assert_eq!(platform["details"]["log_level"]["active"], "info");

        // 3. Empty body = every known section (core + addon ids listed by GET).
        let (code, body) = send_ami(
            &router,
            axum::http::Method::POST,
            "/ami/v1/reload",
            None,
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert!(
            body["status"].as_str().is_some_and(|s| s == "ok" || s == "partial"),
            "{body}"
        );
        let run_ids: Vec<&str> = body["sections"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["id"].as_str())
            .collect();
        for expected in ["trunks", "routes", "acl", "recording", "platform", "queue"] {
            assert!(run_ids.contains(&expected), "{run_ids:?}");
        }

        // 3. Subset selection runs exactly the requested sections.
        let (code, body) = send_ami(
            &router,
            axum::http::Method::POST,
            "/ami/v1/reload",
            Some(serde_json::json!({"sections": ["recording"]})),
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["status"], "ok");
        let run = body["sections"].as_array().unwrap();
        assert_eq!(run.len(), 1);
        assert_eq!(run[0]["id"], "recording");
        assert_eq!(run[0]["status"], "ok");
        assert!(run[0]["details"]["recorder_path"].is_string());

        // 4. Unknown section → error entry, overall "error"; other sections
        //    still apply when mixed (partial).
        let (code, body) = send_ami(
            &router,
            axum::http::Method::POST,
            "/ami/v1/reload",
            Some(serde_json::json!({"sections": ["nope"]})),
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["status"], "error");
        assert_eq!(body["sections"][0]["id"], "nope");
        assert_eq!(body["sections"][0]["status"], "error");

        let (code, body) = send_ami(
            &router,
            axum::http::Method::POST,
            "/ami/v1/reload",
            Some(serde_json::json!({"sections": ["acl", "nope"]})),
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["status"], "partial");
        assert_eq!(body["sections"][0]["status"], "ok");
        assert_eq!(body["sections"][1]["status"], "error");

        // 5. Body with unknown fields is rejected (strict contract).
        let (code, _) = send_ami(
            &router,
            axum::http::Method::POST,
            "/ami/v1/reload",
            Some(serde_json::json!({"wat": true})),
            &[],
        )
        .await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);

        app.token().cancel();
    }
}

#[cfg(test)]
mod cluster_userdata_tests {
    use super::*;

    /// The cluster read terminal answers for a session this node hosts, and
    /// only for such a session: a node answering an empty object for somebody
    /// else's session wins an owner-routed fan-out against the node actually
    /// hosting it (vendor review of c2e93d18, item 1). "Hosted, no object" is
    /// a different fact and still reads as an empty object, and "hosted" means
    /// the same thing for the read as it already did for the write.
    #[test]
    fn get_answers_only_for_a_session_hosted_here() {
        let gateway: RwiGatewayRef = std::sync::Arc::new(parking_lot::RwLock::new(
            crate::rwi::RwiGateway::new(),
        ));

        // Never hosted here: the write already says not found; so does the read.
        let (status, _) = apply_userdata_set_local(&gateway, "never-here", serde_json::json!({}));
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = apply_userdata_get_local(&gateway, "never-here");
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Hosted, nothing written yet: an empty object is the true answer.
        gateway
            .write()
            .meta_store
            .insert("hosted-1".to_string(), crate::rwi::proto::CallMeta::default());
        let (status, body) = apply_userdata_get_local(&gateway, "hosted-1");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"], serde_json::json!({}));

        // Hosted, with an object.
        let object = serde_json::json!({"kz_GVPID": "g-1"});
        gateway
            .write()
            .set_user_data(&"hosted-1".to_string(), object.as_object().unwrap().clone())
            .unwrap();
        let (status, body) = apply_userdata_get_local(&gateway, "hosted-1");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"], object);

        // The session ended and its meta is gone: not found again.
        gateway.write().meta_store.remove("hosted-1");
        let (status, _) = apply_userdata_get_local(&gateway, "hosted-1");
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Adopted root-key leg on a peer node must not answer 200 on peer
        // fan-out (the root's userdata lives on the home node).
        gateway.write().meta_store.insert(
            "adopted-1".to_string(),
            crate::rwi::proto::CallMeta {
                session_id: Some("adopted-1".to_string()),
                child_leg_role: Some("agent".to_string()),
                ..Default::default()
            },
        );
        gateway.write().install_dispatch_snapshot(
            &"adopted-1".to_string(),
            "priv-1",
            serde_json::json!({"agent_side": true}),
        );
        let (status, _) = apply_userdata_get_local(&gateway, "adopted-1");
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
