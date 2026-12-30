use crate::console::{ConsoleState, middleware::AuthRequired};
use crate::proxy::active_call_registry::ActiveProxyCallRegistry;
use crate::proxy::proxy_call::sip_session::SessionSnapshot;
use crate::rwi::SetUserDataError;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

const DEFAULT_ACTIVE_CALL_LIMIT: usize = 50;
const MAX_ACTIVE_CALL_LIMIT: usize = 500;

pub fn urls() -> Router<Arc<ConsoleState>> {
    Router::new()
        .route("/calls/active", get(list_active_calls))
        .route("/calls/active/{session_id}", get(show_active_call))
        .route(
            "/calls/active/{session_id}/commands",
            post(dispatch_call_command),
        )
        .route(
            "/calls/active/{session_id}/userdata",
            put(set_call_userdata).get(get_call_userdata),
        )
}

pub fn api_urls() -> Router<Arc<ConsoleState>> {
    urls()
}

#[derive(Default, Deserialize)]
pub struct ActiveCallListQuery {
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum CallCommandPayload {
    Hangup {
        reason: Option<String>,
        code: Option<u16>,
        initiator: Option<String>,
    },
    #[serde(alias = "accept")]
    Accept {
        callee: Option<String>,
        sdp: Option<String>,
    },
    Transfer {
        target: String,
        #[serde(default)]
        attended: Option<bool>,
    },
    Hold {
        #[serde(default)]
        leg_id: Option<String>,
    },
    Unhold {
        #[serde(default)]
        leg_id: Option<String>,
    },
    SendDtmf {
        digits: String,
        #[serde(default)]
        leg_id: Option<String>,
    },
    Mute {
        track_id: String,
    },
    Unmute {
        track_id: String,
    },
    Play {
        source: ConsoleMediaSource,
        #[serde(default)]
        leg_id: Option<String>,
        #[serde(default)]
        interrupt_on_dtmf: bool,
        #[serde(default)]
        loop_playback: bool,
    },
    StopPlayback {
        #[serde(default)]
        leg_id: Option<String>,
    },
    StartRecording {
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        format: Option<String>,
    },
    StopRecording,
    PauseRecording,
    ResumeRecording,
    /// Explicitly start enabled inspection; idempotent when already running.
    StartQualityCheck,
    /// Explicitly stop inspection; independent of subtitle subscriptions.
    StopQualityCheck,
}

impl CallCommandPayload {
    pub fn action_name(&self) -> &'static str {
        match self {
            Self::Hangup { .. } => "hangup",
            Self::Accept { .. } => "accept",
            Self::Transfer { .. } => "transfer",
            Self::Hold { .. } => "hold",
            Self::Unhold { .. } => "unhold",
            Self::SendDtmf { .. } => "send_dtmf",
            Self::Mute { .. } => "mute",
            Self::Unmute { .. } => "unmute",
            Self::Play { .. } => "play",
            Self::StopPlayback { .. } => "stop_playback",
            Self::StartRecording { .. } => "start_recording",
            Self::StopRecording => "stop_recording",
            Self::PauseRecording => "pause_recording",
            Self::ResumeRecording => "resume_recording",
            Self::StartQualityCheck => "start_quality_check",
            Self::StopQualityCheck => "stop_quality_check",
        }
    }
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConsoleMediaSource {
    File { path: String },
    Url { url: String },
    Silence,
    Tone { frequency: u32, duration_ms: u32 },
}

pub async fn list_active_calls(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    Query(query): Query<ActiveCallListQuery>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "callcontrol", "read").await {
        return resp;
    }
    list_active_calls_inner(&state, &query).await
}

pub async fn show_active_call(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "callcontrol", "read").await {
        return resp;
    }
    show_active_call_inner(&state, &session_id).await
}

pub async fn dispatch_call_command(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    AxumPath(session_id): AxumPath<String>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<CallCommandPayload>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "callcontrol", "command").await {
        return resp;
    }
    let action = payload.action_name();
    tracing::info!(
        audit_event = "call_command",
        action = action,
        session_id = %session_id,
        source = "console_api",
        operator = %user.username,
        result = "received",
        "Call command received"
    );
    dispatch_call_command_inner(&state, &session_id, payload, &user.username, &headers).await
}

pub async fn list_active_calls_inner(
    state: &Arc<ConsoleState>,
    query: &ActiveCallListQuery,
) -> Response {
    let limit = query
        .limit
        .unwrap_or(DEFAULT_ACTIVE_CALL_LIMIT)
        .clamp(1, MAX_ACTIVE_CALL_LIMIT);

    let mut all_entries: Vec<serde_json::Value> = Vec::new();

    if let Some(server) = state.sip_server() {
        let registry = server.active_call_registry.clone();
        let entries = registry.list_recent(limit);
        for entry in entries {
            let session_id = entry.session_id.clone();
            all_entries.push(json!({
                "node": "local",
                "meta": entry,
                "state": snapshot_for(&registry, &session_id),
            }));
        }
    }

    #[cfg(feature = "commerce")]
    {
        let peer_entries = fetch_peer_calls(state, limit).await;
        all_entries.extend(peer_entries);
    }

    all_entries.sort_by(|a, b| {
        let ts_a = a
            .get("meta")
            .and_then(|m| m.get("started_at"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let ts_b = b
            .get("meta")
            .and_then(|m| m.get("started_at"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        ts_b.cmp(ts_a)
    });
    all_entries.truncate(limit);

    Json(json!({ "data": all_entries })).into_response()
}

pub async fn show_active_call_inner(state: &Arc<ConsoleState>, session_id: &str) -> Response {
    if let Some(server) = state.sip_server() {
        let registry = server.active_call_registry.clone();

        if let Some(handle) = registry.get_handle(session_id) {
            return Json(json!({ "data": json!({
                "node": server.cluster_self_addr.as_ref().map(|addr| addr.to_string())
                    .unwrap_or_else(|| "local".to_string()),
                "meta": registry.get(session_id),
                "state": handle.snapshot(),
            }) }))
            .into_response();
        }
    }

    #[cfg(feature = "commerce")]
    {
        if let Some(resp) = query_session_from_peers(state, session_id).await {
            return resp;
        }
    }

    (
        StatusCode::NOT_FOUND,
        Json(json!({ "message": "Call not found" })),
    )
        .into_response()
}

pub async fn dispatch_call_command_inner(
    state: &Arc<ConsoleState>,
    session_id: &str,
    payload: CallCommandPayload,
    operator: &str,
    auth_headers: &axum::http::HeaderMap,
) -> Response {
    let action = payload.action_name();

    if let Some(server) = state.sip_server() {
        let registry = server.active_call_registry.clone();

        if registry.get_handle(session_id).is_some() {
            use crate::call::runtime::dispatch_console_command;

            return match dispatch_console_command(&registry, session_id, payload) {
                Ok(result) => {
                    if result.success {
                        tracing::info!(
                            audit_event = "call_command",
                            action = action,
                            session_id = %session_id,
                            source = "console_api",
                            operator = %operator,
                            result = "success",
                            "Command dispatched locally"
                        );
                        let mut resp = json!({ "message": "Command dispatched" });
                        if let Some(data) = result.data {
                            resp.as_object_mut().unwrap().insert("data".into(), data);
                        }
                        Json(resp).into_response()
                    } else {
                        tracing::info!(
                            audit_event = "call_command",
                            action = action,
                            session_id = %session_id,
                            source = "console_api",
                            operator = %operator,
                            result = "failure",
                            message = %result.message.as_deref().unwrap_or(""),
                            "Command failed"
                        );
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "message": result.message })),
                        )
                            .into_response()
                    }
                }
                Err(e) => {
                    tracing::info!(
                        audit_event = "call_command",
                        action = action,
                        session_id = %session_id,
                        source = "console_api",
                        operator = %operator,
                        result = "failure",
                        message = %e,
                        "Failed to deliver command"
                    );
                    (
                        StatusCode::CONFLICT,
                        Json(json!({ "message": format!("Failed to deliver command: {}", e) })),
                    )
                        .into_response()
                }
            };
        }
    }

    // 1.5 Rolling handover: calls held by the draining predecessor never
    // enter this process's active_call_registry — the successor's manifest
    // knows them. Forward to the predecessor's loopback management listener
    // (which serves the full console router for its live resources). Mirrors
    // the AMI predecessor-forward middleware; a gate-passed forward failure
    // answers 503 (the call IS alive there) — never a misleading 404.
    {
        let payload_value = serde_json::to_value(&payload).ok();
        if let (Some(app), Some(payload_value)) = (state.app_state(), payload_value) {
            match crate::rolling::maybe_forward_console_command_to_predecessor(
                &app,
                session_id,
                auth_headers,
                &payload_value,
            )
            .await
            {
                crate::rolling::ConsoleForwardOutcome::Forwarded(resp) => {
                    tracing::info!(
                        audit_event = "call_command",
                        action = action,
                        session_id = %session_id,
                        source = "console_api",
                        operator = %operator,
                        result = "forwarded_predecessor",
                        "Command forwarded to the rolling predecessor"
                    );
                    return resp;
                }
                crate::rolling::ConsoleForwardOutcome::Unreachable(e) => {
                    tracing::warn!(
                        audit_event = "call_command",
                        action = action,
                        session_id = %session_id,
                        source = "console_api",
                        operator = %operator,
                        result = "predecessor_unreachable",
                        error = %e,
                        "rolling predecessor holds this call but is unreachable"
                    );
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({ "message": format!(
                            "call '{session_id}' is held by the rolling predecessor but is unreachable: {e}"
                        ) })),
                    )
                        .into_response();
                }
                crate::rolling::ConsoleForwardOutcome::NotApplicable => {}
            }
        }
    }

    // 2. Cluster: locate the node hosting the session and dispatch there.
    // (Previously `#[cfg(feature = "commerce")]`-gated — owner routing is
    // required on EVERY cluster build: CC builds route console control
    // commands too. A locate failure answers 503/502, never a misleading
    // local "call not found".)
    if let Some(peers) = get_cluster_peers(state).filter(|p| !p.is_empty()) {
        if let Some(server) = state.sip_server() {
            let self_node_id = server.cluster_self_addr.as_ref().map(|a| a.to_string());
            let ami_path = get_ami_path(state);
            let client = state.http_client().clone();
            let payload_value = match serde_json::to_value(&payload) {
                Ok(v) => v,
                Err(e) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "message": format!("payload not serializable: {e}") })),
                    )
                        .into_response();
                }
            };
            let op = crate::proxy::cluster_forward::ConsoleCommandOp {
                payload: payload_value,
            };
            match crate::proxy::cluster_forward::routed_op_on_owner(
                &server.forward_registry,
                &peers,
                self_node_id.as_deref(),
                &ami_path,
                &client,
                session_id,
                &op,
                crate::proxy::cluster_forward::CLUSTER_FORWARD_TIMEOUT,
            )
            .await
            {
                crate::proxy::cluster_forward::OwnerOpOutcome::Applied(status, body) => {
                    tracing::info!(
                        audit_event = "call_command",
                        action = action,
                        session_id = %session_id,
                        source = "console_api",
                        operator = %operator,
                        result = "forwarded",
                        "Command forwarded to the owning node"
                    );
                    return (status, Json(body)).into_response();
                }
                crate::proxy::cluster_forward::OwnerOpOutcome::RegistryUnavailable(e) => {
                    tracing::warn!(
                        audit_event = "call_command",
                        action = action,
                        session_id = %session_id,
                        error = %e,
                        "call command: session registry unavailable — the call may be alive on a peer"
                    );
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({ "message": format!(
                            "session registry unavailable, cannot locate call '{session_id}': {e}"
                        ) })),
                    )
                        .into_response();
                }
                crate::proxy::cluster_forward::OwnerOpOutcome::OwnerUnreachable => {
                    tracing::warn!(
                        audit_event = "call_command",
                        action = action,
                        session_id = %session_id,
                        "call command: owner node unreachable — the call may be alive on a peer"
                    );
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({ "message": format!(
                            "owner node for call '{session_id}' is unreachable"
                        ) })),
                    )
                        .into_response();
                }
                // Owner == this node (stale record) or the call exists nowhere
                // → fall through to the local 404.
                crate::proxy::cluster_forward::OwnerOpOutcome::ApplyLocally
                | crate::proxy::cluster_forward::OwnerOpOutcome::UnknownCall => {}
            }
        }
    }

    tracing::info!(
        audit_event = "call_command",
        action = action,
        session_id = %session_id,
        source = "console_api",
        operator = %operator,
        result = "not_found",
        "Call not found locally or on peers"
    );

    (
        StatusCode::NOT_FOUND,
        Json(json!({ "message": "Call not found" })),
    )
        .into_response()
}

fn snapshot_for(
    registry: &Arc<ActiveProxyCallRegistry>,
    session_id: &str,
) -> Option<SessionSnapshot> {
    registry
        .get_handle(session_id)
        .and_then(|handle| handle.snapshot())
}

// ── Session user data ────────────────────────────────────────────────────

/// Where a userdata operation for `session_id` should execute.
enum UserdataRoute {
    /// Apply on this node (session hosted here, or clustering disabled).
    Local,
    /// A peer answered — pass its response through unchanged.
    Forwarded(Response),
    /// The session is not hosted here and its owner cannot be located or
    /// reached.  Deliberately NOT a local 404: a locate failure must not
    /// masquerade as "call not found" — the call is likely alive on a peer
    /// and the operation is retryable (502/503).
    RemoteError(Response),
}

/// Route a user-data op to the node that hosts `session_id`.
///
/// Resolution order (loop-safe — see the invariants on
/// [`crate::proxy::cluster_forward::routed_op_on_owner`]):
/// 1. Session hosted here → [`UserdataRoute::Local`].
/// 2. Cluster disabled → [`UserdataRoute::Local`] (single-node: the session
///    is always here).
/// 3. Registry resolves the owner → targeted single-cast to that node's
///    terminal `cluster/{set,get}_userdata` endpoint (those never re-resolve,
///    so a forwarded request cannot loop); fan-out stays as a bounded
///    last-resort for stale node ids.
/// 4. Registry resolves the owner to THIS node (stale record) →
///    [`UserdataRoute::Local`]; the local apply terminates with the real
///    answer (success or 404).
async fn route_userdata_to_owner(
    state: &ConsoleState,
    session_id: &str,
    payload: &serde_json::Value,
    read: bool,
) -> UserdataRoute {
    let Some(peers) = get_cluster_peers(state).filter(|p| !p.is_empty()) else {
        return UserdataRoute::Local;
    };
    let Some(server) = state.sip_server() else {
        return UserdataRoute::Local;
    };
    if server.active_call_registry.get_handle(session_id).is_some() {
        // A hit is this node's business only when the local session IS the
        // root session. An ADOPTED leg (a queue dispatch that took the root's
        // id on a foreign node) shares the id but not the data ownership:
        // answering here would serve the leg's view and store leg-side
        // writes under the root's key, replicating them over the home node's
        // object (review row 3). The root's owner is the peer this registry
        // names below.
        let adopted = server
            .rwi_gateway
            .as_ref()
            .and_then(|gateway| gateway.read().meta_store.get_sync(session_id))
            .is_some_and(|meta| meta.is_adopted_root_key(session_id));
        if !adopted {
            return UserdataRoute::Local;
        }
    }

    let ami_path = get_ami_path(state);
    let client = state.http_client().clone();
    let self_node_id = server.cluster_self_addr.as_ref().map(|a| a.to_string());
    let op = if read {
        crate::proxy::cluster_forward::UserdataOp::Get
    } else {
        crate::proxy::cluster_forward::UserdataOp::Set(payload.clone())
    };
    let outcome = crate::proxy::cluster_forward::routed_op_on_owner(
        &server.forward_registry,
        &peers,
        self_node_id.as_deref(),
        &ami_path,
        &client,
        session_id,
        &op,
        crate::proxy::cluster_forward::USERDATA_FORWARD_TIMEOUT,
    )
    .await;

    match outcome {
        crate::proxy::cluster_forward::OwnerOpOutcome::ApplyLocally | crate::proxy::cluster_forward::OwnerOpOutcome::UnknownCall => {
            if matches!(outcome, crate::proxy::cluster_forward::OwnerOpOutcome::UnknownCall) {
                // The registry has no record.  Most often the call ended; but
                // when the owning node could not register (DB degraded) this
                // masks a live call.  Make that case visible to operators.
                tracing::warn!(
                    session_id,
                    peers = peers.len(),
                    "userdata op: session not in registry and not local — answering 404 (registry row may be missing if cluster registration degraded)"
                );
            }
            UserdataRoute::Local
        }
        crate::proxy::cluster_forward::OwnerOpOutcome::Applied(status, body) => {
            UserdataRoute::Forwarded((status, Json(body)).into_response())
        }
        crate::proxy::cluster_forward::OwnerOpOutcome::RegistryUnavailable(e) => UserdataRoute::RemoteError(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "message": format!(
                    "session registry unavailable, cannot locate call '{session_id}': {e}"
                ) })),
            )
                .into_response(),
        ),
        crate::proxy::cluster_forward::OwnerOpOutcome::OwnerUnreachable => UserdataRoute::RemoteError(
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "message": format!(
                    "owner node for call '{session_id}' is unreachable"
                ) })),
            )
                .into_response(),
        ),
    }
}

/// Replace the whole user data object of an active call session.
///
/// Body must be a JSON object (replace-all semantics). The value is stored on
/// the RWI gateway keyed by `session_id`, attached to every subsequent
/// call-scoped RWI event under `user_data` (a `call_userdata_updated` event
/// announces the change), and persisted into the CDR `metadata["user_data"]`.
pub async fn set_call_userdata(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    AxumPath(session_id): AxumPath<String>,
    Json(payload): Json<serde_json::Value>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "callcontrol", "command").await {
        return resp;
    }
    match route_userdata_to_owner(&state, &session_id, &payload, false).await {
        UserdataRoute::Forwarded(resp) | UserdataRoute::RemoteError(resp) => resp,
        UserdataRoute::Local => set_call_userdata_inner(&state, &session_id, payload, &user.username),
    }
}

pub fn set_call_userdata_inner(
    state: &Arc<ConsoleState>,
    session_id: &str,
    payload: serde_json::Value,
    operator: &str,
) -> Response {
    let data = match payload {
        serde_json::Value::Object(map) => map,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "message": "user data must be a JSON object" })),
            )
                .into_response();
        }
    };

    let Some(server) = state.sip_server() else {
        tracing::info!(
            audit_event = "call_userdata_update",
            session_id = %session_id,
            source = "console_api",
            operator = %operator,
            result = "not_found",
            "User data update: call not found"
        );
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": "Call not found" })),
        )
            .into_response();
    };
    if server.active_call_registry.get_handle(session_id).is_none() {
        tracing::info!(
            audit_event = "call_userdata_update",
            session_id = %session_id,
            source = "console_api",
            operator = %operator,
            result = "not_found",
            "User data update: call not found"
        );
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": "Call not found" })),
        )
            .into_response();
    }

    let Some(ref gateway) = server.rwi_gateway else {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "message": "RWI gateway is not available" })),
        )
            .into_response();
    };

    let mut gw = gateway.write();
    match gw.set_user_data(&session_id.to_string(), data) {
        Ok(()) => {
            let stored = serde_json::Value::Object(gw.get_user_data(&session_id.to_string()));
            drop(gw);
            tracing::info!(
                audit_event = "call_userdata_update",
                session_id = %session_id,
                source = "console_api",
                operator = %operator,
                result = "success",
                "User data updated"
            );
            Json(json!({ "message": "User data updated", "data": stored })).into_response()
        }
        Err(e) => {
            drop(gw);
            let (status, message) = match e {
                SetUserDataError::SessionNotFound => {
                    (StatusCode::NOT_FOUND, "Call not found".to_string())
                }
                SetUserDataError::TooLarge { size } => (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!(
                        "User data too large: {} bytes (max {})",
                        size,
                        crate::rwi::MAX_USER_DATA_BYTES
                    ),
                ),
                SetUserDataError::AdoptedLegKey => (
                    StatusCode::CONFLICT,
                    "The call id addresses an adopted leg's root: write the root's user data \
                     on its home node"
                        .to_string(),
                ),
            };
            tracing::info!(
                audit_event = "call_userdata_update",
                session_id = %session_id,
                source = "console_api",
                operator = %operator,
                result = "failure",
                message = %message,
                "User data update rejected"
            );
            (status, Json(json!({ "message": message }))).into_response()
        }
    }
}

/// Read the whole user data object of an active call session.
pub async fn get_call_userdata(
    State(state): State<Arc<ConsoleState>>,
    AuthRequired(user): AuthRequired,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    if let Err(resp) = state.require_permission(&user, "callcontrol", "read").await {
        return resp;
    }
    match route_userdata_to_owner(&state, &session_id, &serde_json::Value::Null, true).await {
        UserdataRoute::Forwarded(resp) | UserdataRoute::RemoteError(resp) => resp,
        UserdataRoute::Local => get_call_userdata_local(&state, &session_id),
    }
}

/// Local read path — the session is hosted on this node (or clustering is
/// disabled).
fn get_call_userdata_local(state: &Arc<ConsoleState>, session_id: &str) -> Response {
    let Some(server) = state.sip_server() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": "Call not found" })),
        )
            .into_response();
    };
    if server
        .active_call_registry
        .get_handle(session_id)
        .is_none()
    {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": "Call not found" })),
        )
            .into_response();
    }

    let Some(ref gateway) = server.rwi_gateway else {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "message": "RWI gateway is not available" })),
        )
            .into_response();
    };

    let gw = gateway.read();
    if gw
        .meta_store
        .get_sync(session_id)
        .is_some_and(|meta| meta.is_adopted_root_key(session_id))
    {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "message": "The call id addresses an adopted leg's root: read the root's user data on its owning node"
            })),
        )
            .into_response();
    }

    let data = gw.get_user_data(&session_id.to_string());
    Json(json!({ "data": serde_json::Value::Object(data) })).into_response()
}

/// Cluster peers configured on this node, if clustering is enabled.
///
/// Not `commerce`-gated: session user-data forwarding must work on
/// contact-center builds, which do not enable the `commerce` feature.
fn get_cluster_peers(state: &ConsoleState) -> Option<Vec<crate::config::ClusterPeer>> {
    state
        .app_state()
        .and_then(|app| app.config().cluster.as_ref().map(|c| c.peers.clone()))
}

fn get_ami_path(state: &ConsoleState) -> String {
    state
        .app_state()
        .map(|app| {
            app.config()
                .proxy
                .ami_path
                .clone()
                .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string())
        })
        .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string())
}

#[cfg(feature = "commerce")]
async fn query_session_from_peers(state: &ConsoleState, session_id: &str) -> Option<Response> {
    let peers = get_cluster_peers(state)?;
    if peers.is_empty() {
        return None;
    }
    let Some(server) = state.sip_server() else {
        return None;
    };

    let ami_path = get_ami_path(state);
    let client = state.http_client().clone();
    let self_node_id = server.cluster_self_addr.as_ref().map(|a| a.to_string());

    match crate::proxy::cluster_forward::routed_op_on_owner(
        &server.forward_registry,
        &peers,
        self_node_id.as_deref(),
        &ami_path,
        &client,
        session_id,
        &crate::proxy::cluster_forward::ShowSessionOp,
        crate::proxy::cluster_forward::CLUSTER_FORWARD_TIMEOUT,
    )
    .await
    {
        crate::proxy::cluster_forward::OwnerOpOutcome::Applied(status, body) => {
            Some((status, Json(body)).into_response())
        }
        _ => None,
    }
}

#[cfg(feature = "commerce")]
async fn fetch_peer_calls(state: &ConsoleState, limit: usize) -> Vec<serde_json::Value> {
    let peers = match get_cluster_peers(state) {
        Some(p) if !p.is_empty() => p,
        _ => return Vec::new(),
    };

    let ami_path = get_ami_path(state);
    let client = state.http_client().clone();
    let mut handles: Vec<tokio::task::JoinHandle<Vec<serde_json::Value>>> = Vec::new();

    for peer in &peers {
        let url = format!(
            "{}/cluster/list_calls?limit={}",
            crate::proxy::cluster_forward::peer_ami_base(peer, &ami_path),
            limit
        );
        let client = client.clone();
        let peer_label = format!("{}:{}", peer.addr, peer.sip_port);

        handles.push(tokio::spawn(async move {
            match crate::proxy::cluster_forward::forward_json(
                &client,
                &url,
                reqwest::Method::GET,
                None,
            )
            .await {
                Some((_, body)) => {
                    if let Some(data) = body.get("data").and_then(|d| d.as_array()) {
                        return data
                            .iter()
                            .map(|item| {
                                let mut item = item.clone();
                                if let Some(obj) = item.as_object_mut() {
                                    obj.insert(
                                        "node".to_string(),
                                        serde_json::Value::String(peer_label.clone()),
                                    );
                                }
                                item
                            })
                            .collect();
                    }
                    Vec::new()
                }
                None => Vec::new(),
            }
        }));
    }

    let mut results = Vec::new();
    for handle in handles {
        if let Ok(entries) = handle.await {
            results.extend(entries);
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::active_call_registry::{ActiveProxyCallEntry, ActiveProxyCallStatus};
    use crate::proxy::proxy_call::sip_session::SipSessionHandle;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn active_call_read_identifies_the_node_that_holds_the_call() {
        let app = crate::app::AppStateBuilder::new().with_config(crate::config::Config {
            database_url: "sqlite::memory:".into(), ..Default::default()
        }).with_skip_sip_bind().build().await.unwrap();
        let state = ConsoleState::initialize(app.db().clone(), crate::config::ConsoleConfig::default(), None)
            .await.unwrap();
        state.set_sip_server(Some(app.sip_server().inner.clone()));
        let registry = &app.sip_server().inner.active_call_registry;
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        registry.upsert(ActiveProxyCallEntry {
            session_id: "owner-call".into(), caller: None, callee: None,
            direction: "inbound".into(), started_at: chrono::Utc::now(), answered_at: None,
            status: ActiveProxyCallStatus::Talking,
        }, SipSessionHandle::new_for_test("owner-call", tx));
        let response = show_active_call_inner(&state, "owner-call").await;
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap();
        assert_eq!(body["data"]["meta"]["session_id"], "owner-call");
        assert_eq!(body["data"]["node"], "local", "single-node owner must be explicit");
        app.token().cancel();
    }

    /// A node that only hosts an ADOPTED leg (a queue dispatch that took the
    /// root's id on a foreign node) must not answer root-keyed userdata ops
    /// locally: the root's data belongs to its home node, and a local write
    /// would replicate the leg's view over the home node's object (review
    /// row 3). The op routes to the registry-named owner instead.
    #[tokio::test]
    async fn userdata_ops_for_an_adopted_leg_route_to_the_owner_node() {
        let app = crate::app::AppStateBuilder::new().with_config(crate::config::Config {
            database_url: "sqlite::memory:".into(),
            cluster: Some(crate::config::ClusterConfig {
                // Unbound loopback ports: connection refused, never a hang.
                peers: vec![crate::config::ClusterPeer {
                    addr: "127.0.0.1".to_string(),
                    sip_port: 1,
                    ami_port: 1,
                }],
                session_registry_backend: "memory".into(),
                ..Default::default()
            }),
            rwi: Some(Default::default()),
            ..Default::default()
        }).with_skip_sip_bind().build().await.unwrap();
        let state = ConsoleState::initialize(app.db().clone(), crate::config::ConsoleConfig::default(), None)
            .await.unwrap();
        state.set_app_state(Some(Arc::downgrade(&app)));
        state.set_sip_server(Some(app.sip_server().inner.clone()));
        let server = &app.sip_server().inner;

        // The adopted leg: live under the root's id on THIS node, meta says
        // child leg of the root.
        const ROOT: &str = "adopted-root-call";
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        server.active_call_registry.upsert(ActiveProxyCallEntry {
            session_id: ROOT.into(), caller: None, callee: None,
            direction: "inbound".into(), started_at: chrono::Utc::now(), answered_at: None,
            status: ActiveProxyCallStatus::Talking,
        }, SipSessionHandle::new_for_test(ROOT, tx));
        let gateway = server.rwi_gateway.as_ref().expect("config.rwi wires the gateway");
        gateway.write().meta_store.insert(
            ROOT.to_string(),
            crate::rwi::proto::CallMeta {
                session_id: Some(ROOT.to_string()),
                child_leg_role: Some("agent".to_string()),
                ..Default::default()
            },
        );
        // The shared registry names the PEER as the root's owner.
        server
            .session_registry
            .register(&crate::call::runtime::session_registry::SessionInfo::new(
                ROOT, "127.0.0.1:1",
            ))
            .await
            .unwrap();

        let route = route_userdata_to_owner(&state, ROOT, &serde_json::Value::Null, true).await;
        assert!(
            !matches!(route, UserdataRoute::Local),
            "an adopted leg must not answer root-keyed userdata ops locally"
        );
        // Even if routing falls back to local (e.g. UnknownCall / no peers),
        // the read terminal refuses to leak the adopted leg's snapshot.
        let local_resp = get_call_userdata_local(&state, ROOT);
        assert_eq!(local_resp.status(), StatusCode::CONFLICT);
        app.token().cancel();
    }

    /// The userdata forward budget must fit INSIDE the caller's own timeout
    /// (three seconds in production): a silent owner must not chain a full
    /// single-cast wait plus a full fan-out wait behind it (perf review
    /// A062 — the PUT timed out at 3.001s and still landed 46ms later, the
    /// write result unknown). Silent owner + fan-out against the same peer:
    /// the whole route must come back structured-unavailable well under the
    /// caller's budget.
    #[tokio::test]
    async fn userdata_forward_budget_survives_a_silent_owner() {
        // A peer that accepts the request and never answers — the single-cast
        // wait, then the fan-out probe, both hang on it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_port = listener.local_addr().unwrap().port();
        let silent_path = format!(
            "{}/cluster/get_userdata",
            crate::config::DEFAULT_AMI_PATH
        );
        let app: axum::Router = axum::Router::new().route(
            &silent_path,
            axum::routing::post(|| async {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                axum::http::StatusCode::OK
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let app = crate::app::AppStateBuilder::new().with_config(crate::config::Config {
            database_url: "sqlite::memory:".into(),
            cluster: Some(crate::config::ClusterConfig {
                peers: vec![crate::config::ClusterPeer {
                    addr: "127.0.0.1".to_string(),
                    sip_port: 1,
                    ami_port: silent_port,
                }],
                session_registry_backend: "memory".into(),
                ..Default::default()
            }),
            rwi: Some(Default::default()),
            ..Default::default()
        }).with_skip_sip_bind().build().await.unwrap();
        let state = ConsoleState::initialize(app.db().clone(), crate::config::ConsoleConfig::default(), None)
            .await.unwrap();
        state.set_app_state(Some(Arc::downgrade(&app)));
        state.set_sip_server(Some(app.sip_server().inner.clone()));
        let server = &app.sip_server().inner;

        const CALL: &str = "silent-owner-call";
        server
            .session_registry
            .register(&crate::call::runtime::session_registry::SessionInfo::new(
                CALL,
                "127.0.0.1:1",
            ))
            .await
            .unwrap();

        let started = std::time::Instant::now();
        let route = route_userdata_to_owner(&state, CALL, &serde_json::Value::Null, true).await;
        let elapsed = started.elapsed();
        assert!(
            !matches!(route, UserdataRoute::Local),
            "a non-hosted call must route out, not answer locally"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(2500),
            "the userdata forward budget must answer inside the caller's 3s window, took {elapsed:?}"
        );
        app.token().cancel();
    }
}
