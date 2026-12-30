use crate::call::cookie::TransactionCookie;
use crate::call::domain::{CallCommand, LegId};
use crate::call::sip::ClientDialogGuard;

use crate::call::runtime::ConferenceId;
use crate::call::runtime::ConferenceManager;
use crate::proxy::active_call_registry::ActiveProxyCallRegistry;
use crate::config::RecordingPolicy;
use crate::proxy::proxy_call::sip_session::SipSessionHandle;
use crate::proxy::server::SipServerRef;
use crate::rwi::RwiGatewayRef;
use crate::rwi::session::{
    ConferenceCreateRequest, DtmfCollectRequest, OriginateRequest, QueueEnqueueRequest,
    RecordStartRequest, RwiCommandPayload,
};
use crate::rwi::transfer::TransferController;
use dashmap::DashMap;
use futures::FutureExt;
use std::collections::{HashMap, VecDeque};

use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tracing::{info, warn};

/// Soft cap that triggers opportunistic eviction of expired dedup-cache
/// entries inside [`CommandDeduplicationCache::record`]. Picked generously to
/// avoid any per-command overhead in normal operation while still bounding
/// memory for long-lived sessions.
pub const COMMAND_DEDUP_SOFT_CAP: usize = 256;

#[derive(Clone)]
pub struct CommandDeduplicationCache {
    entries: Arc<DashMap<String, Instant>>,
    ttl: Duration,
}

impl CommandDeduplicationCache {
    pub fn new(ttl_secs: u64) -> Self {
        Self {
            entries: Arc::new(DashMap::new()),
            ttl: Duration::from_secs(ttl_secs),
        }
    }

    pub fn with_default_ttl() -> Self {
        Self::new(60)
    }

    pub fn is_duplicate(&self, action_id: &str) -> bool {
        self.entries
            .get(action_id)
            .is_some_and(|received_at| received_at.elapsed() < self.ttl)
    }

    pub fn record(&self, action_id: String) {
        // Opportunistic GC: when the cache grows past a soft cap, evict expired
        // entries before inserting the new one. Keeps memory bounded for
        // long-lived sessions without adding a background task.
        if self.entries.len() >= COMMAND_DEDUP_SOFT_CAP {
            let now = Instant::now();
            self.entries
                .retain(|_, received_at| now.duration_since(*received_at) < self.ttl);
        }
        self.entries.insert(action_id, Instant::now());
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Clone)]
struct QueueState {
    queue_id: String,
}

pub struct RwiCommandProcessor {
    call_registry: Arc<ActiveProxyCallRegistry>,
    gateway: RwiGatewayRef,
    sip_server: Option<SipServerRef>,
    queue_states: Arc<DashMap<String, QueueState>>,
    /// call_id → recorder file path for recordings started via RWI (either a
    /// mid-call `record.start` or `call.originate` with a `record` option).
    /// The originate task reads this when it emits its CDR so the call record
    /// carries the recording (→ `recording_url`, and the call-record hooks can
    /// emit `recording_metadata_available` / `record_end`).
    record_files: Arc<DashMap<String, String>>,
    conference_manager: Arc<ConferenceManager>,
    // INVARIANT: `transfer_controller` is write-locked exactly once, here at
    // construction. Every other site takes `read()` — including across
    // `.await`s — and is safe only because no writer ever exists afterwards.
    // If you ever add a `write()` path, audit every `read()` site for
    // guard-across-await first (they will self-deadlock: tokio RwLock readers
    // queue behind a pending writer).
    transfer_controller: Arc<RwLock<TransferController>>,
    command_dedup_cache: CommandDeduplicationCache,
    /// Audit trail for operator actions taken through this processor
    /// (supervisor listen/whisper/barge/takeover/stop). Disabled by default;
    /// production entry points chain `with_audit`.
    audit: crate::audit::AuditWriter,
    /// The audited principal for this processor's actions (the RWI token's
    /// configured description, when set).
    audit_actor: Option<String>,
}

/// Removes a REFER NOTIFY subscription from the server-wide subscriber list
/// when dropped, so disconnected WebSocket sessions never leak listeners.
pub struct TransferNotifyListener {
    server: SipServerRef,
    tx: crate::call::domain::ReferNotifyTx,
    cancel: tokio_util::sync::CancellationToken,
}

impl Drop for TransferNotifyListener {
    fn drop(&mut self) {
        // Stop the consumer task; its receiver then drops, closing our sender.
        self.cancel.cancel();
        let server = self.server.clone();
        let tx = self.tx.clone();
        crate::utils::spawn(async move {
            let mut subscribers = server.transfer_notify_subscribers.lock().await;
            subscribers.retain(|s| !s.is_closed() && !s.same_channel(&tx));
        });
    }
}

impl RwiCommandProcessor {
    pub fn new(
        call_registry: Arc<ActiveProxyCallRegistry>,
        gateway: RwiGatewayRef,
        conference_manager: Arc<ConferenceManager>,
    ) -> Self {
        let transfer_controller = Arc::new(RwLock::new(TransferController::with_default_config(
            call_registry.clone(),
            gateway.clone(),
        )));
        Self {
            call_registry,
            gateway,
            sip_server: None,
            queue_states: Arc::new(DashMap::new()),
            record_files: Arc::new(DashMap::new()),
            conference_manager,
            transfer_controller,
            command_dedup_cache: CommandDeduplicationCache::with_default_ttl(),
            audit: crate::audit::AuditWriter::disabled(),
            audit_actor: None,
        }
    }

    /// Audit operator actions taken through this processor on behalf of
    /// `actor` (e.g. the RWI token's description).
    pub fn with_audit(mut self, audit: crate::audit::AuditWriter, actor: Option<String>) -> Self {
        self.audit = audit;
        self.audit_actor = actor;
        self
    }

    pub fn with_sip_server(mut self, server: SipServerRef) -> Self {
        self.sip_server = Some(server.clone());
        self.conference_manager = server.conference_manager.clone();

        let new_controller = TransferController::with_default_config(
            self.call_registry.clone(),
            self.gateway.clone(),
        )
        .with_sip_server(server);
        self.transfer_controller = Arc::new(RwLock::new(new_controller));

        self
    }

    pub fn is_duplicate_action(&self, action_id: &str) -> bool {
        if action_id.is_empty() {
            return false;
        }
        self.command_dedup_cache.is_duplicate(action_id)
    }

    pub fn record_action(&self, action_id: String) {
        if action_id.is_empty() {
            return;
        }
        self.command_dedup_cache.record(action_id);
    }

    pub fn conference_manager(&self) -> Arc<ConferenceManager> {
        self.conference_manager.clone()
    }

    /// Register this processor as a subscriber for transfer result events from
    /// `SipSession` and spawn a background task to feed them into the
    /// `TransferController`.
    ///
    /// Returns a guard that removes the subscription and stops the task when
    /// dropped, so a disconnected WebSocket never leaks a listener.
    pub async fn register_transfer_notify_listener(&self) -> Option<TransferNotifyListener> {
        let server = self.sip_server.clone()?;
        let (tx, mut rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::call::domain::ReferNotifyEvent>();
        {
            let mut subscribers = server.transfer_notify_subscribers.lock().await;
            // Opportunistically prune dead (disconnected) subscribers so the
            // vec stays bounded across many connect/disconnect cycles.
            subscribers.retain(|tx| !tx.is_closed());
            subscribers.push(tx.clone());
        }

        let controller = self.transfer_controller.clone();
        let cancel = tokio_util::sync::CancellationToken::new();
        let task_cancel = cancel.clone();
        crate::utils::spawn(async move {
            loop {
                tokio::select! {
                    _ = task_cancel.cancelled() => break,
                    event = rx.recv() => {
                        let Some(event) = event else { break };
                        let c = controller.read().await;
                        match event.event_type {
                            crate::call::domain::ReferNotifyEventType::ReferResponse => {
                                c.handle_refer_response_by_call_id(&event.call_id, event.sip_status)
                                    .await;
                            }
                            crate::call::domain::ReferNotifyEventType::Notify => {
                                c.handle_notify_by_call_id(&event.call_id, event.sip_status)
                                    .await;
                            }
                        }
                    }
                }
            }
        });

        Some(TransferNotifyListener { server, tx, cancel })
    }

    /// Try the unified session-runtime path (`rwi_to_call_command` adapter →
    /// `CallCommand`) for the simple session-scoped subset.
    ///
    /// Returns `None` when the command is not session-dispatchable — the
    /// processor's own handlers own everything else (orchestration over
    /// several sessions, queue/conference/transfer state, event-emitting
    /// wrappers like `call_hold`). See `call/adapters/rwi_adapter.rs` for the
    /// layering contract; the split is intentional, not transitional.
    fn dispatch_unified_command(
        &self,
        call_id: &str,
        command: RwiCommandPayload,
    ) -> Option<Result<CommandResult, CommandError>> {
        use crate::call::runtime::{CommandFailureKind, dispatch_rwi_command};

        match dispatch_rwi_command(&self.call_registry, Some(call_id), command) {
            Ok(result) => {
                if result.success {
                    Some(Ok(CommandResult::Success))
                } else {
                    let msg = result
                        .message
                        .unwrap_or_else(|| "command failed".to_string());

                    match result.failure_kind {
                        // Not convertible to the unified path — let the
                        // legacy handler deal with it.
                        Some(CommandFailureKind::NotSupported) => None,
                        Some(CommandFailureKind::SessionNotFound) => {
                            Some(Err(CommandError::CallNotFound(call_id.to_string())))
                        }
                        Some(CommandFailureKind::MediaDenied)
                        | Some(CommandFailureKind::InvalidTarget)
                        | None => Some(Err(CommandError::CommandFailed(msg))),
                    }
                }
            }
            Err(e) => {
                let msg = e.to_string();
                if msg.to_lowercase().contains("not found") {
                    Some(Err(CommandError::CallNotFound(call_id.to_string())))
                } else {
                    Some(Err(CommandError::CommandFailed(msg)))
                }
            }
        }
    }

    pub async fn process_command(
        &self,
        command: RwiCommandPayload,
    ) -> Result<CommandResult, CommandError> {
        // Owner routing: a session-scoped command for a call hosted on a peer
        // must execute THERE.  Loop-safe — the terminal endpoint runs
        // `process_command_local`, which contains no routing code and never
        // forwards (see the contract in `cluster_forward.rs`).
        let routable_call_id = if is_session_scoped_routable(&command) {
            command.dispatch_call_id().map(str::to_string)
        } else {
            None
        };
        // An adopted root-key leg lives in `call_registry` under the root's
        // session id, but its root-keyed userdata belongs to the root's owner
        // node — match `call_control::route_userdata_to_owner` and route it to
        // the owner instead of running locally.
        let adopted_userdata = matches!(
            command,
            RwiCommandPayload::GetUserData { .. } | RwiCommandPayload::SetUserData { .. }
        ) && routable_call_id.as_deref().is_some_and(|call_id| {
            self.gateway
                .read()
                .meta_store
                .get_sync(call_id)
                .is_some_and(|meta| meta.is_adopted_root_key(call_id))
        });
        if let Some(call_id) = routable_call_id
            && (adopted_userdata || self.call_registry.get_handle(&call_id).is_none())
            && self.sip_server.as_ref().is_some_and(|s| !s.cluster_peers.is_empty())
        {
            return self.forward_session_op(&call_id, command).await;
        }
        self.process_command_local(command).await
    }

    /// Forward a session-scoped command to its owner node via the
    /// `/cluster/session_op` envelope, mapping the terminal result back onto
    /// the RWI command result.
    async fn forward_session_op(
        &self,
        call_id: &str,
        command: RwiCommandPayload,
    ) -> Result<CommandResult, CommandError> {
        let command_json = serde_json::to_value(&command).map_err(|e| {
            CommandError::CommandFailed(format!("command not serializable: {e}"))
        })?;
        let op = crate::proxy::cluster_forward::RwiCommandOp {
            command: command_json,
        };
        match self.route_to_owner(call_id, &op).await? {
            RoutedOutcome::Local => self.process_command_local(command).await,
            RoutedOutcome::Forwarded(status, body) => {
                Self::map_envelope_response(call_id, status, body)
            }
        }
    }

    /// Map the terminal `/cluster/session_op` HTTP response onto the RWI
    /// command result. Wire shape (see `ami.rs`):
    /// `{"ok": true, "result": <CommandResult>}` on success,
    /// `{"ok": false, "error": …}` on failure.
    fn map_envelope_response(
        call_id: &str,
        status: reqwest::StatusCode,
        body: serde_json::Value,
    ) -> Result<CommandResult, CommandError> {
        match status {
            reqwest::StatusCode::OK => {
                let result = body.get("result").cloned().unwrap_or(serde_json::Value::Null);
                serde_json::from_value(result).map_err(|e| {
                    CommandError::CommandFailed(format!(
                        "owner returned malformed session_op result: {e}"
                    ))
                })
            }
            reqwest::StatusCode::NOT_FOUND => {
                Err(CommandError::CallNotFound(call_id.to_string()))
            }
            other => {
                let message = body
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("session_op failed")
                    .to_string();
                Err(CommandError::CommandFailed(format!(
                    "owner node answered {other}: {message}"
                )))
            }
        }
    }

    async fn process_command_local(
        &self,
        command: RwiCommandPayload,
    ) -> Result<CommandResult, CommandError> {
        // Commands handled entirely at the processor level (no session dispatch).
        match &command {
            RwiCommandPayload::Originate(req) => {
                return self.originate_call(req.clone()).await;
            }
            RwiCommandPayload::CallHold { call_id, music } => {
                return self.call_hold(call_id, music.clone()).await;
            }
            RwiCommandPayload::CallUnhold { call_id } => {
                return self.call_unhold(call_id).await;
            }
            RwiCommandPayload::QueueEnqueue(req) => {
                return self.queue_enqueue(req.clone()).await;
            }
            RwiCommandPayload::QueueDequeue { call_id } => {
                return self.queue_dequeue(call_id).await;
            }
            RwiCommandPayload::QueueHold { call_id } => {
                return self.queue_hold(call_id).await;
            }
            RwiCommandPayload::QueueUnhold { call_id } => {
                return self.queue_unhold(call_id).await;
            }
            RwiCommandPayload::QueueSetPriority { call_id, priority } => {
                return self.queue_set_priority(call_id, *priority).await;
            }
            RwiCommandPayload::QueueAssignAgent { call_id, agent_id } => {
                return self.queue_assign_agent(call_id, agent_id).await;
            }
            RwiCommandPayload::QueueRequeue {
                call_id,
                queue_id,
                priority,
                skill_groups,
            } => {
                return self
                    .queue_requeue(call_id, queue_id, *priority, skill_groups.clone())
                    .await;
            }
            RwiCommandPayload::RecordStart(req) => {
                return self.record_start(req.clone()).await;
            }
            RwiCommandPayload::RecordPause { call_id } => {
                return self.record_pause(call_id).await;
            }
            RwiCommandPayload::RecordResume { call_id } => {
                return self.record_resume(call_id).await;
            }
            RwiCommandPayload::RecordStop { call_id } => {
                return self.record_stop(call_id).await;
            }
            RwiCommandPayload::SetRingbackSource {
                target_call_id,
                source_call_id,
            } => {
                return self
                    .set_ringback_source(target_call_id, source_call_id)
                    .await;
            }
            RwiCommandPayload::SupervisorListen {
                supervisor_call_id,
                target_call_id,
            } => {
                self.get_handle(supervisor_call_id).await?;
                self.get_handle(target_call_id).await?;
                return self
                    .supervisor_listen(supervisor_call_id, target_call_id)
                    .await;
            }
            RwiCommandPayload::SupervisorWhisper {
                supervisor_call_id,
                target_call_id,
                agent_leg,
            } => {
                self.get_handle(supervisor_call_id).await?;
                self.get_handle(target_call_id).await?;
                // `agent_leg` is a leg NAME inside the target session
                // ("caller"/"callee"), not a call id — validating it against
                // the registry would reject every whisper that names a leg.
                // Legacy call-id values are still checked.
                if !agent_leg.is_empty() && !matches!(agent_leg.as_str(), "caller" | "callee") {
                    self.get_handle(agent_leg).await?;
                }
                return self
                    .supervisor_whisper(supervisor_call_id, target_call_id, agent_leg)
                    .await;
            }
            RwiCommandPayload::SupervisorBarge {
                supervisor_call_id,
                target_call_id,
                agent_leg,
            } => {
                self.get_handle(supervisor_call_id).await?;
                self.get_handle(target_call_id).await?;
                if !agent_leg.is_empty() && !matches!(agent_leg.as_str(), "caller" | "callee") {
                    self.get_handle(agent_leg).await?;
                }
                return self
                    .supervisor_barge(supervisor_call_id, target_call_id, agent_leg)
                    .await;
            }
            RwiCommandPayload::SupervisorTakeover {
                supervisor_call_id,
                target_call_id,
            } => {
                self.get_handle(supervisor_call_id).await?;
                self.get_handle(target_call_id).await?;
                return self
                    .supervisor_takeover(supervisor_call_id, target_call_id)
                    .await;
            }
            RwiCommandPayload::SupervisorStop {
                supervisor_call_id,
                target_call_id,
            } => {
                return self
                    .supervisor_stop(supervisor_call_id, target_call_id)
                    .await;
            }
            RwiCommandPayload::Transfer { call_id, target } => {
                return self
                    .handle_transfer(call_id.clone(), target.clone(), false)
                    .await;
            }
            RwiCommandPayload::TransferReplace { call_id, target } => {
                return self
                    .handle_transfer_replace(call_id.clone(), target.clone())
                    .await;
            }
            RwiCommandPayload::TransferAttended {
                call_id, target, ..
            } => {
                return self
                    .handle_attended_transfer(call_id.clone(), target.clone())
                    .await;
            }
            RwiCommandPayload::TransferComplete {
                call_id,
                consultation_call_id,
            } => {
                return self
                    .handle_transfer_complete(call_id.clone(), consultation_call_id.clone())
                    .await;
            }
            RwiCommandPayload::TransferCancel {
                consultation_call_id,
            } => {
                return self
                    .handle_transfer_cancel(consultation_call_id.clone())
                    .await;
            }
            _ => {}
        }

        // Unified session dispatch (Answer/Reject/Ring/Hangup/Bridge/Unbridge).
        if let Some(call_id) = command.dispatch_call_id()
            && let Some(result) = self.dispatch_unified_command(call_id, command.clone())
        {
            tracing::debug!(
                call_id = %call_id,
                "Command handled via unified session runtime"
            );

            match &command {
                // CallBridged is emitted here on the dispatch ACK; with the
                // sync pre-validation in dispatch_command (both legs verified
                // BEFORE dispatch), an Ok result means the bridge request is
                // valid. The actual media bridging happens asynchronously in
                // the session loop — consumers that need to know when media
                // actually flows should watch for call_ringing/call_answered
                // on the bridged legs, not CallBridged.
                RwiCommandPayload::Bridge { leg_a, leg_b, .. } if result.is_ok() => {
                    let gw = self.gateway.read();
                    let event = crate::rwi::CallBridged {
                        leg_a: leg_a.clone(),
                        leg_b: leg_b.clone(),
                    };
                    gw.send_to_owner_at(&call_id.to_string(), &event);
                }
                RwiCommandPayload::Unbridge { call_id } if result.is_ok() => {
                    let gw = self.gateway.read();
                    gw.send_to_owner(&crate::rwi::CallUnbridged {
                        call_id: call_id.clone(),
                    });
                }
                _ => {}
            }
            return result;
        }

        // Processor-level commands that are not session-dispatchable.
        match &command {
            RwiCommandPayload::ListCalls => {
                let calls = self.list_calls().await;
                return Ok(CommandResult::ListCalls(calls));
            }
            RwiCommandPayload::AttachCall { call_id, mode: _ } => {
                if self.call_registry.get_handle(call_id).is_some() {
                    return Ok(CommandResult::CallFound {
                        call_id: call_id.clone(),
                    });
                } else {
                    return Err(CommandError::CallNotFound(call_id.clone()));
                }
            }
            RwiCommandPayload::DetachCall { call_id } => {
                if self.call_registry.get_handle(call_id).is_some() {
                    return Ok(CommandResult::Success);
                } else {
                    return Err(CommandError::CallNotFound(call_id.clone()));
                }
            }
            RwiCommandPayload::ConferenceCreate(req) => {
                return self.conference_create(req.clone()).await;
            }
            RwiCommandPayload::ConferenceAdd { conf_id, call_id } => {
                return self.conference_add(conf_id, call_id).await;
            }
            RwiCommandPayload::ConferenceRemove { conf_id, call_id } => {
                return self.conference_remove(conf_id, call_id).await;
            }
            RwiCommandPayload::ConferenceMute { conf_id, call_id } => {
                return self.conference_mute(conf_id, call_id).await;
            }
            RwiCommandPayload::ConferenceUnmute { conf_id, call_id } => {
                return self.conference_unmute(conf_id, call_id).await;
            }
            RwiCommandPayload::ConferenceDestroy { conf_id } => {
                return self.conference_destroy(conf_id).await;
            }
            RwiCommandPayload::ConferenceEnd {
                conf_id,
                host_call_id,
            } => {
                return self.conference_end(conf_id, host_call_id).await;
            }
            RwiCommandPayload::ConferenceMerge {
                conf_id,
                call_id,
                consultation_call_id,
            } => {
                return self
                    .conference_merge(conf_id, call_id, consultation_call_id)
                    .await;
            }
            RwiCommandPayload::ConferenceSeatReplace {
                conf_id,
                old_call_id,
                new_call_id,
            } => {
                return self
                    .conference_seat_replace(conf_id, old_call_id, new_call_id)
                    .await;
            }
            RwiCommandPayload::Subscribe { .. } => {
                return Ok(CommandResult::Success);
            }
            RwiCommandPayload::Unsubscribe { .. } => {
                return Ok(CommandResult::Success);
            }
            RwiCommandPayload::SetVar {
                call_id,
                key,
                value,
            } => {
                let mut gw = self.gateway.write();
                gw.set_call_var(&call_id.to_string(), key.clone(), value.clone());
                return Ok(CommandResult::Success);
            }
            RwiCommandPayload::GetVar { call_id, key } => {
                let gw = self.gateway.read();
                let value = gw.get_call_var(&call_id.to_string(), key);
                return Ok(CommandResult::CallVar {
                    key: key.clone(),
                    value,
                });
            }
            RwiCommandPayload::SetUserData { call_id, data } => {
                return self.userdata_op_local(
                    call_id,
                    crate::proxy::cluster_forward::UserdataOp::Set(serde_json::Value::Object(
                        data.clone(),
                    )),
                );
            }
            RwiCommandPayload::GetUserData { call_id } => {
                return self.userdata_op_local(
                    call_id,
                    crate::proxy::cluster_forward::UserdataOp::Get,
                );
            }
            RwiCommandPayload::SipMessage {
                call_id,
                content_type,
                body,
            } => {
                return self.sip_message(call_id, content_type, body).await;
            }
            RwiCommandPayload::SipMessagePager {
                aor,
                contact,
                from,
                content_type,
                body,
                timeout_ms,
            } => {
                return self
                    .sip_message_pager(
                        aor,
                        contact.as_deref(),
                        from.as_deref(),
                        content_type,
                        body,
                        *timeout_ms,
                    )
                    .await;
            }
            RwiCommandPayload::SipNotify {
                call_id,
                event,
                content_type,
                body,
            } => {
                return self.sip_notify(call_id, event, content_type, body).await;
            }
            RwiCommandPayload::LegAdd {
                call_id,
                target,
                leg_id,
                offer: Some(offer),
            } => {
                if !target.is_empty() {
                    return Err(CommandError::CommandFailed(
                        "call.leg_add takes either target or offer, not both".to_string(),
                    ));
                }
                return self.leg_add_offer(call_id, leg_id.as_deref(), offer).await;
            }
            RwiCommandPayload::LegAdd {
                call_id,
                target,
                leg_id,
                offer: None,
            } => {
                return self.leg_add(call_id, target, leg_id.as_deref(), None).await;
            }
            RwiCommandPayload::LegRemove { call_id, leg_id } => {
                return self.leg_remove(call_id, leg_id).await;
            }
            RwiCommandPayload::AppStart {
                call_id,
                app_name,
                params,
            } => {
                return self.app_start(call_id, app_name, params.clone()).await;
            }
            RwiCommandPayload::AppStop { call_id, reason } => {
                return self.app_stop(call_id, reason.clone()).await;
            }
            RwiCommandPayload::AppChain {
                call_id,
                app_name,
                params,
            } => {
                return self
                    .app_chain(call_id.as_str(), app_name.clone(), params.clone())
                    .await;
            }
            RwiCommandPayload::AnswerDevice { call_id, leg_id } => {
                return self.answer_device(call_id, leg_id.as_deref()).await;
            }
            RwiCommandPayload::SipOptionsPing { call_id } => {
                return self.sip_options_ping(call_id).await;
            }
            RwiCommandPayload::CallSendDtmf {
                call_id,
                leg_id,
                digits,
            } => {
                return self
                    .send_dtmf(call_id.clone(), leg_id.clone(), digits.clone())
                    .await;
            }
            RwiCommandPayload::DtmfCollect(req) => {
                return self.dtmf_collect(req.clone()).await;
            }
            RwiCommandPayload::MediaPlay(req) => {
                return self
                    .media_play(
                        &req.call_id,
                        req.source.clone(),
                        req.interrupt_on_dtmf,
                        req.loop_playback || req.source.looped.unwrap_or(false),
                        req.leg_id.clone(),
                    )
                    .await;
            }
            RwiCommandPayload::MediaStop { call_id, leg_id } => {
                return self.media_stop(call_id, leg_id.clone()).await;
            }
            RwiCommandPayload::SessionResume {} => {
                return self.handle_session_resume();
            }
            RwiCommandPayload::CallResume { call_id } => {
                return self.handle_call_resume(call_id);
            }
            _ => {}
        }

        if let Some(call_id) = command.dispatch_call_id() {
            if self.call_registry.get_handle(call_id).is_some() {
                return Err(CommandError::CommandFailed(
                    "command not implemented in unified runtime".to_string(),
                ));
            } else {
                return Err(CommandError::CallNotFound(call_id.to_string()));
            }
        }

        Err(CommandError::CommandFailed(
            "command requires call_id".to_string(),
        ))
    }

    fn handle_session_resume(&self) -> Result<CommandResult, CommandError> {
        let gw = self.gateway.read();
        let entries = gw.resume_session();
        let replayed_count = entries.len() as u64;
        let events: Vec<serde_json::Value> = entries
            .into_iter()
            .map(|e| {
                serde_json::json!({
                    "timestamp": crate::utils::rfc3339_local(e.cached_at),
                    "call_id": e.call_id,
                    "event": e.event,
                })
            })
            .collect();
        Ok(CommandResult::SessionResumed {
            replayed_count,
            events,
        })
    }

    fn handle_call_resume(&self, call_id: &String) -> Result<CommandResult, CommandError> {
        let gw = self.gateway.read();
        let entries = gw.resume_call(call_id);
        let replayed_count = entries.len() as u64;
        let events: Vec<serde_json::Value> = entries
            .into_iter()
            .map(|e| {
                serde_json::json!({
                    "timestamp": crate::utils::rfc3339_local(e.cached_at),
                    "call_id": e.call_id,
                    "event": e.event,
                })
            })
            .collect();
        Ok(CommandResult::CallResumed {
            call_id: call_id.to_string(),
            replayed_count,
            events,
        })
    }

    /// Normalize an RWI-supplied `caller_id` into a valid SIP URI string for the
    /// originate `From` header.
    ///
    /// `caller_id` is commonly a bare phone number ("+12025550123") — caller ID
    /// *is* a number. A bare token parses into a user-less URI, and a trunk's
    /// `rewrite_hostport` then restamps the host, yielding an invalid `From` like
    /// `<carrier.example.com>` (no user) that carriers reject with
    /// "400 Invalid From". Rules:
    ///   * `None`/blank → `sip:rwi@<realm>` (unchanged fallback).
    ///   * a `sip:`/`sips:` URI that already has a user → kept verbatim.
    ///   * anything else (bare number, `user@host`, scheme-without-user, values
    ///     with params) → the leading token is taken as the user and wrapped as
    ///     `sip:<user>@<realm>`. Any scheme prefix is stripped case-insensitively
    ///     and the token is cut at the first `@`/`;`/`?` so we never double-affix
    ///     a host or leak params into the URI host.
    pub fn normalize_originate_caller_id(caller_id: Option<&str>, realm: &str) -> String {
        let raw = match caller_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(c) => c,
            None => return format!("sip:rwi@{realm}"),
        };

        // Keep it as-is only if it's a sip/sips URI that already carries a user.
        if let Ok(uri) = rsipstack::sip::Uri::try_from(raw) {
            let has_scheme = matches!(
                uri.scheme,
                Some(rsipstack::sip::Scheme::Sip) | Some(rsipstack::sip::Scheme::Sips)
            );
            let has_user = uri.auth.as_ref().is_some_and(|a| !a.user.is_empty());
            if has_scheme && has_user {
                return raw.to_string();
            }
        }

        // Otherwise treat the input as a bare user token: strip a leading sip/sips
        // scheme (case-insensitive), cut at the first host/param/header delimiter.
        let no_scheme = raw
            .get(..4)
            .filter(|p| p.eq_ignore_ascii_case("sip:"))
            .map(|_| &raw[4..])
            .or_else(|| {
                raw.get(..5)
                    .filter(|p| p.eq_ignore_ascii_case("sips:"))
                    .map(|_| &raw[5..])
            })
            .unwrap_or(raw);
        let user = no_scheme
            .split(['@', ';', '?'])
            .next()
            .unwrap_or(no_scheme)
            .trim();
        // Degenerate inputs (`sip:`, `@host`, `;user=phone`, …) yield an empty
        // user, which would produce `sip:@<realm>` — the very user-less From this
        // helper exists to prevent. Fall back to the safe default instead.
        if user.is_empty() {
            return format!("sip:rwi@{realm}");
        }
        format!("sip:{user}@{realm}")
    }

    /// Global session id for an originate: the explicit `session_id` override
    /// wins; an invalid override FAILS (the caller asked for a specific id —
    /// silently generating a fresh one would break their correlation). The
    /// override is any safe caller-chosen string ([`normalize_custom`] — no
    /// hex/UUID shape requirement). Without an override the Call-ID
    /// derivation applies ([`derive_from_call_id`]: id-shaped Call-IDs
    /// reused per `session_id_inherit_callid`, else a fresh id).
    pub(crate) fn resolve_originate_session_id(
        session_id: Option<&str>,
        call_id: &str,
    ) -> Result<String, CommandError> {
        match session_id {
            Some(explicit) => crate::call::session_id::normalize_custom(explicit).ok_or_else(
                || {
                    CommandError::CommandFailed(
                        "invalid session_id: must be a non-empty string of at most 120 \
                         characters from A-Za-z0-9._@-"
                            .to_string(),
                    )
                },
            ),
            None => Ok(crate::call::session_id::derive_from_call_id(call_id)),
        }
    }

    /// Resolve a named originate trunk to its config, rejecting unknown/unloaded
    /// trunks and DISABLED trunks (apply_trunk_config only stamps routing fields and
    /// does not enforce `disabled`). Shared by the apply helper and the parallel
    /// pre-validation so an explicit trunk fails the same way in both — synchronously,
    /// before any call is started.
    fn resolve_originate_trunk(
        server: &SipServerRef,
        trunk_name: &str,
    ) -> Result<crate::proxy::routing::TrunkConfig, String> {
        let trunk = server
            .data_context
            .get_trunk(trunk_name)
            .ok_or_else(|| format!("unknown or unloaded trunk: {}", trunk_name))?;
        if trunk.disabled.unwrap_or(false) {
            return Err(format!("trunk is disabled: {}", trunk_name));
        }
        Ok(trunk)
    }

    /// Apply an explicit carrier-trunk override to an originate's InviteOption.
    ///
    /// When `trunk_name` names a configured (and enabled) trunk, stamp that trunk's
    /// destination next-hop, transport, digest credential, and host rewrite
    /// onto `option` (the same pure mutator the inbound
    /// proxy path uses), so the resulting INVITE goes straight to the carrier. When
    /// `trunk_name` is None/blank the option is left untouched and the legacy
    /// direct-to-callee behavior is preserved.
    ///
    /// Returns Err(message) on an unknown/unloaded/disabled trunk or an invalid trunk
    /// destination — surfaced synchronously to the caller before any call is spawned.
    fn apply_explicit_originate_trunk(
        server: &SipServerRef,
        invite_option: &mut rsipstack::dialog::invitation::InviteOption,
        trunk_name: Option<&str>,
        call_id: &str,
    ) -> Result<(), String> {
        let Some(trunk_name) = trunk_name.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(());
        };

        let trunk = Self::resolve_originate_trunk(server, trunk_name)?;

        crate::proxy::routing::matcher::apply_trunk_config(invite_option, &trunk)
            .map_err(|e| format!("trunk config failed for '{}': {}", trunk_name, e))?;

        tracing::info!(
            call_id = %call_id,
            trunk = %trunk_name,
            dest = ?invite_option.destination,
            has_cred = invite_option.credential.is_some(),
            "originate routed direct-to-trunk"
        );

        Ok(())
    }

    pub async fn originate_call(
        &self,
        req: OriginateRequest,
    ) -> Result<CommandResult, CommandError> {
        let server = self
            .sip_server
            .as_ref()
            .ok_or_else(|| CommandError::CommandFailed("SIP server not available".into()))?
            .clone();

        let destination_uri: rsipstack::sip::Uri =
            rsipstack::sip::Uri::try_from(req.destination.as_str()).map_err(|_| {
                CommandError::CommandFailed(format!("invalid destination: {}", req.destination))
            })?;

        let realm = server.proxy_config.load().first_realm();
        let caller_str = Self::normalize_originate_caller_id(req.caller_id.as_deref(), &realm);
        let caller_uri: rsipstack::sip::Uri = rsipstack::sip::Uri::try_from(caller_str.as_str())
            .map_err(|_| CommandError::CommandFailed("invalid caller_id".into()))?;

        // Global session id: originates are session roots. The wire call_id
        // stays client-addressable, but the session id carried in the
        // Session-ID header / UUI / CallMeta is normalized to the canonical
        // hex form (length per `proxy.session_id_length`) so downstream nodes
        // inherit one stable id. An explicit `session_id` override wins; an
        // invalid override fails the originate instead of silently
        // generating (see resolve_originate_session_id).
        let global_session_id =
            Self::resolve_originate_session_id(req.session_id.as_deref(), &req.call_id)?;

        let mut headers: Vec<rsipstack::sip::Header> =
            vec![rsipstack::sip::headers::MaxForwards::from(70u32).into()];
        // Explicit-trunk originates select their correlation header from the
        // named trunk; route-table originates fill this in when a Forward
        // result names one. The stamp is applied after routing (see below) so
        // the logical-call root always wins over caller-supplied headers.
        let mut originate_trunk_name: Option<String> = req
            .trunk
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        // Root session id via RFC 7433 UUI — the originate call is a session
        // root; the header lets external legs re-attach on the way back in.
        // Id-shaped values only: a custom (non-hex) session id correlates
        // through the internal channels (events / CDR / CallMeta) and must
        // not be declared `encoding=hex` on the wire.
        if crate::call::session_id::is_session_id_like(&global_session_id) {
            headers.push(crate::call::uui::build_uui_header(
                &global_session_id,
                None,
                None,
                None,
                None,
            ));
        } else {
            info!(
                session_id = %global_session_id,
                "custom non-id-shaped session id: skipping UUI wire stamp (internal correlation only)"
            );
        }
        for (k, v) in &req.extra_headers {
            headers.push(rsipstack::sip::Header::Other(k.clone(), v.clone()));
        }

        let mut media = server.default_media_config();

        // If routing out a named carrier trunk, respect its audio codec policy.
        // Invalid or empty policies fall back to the default audio codec set.
        let configured_audio_codecs = req
            .trunk
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|trunk_name| Self::resolve_originate_trunk(&server, trunk_name).ok())
            .map(|trunk| {
                trunk
                    .codec
                    .iter()
                    .filter_map(|codec| audio_codec::CodecType::try_from(codec.as_str()).ok())
                    .collect::<Vec<_>>()
            })
            // An empty parse (trunk with no/unknown codec entries) must fall
            // back too — an empty offer kills the originate at media prep
            // ("No codecs configured for originate caller leg").
            .filter(|codecs| !codecs.is_empty())
            .unwrap_or_else(|| crate::media::MediaNegotiator::default_rtp_codecs());
        let originate_codecs =
            crate::media::MediaNegotiator::build_local_rtp_codec_offer(&configured_audio_codecs);

        // RFC 7989: the originate INVITE carries the normalized global
        // session id as its local-uuid; downstream PBXs/SBCs mirror it.
        // Short native ids ride the raw-header channel (see build_wire_header).
        let (origin_session_id, origin_session_id_header) =
            crate::call::session_id::build_wire_header(Some(&global_session_id));
        if let Some(header) = origin_session_id_header {
            headers.push(header);
        }
        let mut invite_option = rsipstack::dialog::invitation::InviteOption {
            callee: destination_uri.clone(),
            caller: caller_uri.clone(),
            // Contact must be the proxy's OWN reachable address so the carrier
            // routes in-dialog requests (BYE / re-INVITE) back here — not the
            // caller-id URI, which is not a proxy endpoint (and whose host is
            // rewritten to the carrier when a trunk override is applied). Falls
            // back to the caller URI only if no local contact is available.
            contact: server
                .default_contact_uri()
                .unwrap_or_else(|| caller_uri.clone()),
            content_type: Some("application/sdp".to_string()),
            // The offer is generated below from the session's real
            // MediaBridge A leg after the session has been constructed.
            offer: None,
            destination: None,
            credential: None,
            headers: Some(headers),
            call_id: Some(req.call_id.clone()),
            // RFC 7989: the originate INVITE carries the normalized global
            // session id as its local-uuid; downstream PBXs/SBCs mirror it.
            session_id: origin_session_id,
            ..Default::default()
        };

        // Direct-to-trunk routing: when the caller names a `trunk`, stamp its
        // next-hop + credential onto the option so
        // rsipstack sends ONE INVITE straight to the carrier (auto-answering
        // its 401/407). Without `trunk` the option is untouched (legacy
        // direct-to-callee). The route table is deliberately NOT consulted
        // here — that would duplicate CallModule's admission semantics.
        // Known limits: no per-token trunk allowlist and no per-trunk
        // CAC/CPS enforcement on this path; the caller is responsible for
        // pacing. Runs synchronously so an unknown trunk fails fast.
        Self::apply_explicit_originate_trunk(
            &server,
            &mut invite_option,
            req.trunk.as_deref(),
            &req.call_id,
        )
        .map_err(CommandError::CommandFailed)?;

        // Route-table consultation for originates without an explicit trunk.
        // An explicit `trunk` (above) always wins and skips the route table.
        // When enabled (request-level override → global default), the target is
        // matched against outbound route rules so rewrite + trunk selection
        // apply. Routing hints (concurrency holds / concurrent-call lease) are
        // threaded into the session Dialplan below so they are released with the
        // session on teardown.
        let explicit_trunk = req
            .trunk
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some();
        let routing_enabled = req
            .route_originated_calls
            .unwrap_or(server.proxy_config.load().route_originated_calls);
        // Agent-attributed originate: carry the agent identity in the routing
        // cookie so policy-aware RouteInvite chain nodes (CcAgentPolicyRouteInvite)
        // can resolve and enforce the agent's outbound policy on the B-leg.
        let routing_cookie = req.agent.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(
            |agent| {
                let cookie = TransactionCookie::default();
                cookie.set_user(crate::call::SipUser {
                    username: agent.to_string(),
                    from: Some(caller_uri.clone()),
                    ..Default::default()
                });
                cookie
            },
        );
        let routed_hints: Option<crate::config::DialplanHints> =
            if explicit_trunk || !routing_enabled {
                None
            } else {
                let contact = invite_option.contact.clone();
                match crate::proxy::proxy_call::sip_session::route_outbound_leg(
                    &server,
                    &destination_uri,
                    &caller_uri,
                    &contact,
                    None,
                    routing_cookie.unwrap_or_default(),
                )
                .await
                {
                    Ok(Some(crate::config::RouteResult::Forward(targets))) => {
                        let crate::config::RouteTarget { option: routed_option, hints, .. } =
                            targets.into_iter().next().ok_or_else(||
                                CommandError::CommandFailed("routing returned no destinations".into()))?;
                        if let Some(trunk) = hints.as_ref().and_then(|hints| {
                            hints
                                .extensions
                                .get::<crate::call::OutboundTrunkContext>()
                        }) {
                            originate_trunk_name = Some(trunk.name.clone());
                        }
                        invite_option.callee = routed_option.callee.clone();
                        if let Some(dest) = routed_option.destination.clone() {
                            invite_option.destination = Some(dest);
                        }
                        if let Some(cred) = routed_option.credential.clone() {
                            invite_option.credential = Some(cred);
                        }
                        if let Some(headers) = routed_option.headers.clone() {
                            invite_option
                                .headers
                                .get_or_insert_with(Vec::new)
                                .extend(headers);
                        }
                        tracing::info!(
                            call_id = %req.call_id,
                            trunk_dest = ?invite_option.destination,
                            "originate routed through route table"
                        );
                        hints
                    }
                    Ok(Some(crate::config::RouteResult::Abort(code, reason))) => {
                        return Err(CommandError::CommandFailed(format!(
                            "route aborted for originate: {} {}",
                            code.code(),
                            reason.unwrap_or_default()
                        )));
                    }
                    _ => None, // NotHandled / Queue / Application / disabled → legacy direct dial
                }
            };

        // Resolve NetworkProfile: explicit request profile -> trunk profile -> default profile.
        let profile = if let Some(profile_id) = req
            .network_profile_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            server.network_profile(profile_id).ok_or_else(|| {
                CommandError::CommandFailed(format!("unknown network_profile_id '{profile_id}'"))
            })?
        } else {
            originate_trunk_name
                .as_deref()
                .map(|name| server.network_profile_for_trunk(name))
                .unwrap_or_else(|| server.default_network_profile())
        };
        server.apply_network_profile_to_media(&profile, &mut media);
        let transport = invite_option
            .destination
            .as_ref()
            .and_then(|d| d.r#type)
            .unwrap_or(rsipstack::sip::Transport::Udp);
        let sip_dest_ip = invite_option
            .destination
            .as_ref()
            .and_then(|d| crate::proxy::sip_contact::ip_from_sip_host(&d.addr.host.to_string()))
            .or_else(|| {
                crate::proxy::sip_contact::ip_from_sip_host(
                    &invite_option.callee.host_with_port.host.to_string(),
                )
            });
        if let Some(contact_uri) = server.contact_uri_for_transport_with_network(
            transport,
            sip_dest_ip,
            media.sip_contact.as_ref(),
            media.external_ip.as_deref(),
        ) {
            invite_option.contact = contact_uri;
        }

        // Outbound correlation header for the selected trunk (explicit or
        // route-table-selected). Without a trunk name the destination is
        // matched against configured trunk next-hops (route-disabled direct
        // originates). The value is the logical-call root, verbatim — never
        // the RFC-padded wire form.
        let correlation_header = match originate_trunk_name.as_deref() {
            Some(name) => server.data_context.session_id_header_for(Some(name)),
            None => {
                let (host, port) = match invite_option.destination.as_ref() {
                    Some(destination) => (
                        destination.addr.host.to_string(),
                        destination.addr.port.map(|port| port.0).unwrap_or(5060),
                    ),
                    None => (
                        invite_option.callee.host().to_string(),
                        invite_option
                            .callee
                            .host_with_port
                            .port
                            .map(|port| port.0)
                            .unwrap_or(5060),
                    ),
                };
                server
                    .data_context
                    .session_id_header_for_destination(&host, port)
            }
        };
        if let Some(name) = correlation_header
            && let Some(root) = crate::call::session_id::normalize_custom(&global_session_id)
        {
            let headers = invite_option.headers.get_or_insert_with(Vec::new);
            crate::call::session_id::set_correlation_header(headers, &name, &root);
        }

        let support_prack = routed_hints
            .as_ref()
            .and_then(|h| h.support_prack)
            .or_else(|| {
                server
                    .data_context
                    .support_prack_for(originate_trunk_name.as_deref())
            })
            .unwrap_or_else(|| server.proxy_config.load().support_prack);
        if support_prack {
            invite_option
                .headers
                .get_or_insert_with(Vec::new)
                .push(rsipstack::sip::Header::Supported(
                    crate::proxy::proxy_call::session_timer::PRACK_TAG.into(),
                ));
        }

        let call_id = req.call_id.clone();
        let gateway = self.gateway.clone();
        let registry = self.call_registry.clone();
        let timeout_secs = req.timeout_secs.unwrap_or(60);
        let dialog_layer = server.dialog_layer.clone();
        let caller_display = req.caller_id.unwrap_or_else(|| caller_str.clone());
        let callee_display = req.destination.clone();
        let record_on_media = req.record.clone();
        // `[recording].record_ringing`: system-managed ringback stage. When
        // enabled, every originate call records its pre-answer slice (no
        // `record` option required) and the slice is KEPT on answer as a
        // first-class `ringing` segment (own upload target + CDR entry).
        let record_ringing_enabled = {
            let policy = server.base_recording_policy();
            originate_ringing_requested(record_on_media.is_some(), policy.as_ref())
        };
        let record_channels = record_on_media
            .as_ref()
            .map(RecordStartRequest::channels)
            .transpose()
            .map_err(CommandError::CommandFailed)?;
        let record_files = self.record_files.clone();

        // RWI UAC sessions use the cleanup closure below for their CDR. Keep a
        // guard in the originate task first, then move it into the CallRecord.
        // Dropping either the task or the record releases ownership, including
        // setup failures that abort before a CDR can be queued.
        let rwi_call_record_guard =
            crate::rwi::RwiCallRecordGuard::new(&self.gateway, call_id.clone());

        // CDR data for call completion reporting
        let cdr_sender = server.callrecord_sender();
        let cdr_overflow = server.callrecord_overflow.clone();
        let cdr_start_time = chrono::Utc::now();

        let cancel_token = tokio_util::sync::CancellationToken::new();

        let cdr_gateway = self.gateway.clone();

        crate::utils::spawn(async move {
            use crate::call::cookie::TransactionCookie;
            use crate::call::{DialDirection, Dialplan};
            use crate::callrecord::CallRecordHangupReason;
            use crate::proxy::active_call_registry::{ActiveProxyCallEntry, ActiveProxyCallStatus};
            use crate::proxy::proxy_call::sip_session::SipSession;
            use crate::proxy::proxy_call::state::CallContext;

            // CDR cleanup closure — sends a call record when the call ends.
            let cdr_call_id = call_id.clone();
            let cdr_caller = caller_display.clone();
            let cdr_callee = callee_display.clone();
            let cdr_start = cdr_start_time;
            let cdr_sender_owned = cdr_sender.clone();
            let cdr_overflow_owned = cdr_overflow.clone();
            let cdr_record_files = record_files.clone();
            let mut cdr_ring_time: Option<chrono::DateTime<chrono::Utc>> = None;
            let mut cdr_answer_time: Option<chrono::DateTime<chrono::Utc>> = None;
            let mut cdr_rwi_call_record_guard = Some(rwi_call_record_guard);
            let mut cleanup =
                move |ring_time: Option<chrono::DateTime<chrono::Utc>>,
                      answer_time: Option<chrono::DateTime<chrono::Utc>>,
                      terminal_hangup: Option<(CallRecordHangupReason, String)>| {
                    let Some(rwi_call_record_guard) = cdr_rwi_call_record_guard.take() else {
                        return;
                    };
                    let recorder_file = cdr_record_files.remove(&cdr_call_id).map(|(_, path)| path);
                    if let Some(ref sender) = cdr_sender_owned.as_ref() {
                        use crate::callrecord::CallRecordHangupReason;
                        let end_time = chrono::Utc::now();
                        let answered = answer_time.is_some();
                        let (hangup_reason, hangup_by) = match terminal_hangup {
                            Some((reason, initiator)) => (reason, Some(initiator)),
                            None if answered => (CallRecordHangupReason::BySystem, None),
                            None => (CallRecordHangupReason::Canceled, None),
                        };
                        // Attach the recorder media when a recording was started on
                        // this call (originate `record` option or mid-call
                        // record.start) so the CDR carries recording_url and the
                        // call-record hooks can emit recording_metadata_available /
                        // record_end.
                        //
                        // In-session recording SEGMENTS (e.g. the cc agent
                        // segment armed by `[recording] record_on_agent_connect`
                        // on agent-attributed originates) are mirrored into the
                        // gateway user_data by the session (it has no reporter
                        // of its own) — map them into `recorder[]` +
                        // `recording_segments` exactly like the session-path
                        // reporter's `collect_recording_artifacts`. Segments win
                        // over the legacy single-file entry when both exist, so
                        // a call never reports the same wav twice.
                        let (segment_media, recording_segments_meta, user_data_meta) = {
                            let gw = cdr_gateway.read();
                            let mut ud = gw.get_user_data(&cdr_call_id);
                            let segments_meta = ud.remove("completed_recording_segments");
                            let media = segments_meta
                                .as_ref()
                                .and_then(|v| v.as_array())
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|seg| {
                                            let segment: crate::callrecord::RecordingSegment =
                                                serde_json::from_value(seg.clone()).ok()?;
                                            let size = if segment.size > 0 {
                                                segment.size
                                            } else {
                                                std::fs::metadata(&segment.path)
                                                    .ok()
                                                    .filter(|m| m.is_file())
                                                    .map(|m| m.len())
                                                    .unwrap_or(0)
                                            };
                                            if size == 0 {
                                                return None;
                                            }
                                            let mut extra: std::collections::HashMap<
                                                String,
                                                serde_json::Value,
                                            > = segment
                                                .metadata
                                                .clone()
                                                .into_iter()
                                                .map(|(key, value)| (key, value))
                                                .collect();
                                            extra.insert(
                                                "session_id".to_string(),
                                                serde_json::Value::String(cdr_call_id.clone()),
                                            );
                                            extra.insert(
                                                "segment_type".to_string(),
                                                serde_json::Value::String(
                                                    segment.segment_type.clone(),
                                                ),
                                            );
                                            extra.insert(
                                                "segment_id".to_string(),
                                                serde_json::Value::String(
                                                    segment.segment_id.clone(),
                                                ),
                                            );
                                            if segment.seq > 0 {
                                                extra.insert(
                                                    "seq".to_string(),
                                                    serde_json::Value::from(segment.seq),
                                                );
                                            }
                                            if !segment.label.is_empty() {
                                                extra.insert(
                                                    "label".to_string(),
                                                    serde_json::Value::String(segment.label.clone()),
                                                );
                                            }
                                            if let Some(ref started) = segment.started_at {
                                                extra.insert(
                                                    "started_at".to_string(),
                                                    serde_json::Value::String(started.clone()),
                                                );
                                            }
                                            if let Some(ref ended) = segment.ended_at {
                                                extra.insert(
                                                    "ended_at".to_string(),
                                                    serde_json::Value::String(ended.clone()),
                                                );
                                            }
                                            Some(crate::callrecord::CallRecordMedia {
                                                track_id: format!(
                                                    "segment:{}:{}",
                                                    segment.segment_type, segment.segment_id
                                                ),
                                                path: segment.path,
                                                size,
                                                unique_id: segment.unique_id,
                                                extra: Some(extra),
                                            })
                                        })
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            // Session user data (set via RWI/REST on this
                            // originate) rides into the outbound CDR under a
                            // namespaced `user_data` key — same as the
                            // session-path CDR (`record_snapshot`). Safe to read:
                            // the guard only MOVES into the record below (and on
                            // a full channel drops after this read).
                            let user_data_meta = (!ud.is_empty()).then(|| {
                                let mut meta = std::collections::HashMap::new();
                                meta.insert(
                                    "user_data".to_string(),
                                    serde_json::Value::Object(ud),
                                );
                                meta
                            });
                            (media, segments_meta, user_data_meta)
                        };
                        let recorder: Vec<crate::callrecord::CallRecordMedia> =
                            if !segment_media.is_empty() {
                                segment_media
                            } else {
                                recorder_file
                                    .map(|path| {
                                        let size =
                                            std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                                        vec![crate::callrecord::CallRecordMedia {
                                            track_id: "mixed".to_string(),
                                            path,
                                            size,
                                            // Originate-option recordings have no in-session
                                            // segment bookkeeping; mint the id here so the
                                            // CDR entry and `recording_metadata_available`
                                            // still carry a `unique_id`.
                                            unique_id: Some(uuid::Uuid::new_v4().to_string()),
                                            extra: None,
                                        }]
                                    })
                                    .unwrap_or_default()
                            };
                        let recording_segments_meta = recording_segments_meta.filter(|v| !v.is_null());
                        let mut record = crate::callrecord::CallRecord {
                            call_id: cdr_call_id.clone(),
                            // Originates are root sessions: session_id == call_id.
                            session_id: Some(cdr_call_id.clone()),
                            caller: cdr_caller.clone(),
                            callee: cdr_callee.clone(),
                            start_time: cdr_start,
                            ring_time,
                            answer_time,
                            end_time,
                            status_code: if answered { 200 } else { 0 },
                            hangup_reason: Some(hangup_reason),
                            hangup_messages: vec![],
                            recorder,
                            sip_leg_roles: std::collections::HashMap::new(),
                            leg_timeline: crate::callrecord::LegTimeline::default(),
                            details: crate::callrecord::CallDetails {
                                direction: "outbound".to_string(),
                                status: if answered {
                                    "answered".to_string()
                                } else {
                                    "no_answer".to_string()
                                },
                                from_number: Some(cdr_caller.clone()),
                                to_number: Some(cdr_callee.clone()),
                                metadata: {
                                    let mut meta = user_data_meta;
                                    if let Some(initiator) = hangup_by {
                                        meta.get_or_insert_with(Default::default).insert(
                                            "hangup_by".to_string(),
                                            serde_json::Value::String(initiator),
                                        );
                                    }
                                    if let Some(segments) = recording_segments_meta {
                                        meta.get_or_insert_with(Default::default).insert(
                                            "recording_segments".to_string(),
                                            segments,
                                        );
                                    }
                                    meta
                                },
                                ..Default::default()
                            },
                            extensions: http::Extensions::new(),
                        };
                        record.extensions.insert(rwi_call_record_guard);
                        // NOTE: on `Full`/`Closed` the record's extensions
                        // (including `RwiCallRecordGuard`) drop synchronously
                        // right here, taking `gateway.write()` in its Drop
                        // impl. Callers of `cleanup` must not hold any gateway
                        // lock at that point.
                        crate::callrecord::send_call_record(
                            sender,
                            cdr_overflow_owned.as_deref(),
                            record,
                        );
                    }
                };

            // Construct a UAC SipSession. The first answered outbound INVITE
            // becomes the caller/A dialog; the callee channel is reserved for
            // dialogs added later through call.leg_add.
            let synthetic_request = rsipstack::sip::Request {
                method: rsipstack::sip::Method::Invite,
                uri: destination_uri.clone(),
                version: rsipstack::sip::Version::V2,
                headers: rsipstack::sip::Headers::default(),
                body: Vec::new(),
            };
            let mut metadata = HashMap::new();
            if let Some(t) = req.trunk.as_ref() {
                metadata.insert("trunk".to_string(), t.clone());
            }
            // Attribute the originated call to the originating agent (CC
            // click-to-dial): the call-session hook resolves
            // `resolved_agent_id` first (priority 1), which fires the full
            // cc_* webhook chain and keeps agent context through transfers.
            //
            // The `resolved_agent_id` metadata keeps its original scope: only
            // for true agent→customer dials — when both parties are agents
            // (internal assist/agent-to-agent), attribution is left to the
            // existing callee-based heuristics (CDR expects the callee there).
            //
            // RWI event enrichment is broader: the CallMeta attribution below
            // fires whenever the CALLER is a registered agent, regardless of
            // the destination, so `call_created` (emitted before any session
            // hook runs) already carries the originating agent.
            let mut originating_agent: Option<(String, String)> = None;
            if let Some(user) = caller_uri.user()
                && !user.is_empty()
                && let Some(registry) = server.agent_registry.as_ref()
                && let Some(agent) = registry.get_agent(user).await
            {
                originating_agent = Some((user.to_string(), agent.display_name.clone()));
                let dest_user = destination_uri.user().unwrap_or_default().to_string();
                let dest_is_agent =
                    !dest_user.is_empty() && registry.get_agent(&dest_user).await.is_some();
                if !dest_is_agent {
                    metadata.insert(
                        crate::proxy::proxy_call::session_hooks::SessionExtensions::AGENT_ATTRIBUTION_KEY
                            .to_string(),
                        user.to_string(),
                    );
                }
            }
            let mut dialplan = Dialplan::new(
                global_session_id.clone(),
                synthetic_request,
                DialDirection::Outbound,
            )
            .with_caller(caller_uri.clone())
            .with_media(media.clone())
            .with_session_id_enabled(true);
            // Every RWI-originated call prepares the capture sender/task before
            // constructing its caller media leg. A `record` option activates
            // the file recorder when remote SDP establishes media; otherwise
            // record.start may activate it later without rebuilding the leg.
            dialplan.recording.enabled = true;
            dialplan.recording.auto_start = false;
            dialplan.recording.recording_type = crate::config::RecordingType::Local;
            if let Some(hints) = routed_hints {
                dialplan = dialplan.with_hints(hints);
            }
            let call_created_at = chrono::Utc::now();
            let context = CallContext {
                session_id: call_id.clone(),
                dialplan: Arc::new(dialplan),
                cookie: TransactionCookie::default(),
                start_time: std::time::Instant::now(),
                original_caller: caller_display.clone(),
                original_callee: callee_display.clone(),
                max_forwards: 70,
                created_at: call_created_at.to_rfc3339(),
                metadata: if metadata.is_empty() {
                    None
                } else {
                    Some(metadata)
                },
            };

            let use_media_proxy = true;
            let (mut session, handle, mut cmd_rx) = SipSession::new_uac(
                server.clone(),
                cancel_token.clone(),
                cdr_sender.clone(),
                context,
                use_media_proxy,
            );

            // Build the real A leg first and send its exact local description
            // in the INVITE. The answer will be applied back to this same leg.
            let sdp_offer = match session.prepare_originate_caller_leg(originate_codecs).await {
                Ok(offer) => offer,
                Err(e) => {
                    tracing::warn!(call_id = %call_id, error = %e, "failed to prepare originate media");
                    // The read guard MUST be released before `cleanup()`: the
                    // CDR guard inside `cleanup` drops synchronously when the
                    // record channel is full/closed, and its Drop impl takes
                    // `gateway.write()` — parking_lot RwLocks are not
                    // reentrant, so holding read across that drop deadlocks.
                    {
                        let gw = gateway.read();
                        gw.send_to_owner(&crate::rwi::CallHangup {
                            scope: crate::rwi::CallHangupScope::Call,
                            leg_id: None,
                                leg_role: None,
                            call_id: call_id.clone(),
                            reason: Some(format!("media_setup_failed: {}", e)),
                            hangup_by: None,
                            sip_status: None,
                            duration_secs: None,
                        });
                    }
                    cancel_token.cancel();
                    cleanup(cdr_ring_time, cdr_answer_time, None);
                    return;
                }
            };
            invite_option.offer = Some(sdp_offer.into_bytes());

            let originate_recording = record_on_media.as_ref().map(|rec| {
                let path = if rec.storage.path.trim().is_empty() {
                    default_originate_recorder_path(&server, &call_id, call_created_at)
                } else {
                    rec.storage.path.clone()
                };
                let config = crate::call::domain::RecordConfig {
                    unique_id: None,
                    discard: None,
                    path: path.clone(),
                    max_duration_secs: rec.max_duration_secs,
                    beep: rec.beep.unwrap_or(false),
                    format: None,
                    channels: record_channels,
                    mono_caller_only: Some(false),
                    segment_type: rec.segment_type.clone(),
                    segment_id: rec.id.clone(),
                    label: rec.label.clone(),
                    notify_app: Some(false),
                };
                (path, config)
            });

            let (caller_state_tx, mut caller_state_rx) = tokio::sync::mpsc::unbounded_channel();
            // Snapshot the custom SIP headers riding the outgoing INVITE
            // (caller-supplied + trunk-injected by apply_trunk_config) BEFORE
            // do_invite consumes the option — `call_created` carries them
            // verbatim, same as the inbound INVITE path.
            let originate_sip_headers = crate::call::app::sip_headers_from(
                invite_option.headers.as_deref().unwrap_or(&[]),
            );
            let mut invitation = dialog_layer
                .do_invite(invite_option, caller_state_tx)
                .boxed();

            let entry = ActiveProxyCallEntry {
                session_id: call_id.clone(),
                caller: Some(caller_display.clone()),
                callee: Some(callee_display.clone()),
                direction: "outbound".to_string(),
                started_at: chrono::Utc::now(),
                answered_at: None,
                status: ActiveProxyCallStatus::Ringing,
            };
            registry.upsert(entry, handle.clone());

            // Populate the CallMetaStore so events emitted from this originate
            // (call_created, call_ringing, ...) are enriched with call context
            // — notably `direction: "outbound"`. Originates are root sessions
            // (session_id == call_id); UAC legs carry no cross-session root.
            // Cleanup rides on `call_finished` via the call-record guard.
            gateway.read().meta_store.insert(
                call_id.clone(),
                crate::rwi::proto::CallMeta {
                    session_id: Some(global_session_id.clone()),
                    caller: Some(caller_display.clone()),
                    callee: Some(callee_display.clone()),
                    direction: Some("outbound".to_string()),
                    // Agent-initiated originates (CTI invite, agent-bridged
                    // consult legs) carry the originating agent from the very
                    // first event — the CC hook only publishes agent context
                    // at ringing, which would be too late for `call_created`.
                    agent_id: originating_agent.as_ref().map(|(id, _)| id.clone()),
                    agent_name: originating_agent.map(|(_, name)| name),
                    ..Default::default()
                },
            );

            // Publish the originated session's owning node in the cluster
            // session registry (no-op backend in single-node mode).
            session.register_in_session_registry().await;

            // Callee dialog-state channel reserved for later call.leg_add dialogs.
            let (callee_evt_tx, mut callee_evt_rx) = tokio::sync::mpsc::unbounded_channel();
            session.callee_event_tx = Some(callee_evt_tx);

            let mut caller_early_sdp: Option<String> = None;
            let mut originate_recording_started = false;
            // Pre-answer ringback segment (system-managed): records the
            // early-media ringback. Started when the caller's originate
            // request carries a `record` option, or unconditionally with
            // `[recording].record_ringing`. The `discard` marker is cleared
            // on the failure path so an unanswered call's ringback slice is
            // kept and uploaded; with `record_ringing` it is also cleared on
            // the ANSWERED path, keeping the ringback as a first-class
            // `ringing` artifact.
            let originate_ringing_config = (record_on_media.is_some() || record_ringing_enabled)
                .then(|| {
                    crate::call::domain::RecordConfig {
                        unique_id: None,
                        discard: Some(true),
                        path: default_originate_recorder_path(
                            &server,
                            &format!("{call_id}-ringing"),
                            call_created_at,
                        ),
                        max_duration_secs: None,
                        beep: false,
                        format: None,
                        channels: record_channels,
                        mono_caller_only: Some(false),
                        segment_type: Some("ringing".to_string()),
                        segment_id: None,
                        label: None,
                        notify_app: Some(false),
                    }
                });
            let mut originate_ringing_active = false;
            let mut pending_commands = VecDeque::new();
            let mut setup_hangup: Option<(Option<String>, Option<u16>)> = None;
            // `call_ringing` session hooks fire once, on the FIRST provisional
            // response — whichever of 180/183 arrives first.
            let mut ringing_hooks_fired = false;
            // Per-leg ringing state for the A dialog: `None` until the first
            // provisional, then the last emitted `early_media` flag. The
            // leg-level event fires on ring-state change (ringing → early
            // media), the same cadence `update_leg_state` uses for the
            // queue/inbound per-leg events.
            let mut caller_leg_ring_state: Option<bool> = None;
            // Normalized hangup reason for failed setup paths — fed to the
            // `on_call_ended` session hooks after the setup block so the CC
            // addon releases the agent (Ringing → Idle).
            // (Paths that never assign read the initial `None`.)
            #[allow(unused_assignments)]
            let mut setup_end_reason: Option<CallRecordHangupReason> = None;

            // Wait for the outbound INVITE to complete while servicing the
            // commands that are meaningful before the first dialog is
            // confirmed. Other commands retain their previous behavior: they
            // remain pending until the established UAC loop starts.
            let result = tokio::time::timeout(
                Duration::from_secs(timeout_secs as u64),
                async {
                    loop {
                        tokio::select! {
                            res = &mut invitation => break Some(res),
                            state = caller_state_rx.recv() => {
                                match state {
                                    Some(rsipstack::dialog::dialog::DialogState::Calling(_)) => {
                                        let gw = gateway.read();
                                        gw.send_to_owner(&crate::rwi::CallCreated {
                                            leg_id: None,
                                            leg_role: Some("caller".to_string()),
                                            call_id: call_id.clone(),
                                            context: "default".into(),
                                            caller: caller_display.clone(),
                                            callee: callee_display.clone(),
                                            trunk: None,
                                            sip_headers: originate_sip_headers.clone(),
                                            caller_name: None,
                                            callee_name: None,
                                            called_phone: None,
                                            app_id: None,
                                            routing_target: None,
                                            uuid: None,
                                            routing_path: None,
                                        });
                                    }
                                    Some(rsipstack::dialog::dialog::DialogState::Early(_, ref response)) => {
                                        let code = response.status_code().code();
                                        if cdr_ring_time.is_none() {
                                            cdr_ring_time = Some(chrono::Utc::now());
                                        }
                                        let has_sdp = {
                                            let body = response.body();
                                            !body.is_empty()
                                                && String::from_utf8_lossy(body).contains("v=0")
                                        };
                                        let early_media = code != 180 || has_sdp;
                                        // Fire the ringing session hooks once, on the
                                        // first provisional response — the CC addon
                                        // publishes the agent attribution (agent
                                        // Idle → Ringing) for agent originates,
                                        // carrying the same `early_media` flag as
                                        // the core event.
                                        if !ringing_hooks_fired {
                                            ringing_hooks_fired = true;
                                            session
                                                .fire_on_call_ringing_hooks(&LegId::from("caller"), early_media)
                                                .await;
                                        }

                                        // Per-leg ringing for the A dialog (the
                                        // dialed customer): the outgoing INVITE
                                        // leg IS the session's "caller" leg, and
                                        // its provisional responses are that
                                        // leg's ringing — leg identity on the
                                        // wire, the same contract every other
                                        // flow follows. Fired on ring-state
                                        // change (ringing → early media), the
                                        // cadence `update_leg_state` uses. The
                                        // agent attribution rides call-meta
                                        // enrichment: the session-pinned agent
                                        // is the ORIGINATOR here, not a
                                        // participant of this leg, so it is
                                        // never pinned on the leg event.
                                        if caller_leg_ring_state != Some(early_media) {
                                            caller_leg_ring_state = Some(early_media);
                                            let gw = gateway.read();
                                            gw.send_to_owner(&crate::rwi::CallRinging {
                                                leg_id: Some("caller".to_string()),
                                                leg_role: Some("caller".to_string()),
                                                call_id: call_id.clone(),
                                                early_media,
                                                agent_id: None,
                                                agent_name: None,
                                            });
                                        }

                                        // One session-level `call_ringing` per
                                        // provisional response. `early_media`
                                        // marks a 183/180-with-SDP provisional so
                                        // consumers can distinguish ringback from
                                        // early media. Emitted after the hooks so
                                        // it is enriched with the agent context.
                                        {
                                            let gw = gateway.read();
                                            gw.send_to_owner(&crate::rwi::CallRinging {
                                                leg_id: None,
                                                leg_role: None,
                                                call_id: call_id.clone(),
                                                early_media,
                                                // Session-level event: agent
                                                // attribution rides call-meta
                                                // enrichment, never pinned here.
                                                agent_id: None,
                                                agent_name: None,
                                            });
                                        }

                                        let body = response.body();
                                        if !body.is_empty() {
                                            let sdp = String::from_utf8_lossy(body).to_string();
                                            if sdp.contains("v=0")
                                                && caller_early_sdp.as_deref() != Some(sdp.as_str())
                                            {
                                                let early_media = match session.media_leg(&crate::call::domain::LegId::from("caller"))
                                                {
                                                    Some(leg) => leg
                                                        .apply_remote_sdp(&sdp, rustrtc::SdpType::Pranswer)
                                                        .await,
                                                    None => Err(anyhow::anyhow!(
                                                        "Originate caller media leg is missing"
                                                    )),
                                                };
                                                match early_media {
                                                    Ok(_) => {
                                                        tracing::debug!(%call_id, "Early media SDP applied to caller leg");
                                                        caller_early_sdp = Some(sdp);
                                                        session.maybe_autostart_live_quality(crate::call::quality::QualityStartWhen::EarlyMedia).await;

                                                        if !originate_recording_started
                                                            && let Some(config) = originate_ringing_config.as_ref()
                                                        {
                                                            // Start the system-managed ringback
                                                            // segment. Discarded on answer; kept
                                                            // (via the failure path's marker
                                                            // clear) when the call never connects.
                                                            let result = session
                                                                .execute_command(
                                                                    CallCommand::StartRecording {
                                                                        config: config.clone(),
                                                                    },
                                                                    None,
                                                                )
                                                                .await;
                                                            if result.success {
                                                                record_files.insert(call_id.clone(), config.path.clone());
                                                                originate_ringing_active = true;
                                                                originate_recording_started = true;
                                                                let unique_id = result
                                                                    .data
                                                                    .as_ref()
                                                                    .and_then(|d| d.get("unique_id"))
                                                                    .and_then(|v| v.as_str())
                                                                    .map(str::to_string);
                                                                gateway.read().send_to_owner(
                                                                    &crate::rwi::RecordStarted {
                                                                        call_id: call_id.clone(),
                                                                        unique_id,
                                                                    },
                                                                );
                                                            } else {
                                                                tracing::warn!(
                                                                    call_id = %call_id,
                                                                    error = %result.message.unwrap_or_else(|| "unknown error".to_string()),
                                                                    "originate record option: failed to start ringback segment at early media"
                                                                );
    }
}
                                                    }
                                                    Err(error) => {
                                                        tracing::warn!(
                                                            call_id = %call_id,
                                                            %error,
                                                            "failed to apply originate early media SDP"
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    Some(rsipstack::dialog::dialog::DialogState::Terminated(_, _)) => {}
                                    _ => {}
                                }
                            }
                            Some(command) = cmd_rx.recv() => {
                                let abort_hangup = match &command {
                                    CallCommand::Hangup(hangup) => Some((
                                        hangup.reason.as_ref().map(ToString::to_string),
                                        hangup.code,
                                    )),
                                    CallCommand::Reject { reason, .. } => Some((
                                        reason.clone().or_else(|| Some("rejected".to_string())),
                                        None,
                                    )),
                                    _ => None,
                                };
                                if let Some((reason, code)) = abort_hangup {
                                    setup_hangup = Some((reason, code));
                                    let command_result =
                                        Box::pin(session.execute_command(command, None)).await;
                                    if !command_result.success {
                                        tracing::warn!(
                                            call_id = %call_id,
                                            error = ?command_result.message,
                                            "pre-answer terminate command failed"
                                        );
                                    }
                                    break None;
                                }

                                if !SipSession::is_pre_answer_command(&command) {
                                    pending_commands.push_back(command);
                                    continue;
                                }

                                let starts_recording =
                                    matches!(&command, CallCommand::StartRecording { .. });
                                let stops_recording =
                                    matches!(&command, CallCommand::StopRecording);
                                let command_result =
                                    Box::pin(session.execute_command(command, None)).await;
                                if command_result.success {
                                    if starts_recording {
                                        originate_recording_started = true;
                                    } else if stops_recording {
                                        originate_recording_started = false;
                                        // An explicit pre-answer stop also ends
                                        // the ringback segment if it was the one rolling.
                                        originate_ringing_active = false;
                                    }
                                } else {
                                    tracing::warn!(
                                        call_id = %call_id,
                                        error = ?command_result.message,
                                        "pre-answer command failed"
                                    );
                                }
                                if session.cancel_token.is_cancelled() {
                                    break None;
                                }
                            }
                            recording_result = SipSession::recv_recorder_finished(
                                &mut session.media.recording,
                            ), if originate_recording_started => {
                                originate_recording_started = false;
                                match recording_result {
                                    Some(Ok(Some(result))) => {
                                        session.publish_recording_complete(result);
                                    }
                                    Some(Ok(None)) => {}
                                    Some(Err(error)) => {
                                        tracing::warn!(
                                            call_id = %call_id,
                                            %error,
                                            "pre-answer recording task failed"
                                        );
                                    }
                                    None => {}
                                }
                            }
                        }
                    }
                },
            ).await;
            // The invitation future is separate from SipSession until a 2xx
            // response attaches its dialog. Dropping it here is what stops the
            // pending transaction after an explicit pre-answer hangup (and
            // sends CANCEL when a provisional response has enabled it).
            drop(invitation);

            'setup: {
                match result {
                    Ok(Some(Ok((dialog, Some(resp)))))
                        if resp.status_code().kind()
                            == rsipstack::sip::StatusCodeKind::Successful =>
                    {
                        cdr_answer_time = Some(chrono::Utc::now());

                        // A successful do_invite registers the confirmed client dialog in
                        // DialogLayer. Keep its guard alive for the entire UAC session so
                        // every exit path removes that registry entry.
                        let caller_dialog_guard =
                            ClientDialogGuard::new(dialog_layer.clone(), dialog.id());

                        let final_sdp_answer = if resp.body().is_empty() {
                            None
                        } else {
                            let body_str = String::from_utf8_lossy(resp.body()).to_string();
                            if body_str.contains("v=0") {
                                Some(body_str)
                            } else {
                                None
                            }
                        };
                        let sdp_answer = final_sdp_answer.or_else(|| caller_early_sdp.clone());

                        // Attach the answered first INVITE as the primary caller
                        // (MediaBridge A). Its SDP answer is applied to the exact
                        // leg whose offer was sent above. B remains empty until a
                        // genuine second endpoint is added through call.leg_add.
                        if let Err(e) = session.attach_caller_dialog(dialog, sdp_answer).await {
                            tracing::warn!(call_id = %call_id, error = %e, "failed to complete originate media negotiation");
                            {
                                let gw = gateway.read();
                                gw.send_to_owner(&crate::rwi::CallHangup {
                                    scope: crate::rwi::CallHangupScope::Call,
                                    leg_id: None,
                                        leg_role: None,
                                    call_id: call_id.clone(),
                                    reason: Some(format!("media_setup_failed: {}", e)),
                                    hangup_by: None,
                                    sip_status: Some(resp.status_code().code()),
                                    duration_secs: None,
                                });
                            }
                            setup_end_reason = Some(CallRecordHangupReason::Failed);
                            break 'setup;
                        }

                        // Fire the connected session hooks now that the first
                        // outbound leg is confirmed and its media attached —
                        // the CC addon publishes the agent attribution
                        // (agent Ringing/Idle → Busy) for agent originates.
                        session.fire_on_call_connected_hooks(&LegId::from("caller")).await;

                        // Answered: without `[recording].record_ringing` the
                        // pre-answer ringback segment is discarded (its file
                        // is deleted; no events; no CDR entry — that is the
                        // `discard` marker's job), then the agent-side
                        // segment starts from the caller's `record`
                        // configuration, so an answered call's recording
                        // contains no ringback tone. With the flag, the
                        // discard marker is cleared first: the ringback slice
                        // finalizes as a normal `ringing` segment (events +
                        // CDR + its own upload target) before the agent-side
                        // segment starts.
                        if originate_ringing_active {
                            originate_recording_started = false;
                            if record_ringing_enabled {
                                session.clear_active_recording_discard();
                            }
                            let _ = session
                                .execute_command(CallCommand::StopRecording, None)
                                .await;
                        }
                        if !originate_recording_started
                            && let Some((path, config)) = originate_recording.as_ref()
                        {
                            let result = session
                                .execute_command(
                                    CallCommand::StartRecording {
                                        config: config.clone(),
                                    },
                                    None,
                                )
                                .await;
                            if result.success {
                                record_files.insert(call_id.clone(), path.clone());
                                let unique_id = result
                                    .data
                                    .as_ref()
                                    .and_then(|d| d.get("unique_id"))
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string);
                                gateway.read().send_to_owner(&crate::rwi::RecordStarted {
                                    call_id: call_id.clone(),
                                    unique_id,
                                });
                            } else {
                                tracing::warn!(
                                    call_id = %call_id,
                                    error = %result.message.unwrap_or_else(|| "unknown error".to_string()),
                                    "originate record option: failed to start at final media setup"
                                );
                            }
                        }

                        while let Some(command) = pending_commands.pop_front() {
                            let command_result = session
                                .execute_command(command, Some(&mut callee_evt_rx))
                                .await;
                            if !command_result.success {
                                tracing::warn!(
                                    call_id = %call_id,
                                    error = ?command_result.message,
                                    "deferred originate command failed after answer"
                                );
                            }
                        }

                        // Spawn the UAC command loop now that the caller/A dialog
                        // and its one real media connection are attached.
                        let session_cancel = cancel_token.clone();
                        let session_call_id = call_id.clone();
                        let session_join = crate::utils::spawn(async move {
                            if let Err(e) = session
                                .process_uac(
                                    caller_state_rx,
                                    callee_evt_rx,
                                    cmd_rx,
                                    caller_dialog_guard,
                                )
                                .await
                            {
                                tracing::warn!(call_id = %session_call_id, error = %e, "UAC session loop exited with error");
                            }
                            session_cancel.cancel();
                            let hangup_by = session
                                .extensions
                                .read()
                                .get::<crate::proxy::proxy_call::session_hooks::NormalizedHangupBy>()
                                .map(|value| value.0.clone());
                            session.meta.hangup_reason.clone().zip(hangup_by)
                        });

                        use crate::proxy::active_call_registry::ActiveProxyCallStatus;
                        registry.update(&call_id, |entry| {
                            entry.answered_at = Some(chrono::Utc::now());
                            entry.status = ActiveProxyCallStatus::Talking;
                        });
                        {
                            let gw = gateway.read();
                            gw.send_to_owner(&crate::rwi::CallAnswered {
                                leg_id: None,
                                leg_role: None,
                                call_id: call_id.clone(),
                            });
                        }

                        // Keep the call alive until cancelled / timed out.
                        //
                        // IMPORTANT: do not run `cleanup()` (which drops
                        // `RwiCallRecordGuard` and releases call ownership) until
                        // `process_uac` has finished. Hangup cancels this token
                        // immediately, but the session still needs its shutdown
                        // drain to emit `call_hangup` to the owning RWI session.
                        // Releasing ownership first drops that event on the floor.
                        tokio::select! {
                            _ = cancel_token.cancelled() => {
                                tracing::info!(%call_id, "Originate task cancelled");
                            }
                            _ = tokio::time::sleep(Duration::from_secs(3600)) => {
                                tracing::info!(%call_id, "Call timeout after 1 hour");
                                cancel_token.cancel();
                            }
                        }
                        let terminal_hangup = match session_join.await {
                            Ok(result) => result,
                            Err(e) => {
                                tracing::warn!(%call_id, error = %e, "UAC session join failed");
                                None
                            }
                        };
                        cleanup(cdr_ring_time, cdr_answer_time, terminal_hangup);
                        return;
                    }
                    Ok(Some(Ok((_dialog, resp_opt)))) => {
                        let sip_status = resp_opt.as_ref().map(|r| r.status_code.code());
                        setup_end_reason = Some(match sip_status {
                            // Busy / busy-everywhere → rejected.
                            Some(486) | Some(600) => CallRecordHangupReason::Rejected,
                            // No-answer family.
                            Some(408) | Some(480) | Some(487) => CallRecordHangupReason::NoAnswer,
                            _ => CallRecordHangupReason::Failed,
                        });
                        {
                            let gw = gateway.read();
                            if sip_status == Some(486) || sip_status == Some(600) {
                                gw.send_to_owner(&crate::rwi::CallBusy {
                                    leg_id: None,
                                    leg_role: Some("caller".to_string()),
                                    call_id: call_id.clone(),
                                });
                            } else if matches!(sip_status, Some(408) | Some(480) | Some(487)) {
                                gw.send_to_owner(&crate::rwi::CallNoAnswer {
                                    leg_id: None,
                                    leg_role: Some("caller".to_string()),
                                    call_id: call_id.clone(),
                                });
                            } else {
                                gw.send_to_owner(&crate::rwi::CallHangup {
                                    scope: crate::rwi::CallHangupScope::Call,
                                    leg_id: None,
                                        leg_role: None,
                                    call_id: call_id.clone(),
                                    reason: Some("originate_failed".to_string()),
                                    hangup_by: None,
                                    sip_status,
                                    duration_secs: None,
                                });
                            }
                        }
                    }
                    Ok(Some(Err(e))) => {
                        setup_end_reason = Some(CallRecordHangupReason::Failed);
                        let gw = gateway.read();
                        gw.send_to_owner(&crate::rwi::CallHangup {
                            scope: crate::rwi::CallHangupScope::Call,
                            leg_id: None,
                                leg_role: None,
                            call_id: call_id.clone(),
                            reason: Some(e.to_string()),
                            hangup_by: None,
                            sip_status: None,
                            duration_secs: None,
                        });
                    }
                    Ok(None) => {
                        let (reason, sip_status) = setup_hangup.take().unwrap_or_default();
                        // Pre-answer hangup/reject command (CTI or live quality cancelled the call).
                        setup_end_reason = Some(
                            session
                                .meta
                                .hangup_reason
                                .clone()
                                .unwrap_or(CallRecordHangupReason::Canceled),
                        );
                        let gw = gateway.read();
                        gw.send_to_owner(&crate::rwi::CallHangup {
                            scope: crate::rwi::CallHangupScope::Call,
                            leg_id: None,
                                leg_role: None,
                            call_id: call_id.clone(),
                            reason,
                            hangup_by: Some("system".to_string()),
                            sip_status,
                            duration_secs: None,
                        });
                    }
                    Err(_) => {
                        // Ring timeout — the customer leg never answered.
                        setup_end_reason = Some(CallRecordHangupReason::NoAnswer);
                        let gw = gateway.read();
                        gw.send_to_owner(&crate::rwi::CallNoAnswer {
                            leg_id: None,
                            leg_role: Some("caller".to_string()),
                            call_id: call_id.clone(),
                        });
                    }
                }
            }

            // Failed setup (rejected / no-answer / timeout / media failure):
            // the UAC session loop never started, so the `on_call_ended`
            // session hooks must fire here — otherwise an agent already moved
            // to Ringing by the first provisional stays stuck and no
            // agent-attributed `call_hangup` webhook is emitted.
            session
                .fire_on_call_ended_hooks(setup_end_reason.as_ref(), 0)
                .await;

            // Failed setup (rejected / no-answer / timeout): the ringback
            // recording is the artifact to KEEP — clear its provisional
            // discard marker so the stop below finalizes it as a normal,
            // uploaded segment with events.
            if originate_ringing_active {
                originate_recording_started = false;
                session.clear_active_recording_discard();
            }
            if originate_recording_started {
                let _ = session
                    .execute_command(CallCommand::StopRecording, None)
                    .await;
            }
            cancel_token.cancel();
            registry.remove(&call_id);
            cleanup(cdr_ring_time, cdr_answer_time, None);
        });

        Ok(CommandResult::Originated {
            call_id: req.call_id,
        })
    }

    pub async fn list_calls(&self) -> Vec<CallInfo> {
        self.call_registry
            .list_recent(100)
            .into_iter()
            .map(|entry| CallInfo {
                session_id: entry.session_id,
                caller: entry.caller,
                callee: entry.callee,
                direction: entry.direction,
                status: entry.status.to_string(),
                started_at: entry.started_at.to_rfc3339(),
                answered_at: entry.answered_at.map(|t| t.to_rfc3339()),
            })
            .collect()
    }

    async fn get_handle(&self, call_id: &str) -> Result<SipSessionHandle, CommandError> {
        self.call_registry
            .get_handle(call_id)
            .ok_or_else(|| CommandError::CallNotFound(call_id.to_string()))
    }

    /// Route an owner-routed op to the session's owning node: `Local` = apply
    /// locally (single node, owner is self, or registry miss), `Forwarded` =
    /// the owner answered. Callers (`process_command`) have already decided
    /// that this command should not short-circuit locally.
    async fn route_to_owner(
        &self,
        call_id: &str,
        op: &impl crate::proxy::cluster_forward::OwnerRoutedOp,
    ) -> Result<RoutedOutcome, CommandError> {
        let cluster_server = self.sip_server.as_ref().filter(|s| !s.cluster_peers.is_empty());
        let Some(server) = cluster_server else {
            // Single node (or no server context, e.g. unit tests): the local
            // apply is the only truth.
            return Ok(RoutedOutcome::Local);
        };
        let self_node_id = server.cluster_self_addr.as_ref().map(|a| a.to_string());
        let ami_path = server
            .proxy_config
            .load()
            .ami_path
            .clone()
            .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());
        match crate::proxy::cluster_forward::routed_op_on_owner(
            &server.forward_registry,
            &server.cluster_peers,
            self_node_id.as_deref(),
            &ami_path,
            &server.http_client,
            call_id,
            op,
            crate::proxy::cluster_forward::CLUSTER_FORWARD_TIMEOUT,
        )
        .await
        {
            crate::proxy::cluster_forward::OwnerOpOutcome::ApplyLocally
            | crate::proxy::cluster_forward::OwnerOpOutcome::UnknownCall => Ok(RoutedOutcome::Local),
            crate::proxy::cluster_forward::OwnerOpOutcome::RegistryUnavailable(e) => Err(
                CommandError::CommandFailed(format!(
                    "session registry unavailable, cannot locate '{call_id}': {e}"
                )),
            ),
            crate::proxy::cluster_forward::OwnerOpOutcome::OwnerUnreachable => {
                Err(CommandError::CallNotFound(call_id.to_string()))
            }
            crate::proxy::cluster_forward::OwnerOpOutcome::Applied(status, body) => {
                Ok(RoutedOutcome::Forwarded(status, body))
            }
        }
    }

    /// Terminal local userdata op — strictly non-forwarding (loop-safe).
    ///
    /// An ADOPTED leg hosting the root's id must NOT serve or mutate
    /// root-keyed userdata locally: `process_command` routes it to the owner
    /// when a cluster is configured, and reaching this terminal fails closed.
    fn userdata_op_local(
        &self,
        call_id: &str,
        op: crate::proxy::cluster_forward::UserdataOp,
    ) -> Result<CommandResult, CommandError> {
        if self
            .gateway
            .read()
            .meta_store
            .get_sync(call_id)
            .is_some_and(|meta| meta.is_adopted_root_key(call_id))
        {
            return Err(CommandError::CommandFailed(format!(
                "call '{call_id}' resolves to this node only through an adopted leg; \
                 its userdata lives on the owner node"
            )));
        }
        match op {
            crate::proxy::cluster_forward::UserdataOp::Set(data) => {
                let Some(map) = data.as_object().cloned() else {
                    return Err(CommandError::CommandFailed(
                        "user data must be a JSON object".to_string(),
                    ));
                };
                let mut gw = self.gateway.write();
                gw.set_user_data(&call_id.to_string(), map).map_err(|e| {
                    tracing::info!(
                        audit_event = "call_userdata_update",
                        session_id = %call_id,
                        source = "rwi",
                        result = "failure",
                        message = %e,
                        "call.set_userdata rejected"
                    );
                    match e {
                        crate::rwi::SetUserDataError::SessionNotFound => {
                            CommandError::CallNotFound(call_id.to_string())
                        }
                        crate::rwi::SetUserDataError::TooLarge { .. }
                        | crate::rwi::SetUserDataError::AdoptedLegKey => {
                            CommandError::CommandFailed(e.to_string())
                        }
                    }
                })?;
                Ok(CommandResult::Success)
            }
            crate::proxy::cluster_forward::UserdataOp::Get => {
                let gw = self.gateway.read();
                let user_data = gw.get_user_data(&call_id.to_string());
                Ok(CommandResult::UserData {
                    user_data: serde_json::Value::Object(user_data),
                })
            }
        }
    }

    /// Query a leg's recorder status, mapping transport errors onto
    /// `CommandError::CommandFailed`.
    async fn recorder_status(
        handle: &SipSessionHandle,
    ) -> Result<crate::media::media_recorder::RecorderStatus, CommandError> {
        handle
            .query_recorder_status()
            .await
            .map_err(|e| CommandError::CommandFailed(e.to_string()))
    }

    async fn call_hold(
        &self,
        call_id: &str,
        music: Option<String>,
    ) -> Result<CommandResult, CommandError> {
        let handle = self.get_handle(call_id).await?;
        let music = music.map(crate::call::domain::MediaSource::file);

        handle
            .send_command(CallCommand::Hold {
                leg_id: crate::call::domain::LegId::new("callee"),
                music,
            })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;

        let gw = self.gateway.read();
        gw.send_to_owner(&crate::rwi::MediaHoldStarted {
            call_id: call_id.to_string(),
        });

        Ok(CommandResult::Success)
    }

    async fn call_unhold(&self, call_id: &str) -> Result<CommandResult, CommandError> {
        let handle = self.get_handle(call_id).await?;

        handle
            .send_command(CallCommand::Unhold {
                leg_id: crate::call::domain::LegId::new("callee"),
            })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;

        let gw = self.gateway.read();
        gw.send_to_owner(&crate::rwi::MediaHoldStopped {
            call_id: call_id.to_string(),
        });

        Ok(CommandResult::Success)
    }

    async fn leg_add(
        &self, call_id: &str, target: &str, leg_id: Option<&str>,
        purpose: Option<crate::call::domain::LegPurpose>,
    ) -> Result<CommandResult, CommandError> {
        let handle = self.get_handle(call_id).await?;
        let leg_id = leg_id.map(str::to_owned)
            .unwrap_or_else(|| format!("leg-{}", uuid::Uuid::new_v4()));
        handle.send_command(CallCommand::LegAdd {
            source_leg: None, target: target.to_string(),
            leg_id: Some(LegId::new(&leg_id)), headers: Vec::new(),
            purpose,
        }).map_err(|error| CommandError::CommandFailed(error.to_string()))?;
        Ok(CommandResult::LegAdded {
            leg_id,
            answer: None,
        })
    }

    /// Add a leg answering `offer`; completes once the session committed the answer.
    async fn leg_add_offer(
        &self,
        call_id: &str,
        leg_id: Option<&str>,
        offer: &str,
    ) -> Result<CommandResult, CommandError> {
        let handle = self.get_handle(call_id).await?;
        let (leg_id, answer) = handle
            .add_offer_leg(leg_id.map(LegId::new), offer.to_string())
            .await
            .map_err(CommandError::CommandFailed)?;
        Ok(CommandResult::LegAdded {
            leg_id: leg_id.to_string(),
            answer: Some(answer),
        })
    }

    async fn leg_remove(&self, call_id: &str, leg_id: &str) -> Result<CommandResult, CommandError> {
        let handle = self.get_handle(call_id).await?;
        handle.send_command(CallCommand::LegRemove { leg_id: LegId::new(leg_id), reason: None })
            .map_err(|error| CommandError::CommandFailed(error.to_string()))?;
        Ok(CommandResult::Success)
    }

    async fn app_start(
        &self,
        call_id: &str,
        app_name: &str,
        params: Option<serde_json::Value>,
    ) -> Result<CommandResult, CommandError> {
        let handle = self.get_handle(call_id).await?;

        handle
            .send_command(CallCommand::StartApp {
                app_name: app_name.to_string(),
                params,
                auto_answer: false,
            })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;

        Ok(CommandResult::Success)
    }

    async fn app_stop(
        &self,
        call_id: &str,
        reason: Option<String>,
    ) -> Result<CommandResult, CommandError> {
        let handle = self.get_handle(call_id).await?;

        handle
            .send_command(CallCommand::StopApp { reason })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;

        Ok(CommandResult::Success)
    }

    async fn app_chain(
        &self,
        call_id: &str,
        app_name: String,
        params: Option<serde_json::Value>,
    ) -> Result<CommandResult, CommandError> {
        let handle = self.get_handle(call_id).await?;

        handle
            .send_command(CallCommand::StopApp {
                reason: Some("chaining".into()),
            })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;

        // Brief yield to let the app stop complete
        tokio::task::yield_now().await;

        handle
            .send_command(CallCommand::StartApp {
                app_name: app_name.clone(),
                params: params.clone(),
                auto_answer: false,
            })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;

        info!(
            call_id = %call_id,
            new_app = %app_name,
            "App chained successfully"
        );

        Ok(CommandResult::Success)
    }

    async fn media_play(
        &self,
        call_id: &str,
        source: crate::rwi::session::MediaSource,
        _interrupt_on_dtmf: bool,
        loop_playback: bool,
        leg_id: Option<String>,
    ) -> Result<CommandResult, CommandError> {
        use crate::call::domain::{MediaSource as DomainMediaSource, PlayOptions};

        let handle = self.get_handle(call_id).await?;

        let domain_source = if source.source_type == "file" || source.source_type == "url" {
            if source.source_type == "url" {
                DomainMediaSource::Url {
                    url: source.uri.unwrap_or_default(),
                }
            } else {
                DomainMediaSource::File {
                    path: source.uri.unwrap_or_default(),
                }
            }
        } else {
            DomainMediaSource::Silence
        };

        let track_id = uuid::Uuid::new_v4().to_string();
        let event_leg_id = leg_id.clone();
        handle
            .send_command(CallCommand::Play {
                leg_id: leg_id.map(LegId::new),
                source: domain_source,
                options: Some(PlayOptions {
                    loop_playback,
                    await_completion: false,
                    interrupt_on_dtmf: _interrupt_on_dtmf,
                    track_id: Some(track_id.clone()),
                    send_progress: false,
                    side_only: false,
                }),
            })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;

        let gw = self.gateway.read();
        gw.send_to_owner(&crate::rwi::MediaPlayStarted {
            call_id: call_id.to_string(),
            leg_id: event_leg_id.clone(),
            leg_role: event_leg_id.as_deref().and_then(|label| match label {
                "caller" | "callee" | "consult" => Some(label.to_string()),
                _ => None,
            }),
            track_id: track_id.clone(),
        });

        Ok(CommandResult::MediaPlay { track_id })
    }

    async fn media_stop(
        &self,
        call_id: &str,
        leg_id: Option<String>,
    ) -> Result<CommandResult, CommandError> {
        let handle = self.get_handle(call_id).await?;
        handle
            .send_command(CallCommand::StopPlayback {
                leg_id: leg_id.map(LegId::new),
            })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;
        Ok(CommandResult::Success)
    }

    async fn send_dtmf(
        &self,
        call_id: String,
        leg_id: Option<String>,
        digits: String,
    ) -> Result<CommandResult, CommandError> {
        let handle = self.get_handle(&call_id).await?;
        handle
            .send_command(CallCommand::SendDtmf {
                leg_id: leg_id.clone().map(LegId::new).unwrap_or(LegId::from("caller")),
                digits: digits.clone(),
            })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;

        // Mirror the injected digits into any active DtmfCollect tap so that
        // `dtmf.collect` observes PBX-sourced digits exactly like inbound
        // RFC2833/INFO DTMF (the tap is fed from the dispatch path for
        // inbound digits only).
        {
            let gw = self.gateway.read();
            let leg = leg_id.unwrap_or_else(|| "caller".to_string());
            for ch in digits.chars() {
                gw.feed_dtmf_tap(&crate::rwi::CallId::from(call_id.as_str()), Some(leg.clone()), ch);
            }
        }

        Ok(CommandResult::Success)
    }

    async fn dtmf_collect(&self, req: DtmfCollectRequest) -> Result<CommandResult, CommandError> {
        if req.call_id.is_empty() {
            return Err(CommandError::CallNotFound(
                "call_id is required for DtmfCollect".into(),
            ));
        }
        // Verify the call exists.
        let _ = self.get_handle(&req.call_id).await?;

        let call_id = req.call_id.clone();
        let leg_id = req.leg_id.clone().unwrap_or_else(|| "caller".to_string());
        let min_digits = req.min_digits;
        let max_digits = req.max_digits;
        let timeout_ms = req.timeout_ms;
        let terminator = req.terminator;

        let (tap_tx, mut tap_rx) = tokio::sync::mpsc::unbounded_channel::<(Option<String>, char)>();

        // Register the tap in the gateway.
        {
            let gw = self.gateway.read();
            gw.add_dtmf_tap(call_id.clone(), tap_tx);
        }

        let gateway = self.gateway.clone();

        crate::utils::spawn(async move {
            let deadline =
                tokio::time::Instant::now() + tokio::time::Duration::from_millis(timeout_ms);
            let mut collected = String::new();

            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }

                match tokio::time::timeout(remaining, tap_rx.recv()).await {
                    Ok(Some((incoming_leg, digit))) => {
                        // Filter by leg_id if specified in the request.
                        if let Some(ref filter) = req.leg_id {
                            if incoming_leg.as_deref() != Some(filter.as_str()) {
                                continue;
                            }
                        }

                        // Handle terminator.
                        if let Some(term) = terminator {
                            if digit == term {
                                if collected.len() >= min_digits as usize {
                                    let gw = gateway.read();
                                    gw.remove_dtmf_tap(&call_id);
                                    gw.send_to_owner(&crate::rwi::DtmfCollected {
                                        call_id: call_id.clone(),
                                        leg_id: leg_id.clone(),
                                        leg_role: if leg_id == "caller" {
                                            Some("caller".to_string())
                                        } else {
                                            None
                                        },
                                        digits: collected,
                                    });
                                }
                                return;
                            }
                        }

                        collected.push(digit);

                        if collected.len() >= max_digits as usize {
                            let gw = gateway.read();
                            gw.remove_dtmf_tap(&call_id);
                            gw.send_to_owner(&crate::rwi::DtmfCollected {
                                call_id: call_id.clone(),
                                leg_id: leg_id.clone(),
                                leg_role: if leg_id == "caller" {
                                    Some("caller".to_string())
                                } else {
                                    None
                                },
                                digits: collected,
                            });
                            return;
                        }
                    }
                    Ok(None) => break, // channel closed (call ended)
                    Err(_) => break,   // timeout
                }
            }

            // Timeout reached.
            let gw = gateway.read();
            gw.remove_dtmf_tap(&call_id);
            if collected.len() >= min_digits as usize {
                gw.send_to_owner(&crate::rwi::DtmfCollected {
                    call_id: call_id.clone(),
                    leg_id: leg_id.clone(),
                    leg_role: if leg_id == "caller" {
                        Some("caller".to_string())
                    } else {
                        None
                    },
                    digits: collected,
                });
            } else {
                gw.send_to_owner(&crate::rwi::DtmfCollectionTimeout {
                    call_id: call_id.clone(),
                    leg_id: leg_id.clone(),
                    leg_role: if leg_id == "caller" {
                        Some("caller".to_string())
                    } else {
                        None
                    },
                });
            }
        });

        Ok(CommandResult::Success)
    }

    async fn queue_enqueue(&self, req: QueueEnqueueRequest) -> Result<CommandResult, CommandError> {
        let _handle = self.get_handle(&req.call_id).await?;

        let queue_state = QueueState {
            queue_id: req.queue_id.clone(),
        };

        self.queue_states.insert(req.call_id.clone(), queue_state);

        let gw = self.gateway.read();
        gw.send_to_owner(&crate::rwi::QueueJoined {
            call_id: req.call_id.clone(),
            queue_id: req.queue_id.clone(),
            skill_groups: req.skill_groups.clone().filter(|g| !g.is_empty()),
            // Absent == 0 so default-priority flows keep the exact same
            // wire payload as before the field existed.
            priority: (req.priority.unwrap_or(0) != 0).then_some(req.priority.unwrap_or(0)),
            // API join — first entry, no re-entry counter.
            attempt: None,
            agent_id: None,
        });

        info!(
            call_id = %req.call_id,
            queue_id = %req.queue_id,
            "Call enqueued"
        );

        Ok(CommandResult::Success)
    }

    async fn queue_dequeue(&self, call_id: &str) -> Result<CommandResult, CommandError> {
        let _handle = self.get_handle(call_id).await?;
        let queue_id = self.queue_states.get(call_id).map(|s| s.queue_id.clone());
        self.queue_states.remove(call_id);
        if let Some(qid) = queue_id {
            let gw = self.gateway.read();
            gw.send_to_owner(&crate::rwi::QueueLeft {
                call_id: call_id.to_string(),
                queue_id: qid,
                reason: None,
                skill_groups: None,
            });
        }
        Ok(CommandResult::Success)
    }

    async fn queue_hold(&self, call_id: &str) -> Result<CommandResult, CommandError> {
        use crate::call::domain::{MediaSource as DomainMediaSource, PlayOptions};

        let handle = self.get_handle(call_id).await?;
        if !self.queue_states.contains_key(call_id) {
            return Err(CommandError::CommandFailed("Call not in queue".to_string()));
        }
        handle
            .send_command(CallCommand::Play {
                leg_id: Some(LegId::new(call_id)),
                source: DomainMediaSource::Silence,
                options: Some(PlayOptions {
                    loop_playback: true,
                    await_completion: true,
                    interrupt_on_dtmf: false,
                    track_id: None,
                    send_progress: false,
                    side_only: false,
                }),
            })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;
        let gw = self.gateway.read();
        gw.send_to_owner(&crate::rwi::MediaHoldStarted {
            call_id: call_id.to_string(),
        });
        Ok(CommandResult::Success)
    }

    async fn queue_unhold(&self, call_id: &str) -> Result<CommandResult, CommandError> {
        let handle = self.get_handle(call_id).await?;
        if !self.queue_states.contains_key(call_id) {
            return Err(CommandError::CommandFailed("Call not in queue".to_string()));
        }
        handle
            .send_command(CallCommand::StopPlayback {
                leg_id: Some(LegId::new(call_id)),
            })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;
        let gw = self.gateway.read();
        gw.send_to_owner(&crate::rwi::MediaHoldStopped {
            call_id: call_id.to_string(),
        });
        Ok(CommandResult::Success)
    }

    async fn queue_set_priority(
        &self,
        call_id: &str,
        priority: u32,
    ) -> Result<CommandResult, CommandError> {
        self.get_handle(call_id).await?;

        if !self.queue_states.contains_key(call_id) {
            return Err(CommandError::CommandFailed("Call not in queue".to_string()));
        }

        // Runtime priority bump: update the caller's UNCLAIMED shared-queue
        // row — the strict-FIFO gate and monitor ordering read that row, so
        // the new priority takes effect on the next dispatch decision.
        let shared_db = self.gateway.read().shared_queue_db();
        match shared_db {
            // No CC addon / shared queue → in-memory only. Preserves the
            // legacy success semantics for existing integrations.
            None => {
                info!(call_id = %call_id, priority = %priority,
                    "Queue priority updated (no shared-queue DB — in-memory only)");
                Ok(CommandResult::Success)
            }
            Some(db) => {
                // Priority write goes through the addon that owns the
                // shared-queue table (contact center) via the addon registry —
                // core never names the addon.
                let clamped = crate::call::clamp_priority_u32_to_i32(priority);
                let updated = match self
                    .sip_server
                    .as_ref()
                    .and_then(|s| s.addon_registry.clone())
                {
                    Some(registry) => {
                        registry
                            .shared_queue_update_priority(&db, call_id, clamped)
                            .await
                    }
                    None => false,
                };
                if updated {
                    info!(call_id = %call_id, priority = %clamped, "Queue priority updated");
                    Ok(CommandResult::Success)
                } else {
                    Err(CommandError::CommandFailed(format!(
                        "No unclaimed shared-queue row for call {call_id}"
                    )))
                }
            }
        }
    }

    async fn queue_assign_agent(
        &self,
        call_id: &str,
        agent_id: &str,
    ) -> Result<CommandResult, CommandError> {
        self.get_handle(call_id).await?;

        let queue_id = {
            let state = self
                .queue_states
                .get(call_id)
                .ok_or_else(|| CommandError::CommandFailed("Call not in queue".to_string()))?;
            state.queue_id.clone()
        };

        let gw = self.gateway.read();
        gw.broadcast(&crate::rwi::QueueAgentOffered {
            call_id: call_id.to_string(),
            queue_id: queue_id.clone(),
            agent_id: agent_id.to_string(),
            leg_id: None,
            leg_role: Some("agent".to_string()),
        });

        info!(call_id = %call_id, agent_id = %agent_id, "Agent assigned to queue call");
        Ok(CommandResult::Success)
    }

    async fn queue_requeue(
        &self,
        call_id: &str,
        queue_id: &str,
        priority: Option<u32>,
        skill_groups: Option<Vec<String>>,
    ) -> Result<CommandResult, CommandError> {
        self.get_handle(call_id).await?;

        let old_queue_id = {
            let mut state = self
                .queue_states
                .get_mut(call_id)
                .ok_or_else(|| CommandError::CommandFailed("Call not in queue".to_string()))?;
            let old = state.queue_id.clone();
            state.queue_id = queue_id.to_string();
            old
        };

        let gw = self.gateway.read();
        gw.broadcast(&crate::rwi::QueueLeft {
            call_id: call_id.to_string(),
            queue_id: old_queue_id,
            reason: Some("requeued".to_string()),
            skill_groups: None,
        });

        gw.broadcast(&crate::rwi::QueueJoined {
            call_id: call_id.to_string(),
            queue_id: queue_id.to_string(),
            skill_groups: skill_groups.filter(|g| !g.is_empty()),
            // The shared-queue tap re-registers the row from this event —
            // carry the requested priority (or drop the field at the default
            // tier) so a requeue never resets a caller to priority 0.
            priority: priority.filter(|p| *p != 0),
            // API requeue — the ACD re-entry counter lives in the queue app;
            // this command path reports via queue_left/rejoined pairing.
            attempt: None,
            agent_id: None,
        });

        info!(call_id = %call_id, new_queue = %queue_id, priority = ?priority, "Call requeued");
        Ok(CommandResult::Success)
    }

    async fn record_start(&self, req: RecordStartRequest) -> Result<CommandResult, CommandError> {
        use crate::call::domain::RecordConfig;

        let handle = self.get_handle(&req.call_id).await?;
        let status = Self::recorder_status(&handle).await?;
        if status.active {
            return Err(CommandError::CommandFailed(
                "Recording is already in progress".to_string(),
            ));
        }

        let path = req.storage.path.clone();
        let channels = req.channels().map_err(CommandError::CommandFailed)?;
        // Mint the recording id here: the command channel is fire-and-forget,
        // so the reply cannot carry the session-generated id back. The session
        // honors `config.unique_id`, keeping `record_started`,
        // `record_stopped` and `recording_metadata_available` consistent.
        let unique_id = uuid::Uuid::new_v4().to_string();
        handle
            .send_command(CallCommand::StartRecording {
                config: RecordConfig {
                    path: path.clone(),
                    max_duration_secs: req.max_duration_secs,
                    beep: req.beep.unwrap_or(false),
                    format: None,
                    channels: Some(channels),
                    mono_caller_only: Some(false),
                    segment_type: req.segment_type.clone(),
                    segment_id: req.id.clone(),
                    label: req.label.clone(),
                    notify_app: Some(false),
                    unique_id: Some(unique_id.clone()),
                    discard: None,
                },
            })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;
        let status = Self::recorder_status(&handle).await?;
        if !status.active {
            return Err(CommandError::CommandFailed(
                "Recording failed to start".to_string(),
            ));
        }
        if let Some(path) = status.file_path {
            self.record_files.insert(req.call_id.clone(), path);
        } else if !path.trim().is_empty() {
            self.record_files.insert(req.call_id.clone(), path);
        }
        let gw = self.gateway.read();
        gw.send_to_owner(&crate::rwi::RecordStarted {
            call_id: req.call_id.clone(),
            unique_id: Some(unique_id),
        });
        Ok(CommandResult::Success)
    }

    async fn record_pause(&self, call_id: &str) -> Result<CommandResult, CommandError> {
        let handle = self.get_handle(call_id).await?;
        let status = Self::recorder_status(&handle).await?;
        if !status.active {
            return Err(CommandError::CommandFailed(
                "No recording in progress".to_string(),
            ));
        }
        handle
            .send_command(CallCommand::PauseRecording)
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;
        let status = Self::recorder_status(&handle).await?;
        if !status.paused {
            return Err(CommandError::CommandFailed(
                "Recording failed to pause".to_string(),
            ));
        }
        let gw = self.gateway.read();
        gw.send_to_owner(&crate::rwi::RecordPaused {
            call_id: call_id.to_string(),
        });
        Ok(CommandResult::Success)
    }

    async fn record_resume(&self, call_id: &str) -> Result<CommandResult, CommandError> {
        let handle = self.get_handle(call_id).await?;
        let status = Self::recorder_status(&handle).await?;
        if !status.active {
            return Err(CommandError::CommandFailed(
                "No recording in progress".to_string(),
            ));
        }
        handle
            .send_command(CallCommand::ResumeRecording)
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;
        let status = Self::recorder_status(&handle).await?;
        if !status.active || status.paused {
            return Err(CommandError::CommandFailed(
                "Recording failed to resume".to_string(),
            ));
        }
        let gw = self.gateway.read();
        gw.send_to_owner(&crate::rwi::RecordResumed {
            call_id: call_id.to_string(),
        });
        Ok(CommandResult::Success)
    }

    async fn record_stop(&self, call_id: &str) -> Result<CommandResult, CommandError> {
        let handle = self.get_handle(call_id).await?;
        let status = Self::recorder_status(&handle).await?;
        if !status.active {
            return Err(CommandError::CommandFailed(
                "No recording in progress".to_string(),
            ));
        }
        let file_path = status.file_path;
        handle
            .send_command(CallCommand::StopRecording)
            .map_err(|error| CommandError::CommandFailed(error.to_string()))?;
        let status = Self::recorder_status(&handle).await?;
        if status.active {
            return Err(CommandError::CommandFailed(
                "Recording failed to stop".to_string(),
            ));
        }
        if let Some(path) = status.file_path.or(file_path) {
            self.record_files.insert(call_id.to_string(), path);
        }
        Ok(CommandResult::Success)
    }

    async fn sip_message(
        &self,
        call_id: &str,
        content_type: &str,
        body: &str,
    ) -> Result<CommandResult, CommandError> {
        if self.sip_server.is_none() {
            return Err(CommandError::CommandFailed(
                "SIP server not available".to_string(),
            ));
        }
        let handle = self.get_handle(call_id).await?;
        handle
            .send_command(CallCommand::SendSipMessage {
                content_type: content_type.to_string(),
                body: body.to_string(),
            })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;
        let gw = self.gateway.read();
        gw.send_to_owner(&crate::rwi::SipMessageReceived {
            call_id: call_id.to_string(),
            content_type: content_type.to_string(),
            body: body.to_string(),
        });
        Ok(CommandResult::Success)
    }

    /// `call.answer_device`: resolve the ringing leg's device and send it a
    /// `NOTIFY` with `Event: talk`. Waits outside the session loop for the
    /// device's answer, so a phone without remote-answer support is reported
    /// (e.g. `489 Bad Event`) instead of silently doing nothing.
    async fn answer_device(
        &self,
        call_id: &str,
        leg_id: Option<&str>,
    ) -> Result<CommandResult, CommandError> {
        let Some(server) = self.sip_server.clone() else {
            return Err(CommandError::CommandFailed(
                "SIP server not available".to_string(),
            ));
        };
        let handle = self.get_handle(call_id).await?;
        let (reply, target) = tokio::sync::oneshot::channel();
        handle
            .send_command(CallCommand::DeviceAnswerTarget {
                leg_id: leg_id.map(str::to_string),
                reply,
            })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;
        let target = target
            .await
            .map_err(|_| CommandError::CommandFailed("call ended".to_string()))?
            .map_err(CommandError::CommandFailed)?
            .0;
        let device = target.callee.to_string();
        let sent = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::call::sip::send_talk_notify(
                &server.dialog_layer,
                server.endpoint.inner.clone(),
                target,
            ),
        )
        .await;
        match sent {
            Ok(Ok(Some(response))) if response.status_code.kind()
                == rsipstack::sip::StatusCodeKind::Successful =>
            {
                tracing::info!(%call_id, %device, status = %response.status_code, "Device accepted remote answer");
                Ok(CommandResult::Success)
            }
            Ok(Ok(Some(response))) => Err(CommandError::CommandFailed(format!(
                "device {device} rejected the talk event: {}",
                response.status_code
            ))),
            Ok(Ok(None)) | Err(_) => Err(CommandError::CommandFailed(format!(
                "device {device} did not answer the talk event"
            ))),
            Ok(Err(e)) => Err(CommandError::CommandFailed(format!(
                "talk NOTIFY to {device} failed: {e}"
            ))),
        }
    }

    async fn sip_message_pager(
        &self,
        aor: &str,
        contact: Option<&str>,
        from: Option<&str>,
        content_type: &str,
        body: &str,
        timeout_ms: Option<u64>,
    ) -> Result<CommandResult, CommandError> {
        const DEFAULT_PAGER_TIMEOUT_MS: u64 = 5_000;
        const MAX_PAGER_TIMEOUT_MS: u64 = 30_000;

        let Some(server) = self.sip_server.as_ref() else {
            return Err(CommandError::CommandFailed(
                "SIP server not available".to_string(),
            ));
        };
        let timeout_ms = match timeout_ms {
            Some(0) => {
                return Err(CommandError::CommandFailed(
                    "timeout_ms must be greater than 0".to_string(),
                ));
            }
            Some(ms) => ms.min(MAX_PAGER_TIMEOUT_MS),
            None => DEFAULT_PAGER_TIMEOUT_MS,
        };
        let timeout = std::time::Duration::from_millis(timeout_ms);
        match crate::call::sip::send_pager_message_to_aor(
            server,
            aor,
            from,
            contact,
            content_type,
            body.as_bytes(),
            timeout,
        )
        .await
        {
            Ok(outcome) => Ok(CommandResult::PagerMessageSent {
                contact: outcome.contact,
                sip_status: outcome.sip_status,
            }),
            Err(crate::call::sip::PagerSendError::NotRegistered(msg)) => {
                Err(CommandError::NotRegistered(msg))
            }
            Err(crate::call::sip::PagerSendError::Timeout(msg)) => Err(CommandError::Timeout(msg)),
            Err(crate::call::sip::PagerSendError::Failed(msg)) => {
                Err(CommandError::CommandFailed(msg))
            }
        }
    }

    async fn sip_notify(
        &self,
        call_id: &str,
        event: &str,
        content_type: &str,
        body: &str,
    ) -> Result<CommandResult, CommandError> {
        if self.sip_server.is_none() {
            return Err(CommandError::CommandFailed(
                "SIP server not available".to_string(),
            ));
        }
        let handle = self.get_handle(call_id).await?;
        handle
            .send_command(CallCommand::SendSipNotify {
                event: event.to_string(),
                content_type: content_type.to_string(),
                body: body.to_string(),
            })
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;
        let gw = self.gateway.read();
        gw.send_to_owner(&crate::rwi::SipNotifyReceived {
            call_id: call_id.to_string(),
            event: event.to_string(),
            content_type: content_type.to_string(),
            body: body.to_string(),
        });
        Ok(CommandResult::Success)
    }

    async fn sip_options_ping(&self, call_id: &str) -> Result<CommandResult, CommandError> {
        if self.sip_server.is_none() {
            return Err(CommandError::CommandFailed(
                "SIP server not available".to_string(),
            ));
        }
        let handle = self.get_handle(call_id).await?;
        handle
            .send_command(CallCommand::SendSipOptionsPing)
            .map_err(|e| CommandError::CommandFailed(e.to_string()))?;
        Ok(CommandResult::Success)
    }

    async fn conference_create(
        &self,
        req: ConferenceCreateRequest,
    ) -> Result<CommandResult, CommandError> {
        let conf_id = req.conf_id.clone();

        let manager = self.conference_manager();
        let max_participants = req.max_members.map(|m| m as usize);
        let host_leg_id = req.host_call_id.map(|h| LegId::new(&h));
        let max_dur = req.max_duration_secs;

        if let Err(e) = manager
            .create_conference_ex(
                conf_id.clone().into(),
                max_participants,
                host_leg_id,
                max_dur,
            )
            .await
        {
            let gw = self.gateway.read();
            gw.broadcast(&crate::rwi::ConferenceError {
                conf_id: conf_id.clone(),
                error: e.to_string(),
            });
            return Err(CommandError::CommandFailed(e.to_string()));
        }

        let gw = self.gateway.read();
        gw.broadcast(&crate::rwi::ConferenceCreated {
            conf_id: conf_id.clone(),
            call_id: None,
            consult_session_id: None,
            consult_parent_session_id: None,
            conference_mode: None,
        });

        info!(conf_id = %conf_id, "Conference created");
        Ok(CommandResult::ConferenceCreated { conf_id })
    }

    /// Shared driver for per-member conference ops (add/remove/mute/unmute):
    /// run the manager op, broadcast a ConferenceError on failure, else
    /// broadcast the success event and return the success result.
    async fn run_conference_member_op<E, F, T, R>(
        &self,
        conf_id: &str,
        call_id: &str,
        op: F,
        success_event: E,
        success: R,
        action: &str,
    ) -> Result<CommandResult, CommandError>
    where
        F: std::future::Future<Output = anyhow::Result<T>>,
        E: crate::rwi::RwiEventSpec,
        R: FnOnce(String, String) -> CommandResult,
    {
        if let Err(e) = op.await {
            let gw = self.gateway.read();
            gw.broadcast(&crate::rwi::ConferenceError {
                conf_id: conf_id.to_string(),
                error: e.to_string(),
            });
            return Err(CommandError::CommandFailed(e.to_string()));
        }

        let gw = self.gateway.read();
        gw.broadcast(&success_event);

        info!(conf_id = %conf_id, call_id = %call_id, "Conference member {}", action);
        Ok(success(conf_id.to_string(), call_id.to_string()))
    }

    async fn conference_add(
        &self,
        conf_id: &str,
        call_id: &str,
    ) -> Result<CommandResult, CommandError> {
        self.get_handle(call_id).await?;

        let manager = self.conference_manager();
        self.run_conference_member_op(
            conf_id,
            call_id,
            manager.add_participant(&conf_id.into(), LegId::new(call_id)),
            crate::rwi::ConferenceMemberJoined {
                conf_id: conf_id.to_string(),
                call_id: call_id.to_string(),
                consult_session_id: None,
                consult_parent_session_id: None,
                leg_id: None,
                leg_role: None,
                member_role: None,
                member_agent_id: None,
                conference_mode: None,
            },
            |conf_id, call_id| CommandResult::ConferenceMemberAdded { conf_id, call_id },
            "added",
        )
        .await
    }

    async fn conference_remove(
        &self,
        conf_id: &str,
        call_id: &str,
    ) -> Result<CommandResult, CommandError> {
        let manager = self.conference_manager();
        self.run_conference_member_op(
            conf_id,
            call_id,
            manager.remove_participant(&conf_id.into(), &LegId::new(call_id)),
            crate::rwi::ConferenceMemberLeft {
                conf_id: conf_id.to_string(),
                call_id: call_id.to_string(),
                consult_session_id: None,
                consult_parent_session_id: None,
                direction: None,
                session_id: None,
                leg_id: None,
                leg_role: None,
                member_role: None,
                left_reason: None,
                agent_id: None,
                agent_name: None,
                conference_mode: None,
            },
            |conf_id, call_id| CommandResult::ConferenceMemberRemoved { conf_id, call_id },
            "removed",
        )
        .await
    }

    async fn conference_mute(
        &self,
        conf_id: &str,
        call_id: &str,
    ) -> Result<CommandResult, CommandError> {
        let manager = self.conference_manager();
        self.run_conference_member_op(
            conf_id,
            call_id,
            manager.mute_participant(&conf_id.into(), &LegId::new(call_id)),
            crate::rwi::ConferenceMemberMuted {
                conf_id: conf_id.to_string(),
                call_id: call_id.to_string(),
            },
            |conf_id, call_id| CommandResult::ConferenceMemberMuted { conf_id, call_id },
            "muted",
        )
        .await
    }

    async fn conference_unmute(
        &self,
        conf_id: &str,
        call_id: &str,
    ) -> Result<CommandResult, CommandError> {
        let manager = self.conference_manager();
        self.run_conference_member_op(
            conf_id,
            call_id,
            manager.unmute_participant(&conf_id.into(), &LegId::new(call_id)),
            crate::rwi::ConferenceMemberUnmuted {
                conf_id: conf_id.to_string(),
                call_id: call_id.to_string(),
            },
            |conf_id, call_id| CommandResult::ConferenceMemberUnmuted { conf_id, call_id },
            "unmuted",
        )
        .await
    }

    async fn conference_destroy(&self, conf_id: &str) -> Result<CommandResult, CommandError> {
        let manager = self.conference_manager();
        if let Err(e) = manager.destroy_conference(&conf_id.into()).await {
            let gw = self.gateway.read();
            gw.broadcast(&crate::rwi::ConferenceError {
                conf_id: conf_id.to_string(),
                error: e.to_string(),
            });
            return Err(CommandError::CommandFailed(e.to_string()));
        }

        let gw = self.gateway.read();
        gw.broadcast(&crate::rwi::ConferenceDestroyed {
            conf_id: conf_id.to_string(),
        });

        info!(conf_id = %conf_id, "Conference destroyed");
        Ok(CommandResult::ConferenceDestroyed {
            conf_id: conf_id.to_string(),
        })
    }

    async fn conference_end(
        &self,
        conf_id: &str,
        host_call_id: &str,
    ) -> Result<CommandResult, CommandError> {
        let manager = self.conference_manager();
        let host_leg = LegId::new(host_call_id);
        let conf_id_obj = ConferenceId::from(conf_id);

        let removed = match manager.end_by_host(&conf_id_obj, &host_leg).await {
            Ok(legs) => legs,
            Err(e) => {
                let gw = self.gateway.read();
                gw.broadcast(&crate::rwi::ConferenceError {
                    conf_id: conf_id.to_string(),
                    error: e.to_string(),
                });
                return Err(CommandError::CommandFailed(e.to_string()));
            }
        };

        let gw = self.gateway.read();
        gw.broadcast(&crate::rwi::ConferenceEndedByHost {
            conf_id: conf_id.to_string(),
            host_call_id: host_call_id.to_string(),
            removed_call_ids: removed.iter().map(|l| l.to_string()).collect(),
        });

        info!(conf_id = %conf_id, host_call_id = %host_call_id, "Conference ended by host");
        Ok(CommandResult::ConferenceDestroyed {
            conf_id: conf_id.to_string(),
        })
    }

    async fn conference_merge(
        &self,
        conf_id: &str,
        call_id: &str,
        consultation_call_id: &str,
    ) -> Result<CommandResult, CommandError> {
        let manager = self.conference_manager();
        if manager.get_conference(&conf_id.into()).await.is_none() {
            return Err(CommandError::CommandFailed(format!(
                "conference {} not found",
                conf_id
            )));
        }

        self.get_handle(call_id).await?;
        self.get_handle(consultation_call_id).await?;

        {
            let gw = self.gateway.read();
            gw.broadcast(&crate::rwi::ConferenceMergeRequested {
                call_id: call_id.to_string(),
                consultation_call_id: consultation_call_id.to_string(),
            });
        }

        info!(
            conf_id = %conf_id,
            call_id = %call_id,
            consultation_call_id = %consultation_call_id,
            "Conference merge requested"
        );

        if manager
            .get_conference_id_for_leg(&LegId::new(call_id))
            .await
            .is_none()
        {
            let _ = self.conference_add(conf_id, call_id).await;
        }

        match self.conference_add(conf_id, consultation_call_id).await {
            Ok(_) => {
                // Ensure both legs are unheld after merge so media flows correctly
                if let Some(handle) = self.call_registry.get_handle(call_id) {
                    let _ = handle.send_command(CallCommand::Unhold {
                        leg_id: LegId::new(call_id),
                    });
                }
                if let Some(handle) = self.call_registry.get_handle(consultation_call_id) {
                    let _ = handle.send_command(CallCommand::Unhold {
                        leg_id: LegId::new(consultation_call_id),
                    });
                }

                let gw = self.gateway.read();
                gw.broadcast(&crate::rwi::ConferenceMerged {
                    conf_id: conf_id.to_string(),
                    call_id: call_id.to_string(),
                });

                info!(conf_id = %conf_id, "Conference merge successful");
                Ok(CommandResult::Success)
            }
            Err(e) => {
                let gw = self.gateway.read();
                gw.broadcast(&crate::rwi::ConferenceError {
                    conf_id: conf_id.to_string(),
                    error: e.to_string(),
                });

                gw.broadcast(&crate::rwi::ConferenceMergeFailed {
                    conf_id: conf_id.to_string(),
                    call_id: call_id.to_string(),
                    reason: e.to_string(),
                });

                warn!(conf_id = %conf_id, error = %e, "Conference merge failed");
                Err(CommandError::CommandFailed(format!(
                    "Failed to merge consultation call: {}",
                    e
                )))
            }
        }
    }

    async fn conference_seat_replace(
        &self,
        conf_id: &str,
        old_call_id: &str,
        new_call_id: &str,
    ) -> Result<CommandResult, CommandError> {
        let manager = self.conference_manager();
        if manager.get_conference(&conf_id.into()).await.is_none() {
            return Err(CommandError::CommandFailed(format!(
                "conference {} not found",
                conf_id
            )));
        }

        self.get_handle(old_call_id).await?;
        self.get_handle(new_call_id).await?;

        {
            let gw = self.gateway.read();
            gw.broadcast(&crate::rwi::ConferenceSeatReplaceStarted {
                conf_id: conf_id.to_string(),
                old_call_id: old_call_id.to_string(),
                new_call_id: new_call_id.to_string(),
            });
        }

        let old_leg = LegId::new(old_call_id);
        let new_leg = LegId::new(new_call_id);
        let old_was_member = manager.get_conference_id_for_leg(&old_leg).await.is_some();

        // Add new participant first so the conference never becomes empty
        match manager
            .add_participant(&conf_id.into(), new_leg.clone())
            .await
        {
            Ok(_) => {
                {
                    let gw = self.gateway.read();
                    gw.broadcast(&crate::rwi::ConferenceMemberJoined {
                        conf_id: conf_id.to_string(),
                        call_id: new_call_id.to_string(),
                        consult_session_id: None,
                        consult_parent_session_id: None,
                        leg_id: None,
                        leg_role: None,
                        member_role: None,
                        member_agent_id: None,
                        conference_mode: None,
                    });
                }

                // Now remove old participant
                if old_was_member {
                    if let Err(e) = manager.remove_participant(&conf_id.into(), &old_leg).await {
                        warn!(conf_id = %conf_id, old_call_id = %old_call_id, error = %e, "Failed to remove old participant during seat replace");
                    }

                    {
                        let gw = self.gateway.read();
                        gw.broadcast(&crate::rwi::ConferenceMemberLeft {
                            conf_id: conf_id.to_string(),
                            call_id: old_call_id.to_string(),
                            consult_session_id: None,
                            consult_parent_session_id: None,
                            direction: None,
                            session_id: None,
                            leg_id: None,
                            leg_role: None,
                            member_role: None,
                            left_reason: None,
                            agent_id: None,
                            agent_name: None,
                            conference_mode: None,
                        });
                    }
                }

                if old_was_member && let Ok(handle) = self.get_handle(old_call_id).await {
                    let _ = handle
                        .send_command_async(CallCommand::Hangup(
                            crate::call::domain::HangupCommand::local(
                                "conference_seat_replace",
                                Some(crate::callrecord::CallRecordHangupReason::BySystem),
                                Some(200),
                            ),
                        ))
                        .await;
                }

                let gw = self.gateway.read();
                gw.broadcast(&crate::rwi::ConferenceSeatReplaceSucceeded {
                    conf_id: conf_id.to_string(),
                    old_call_id: old_call_id.to_string(),
                    new_call_id: new_call_id.to_string(),
                });

                Ok(CommandResult::Success)
            }
            Err(e) => {
                // New participant could not be added; old one was never removed,
                // so no rollback is needed
                let gw = self.gateway.read();
                gw.broadcast(&crate::rwi::ConferenceSeatReplaceFailed {
                    conf_id: conf_id.to_string(),
                    old_call_id: old_call_id.to_string(),
                    new_call_id: new_call_id.to_string(),
                    reason: e.to_string(),
                });

                Err(CommandError::CommandFailed(format!(
                    "Failed to add new participant: {}",
                    e
                )))
            }
        }
    }

    async fn set_ringback_source(
        &self,
        target_call_id: &str,
        source_call_id: &str,
    ) -> Result<CommandResult, CommandError> {
        self.get_handle(target_call_id).await?;
        self.get_handle(source_call_id).await?;
        let event = crate::rwi::MediaRingbackPassthroughStarted {
            source: source_call_id.to_string(),
            target: target_call_id.to_string(),
        };
        let gw = self.gateway.read();
        gw.send_to_owner_at(&target_call_id.to_string(), &event);
        gw.send_to_owner_at(&source_call_id.to_string(), &event);
        Ok(CommandResult::Success)
    }

    /// Shared driver for supervisor listen/whisper/barge/takeover: dispatch the
    /// mode command to the target session and fan the "started" event out to
    /// the supervisor, target, and (optionally) agent-owner sessions.
    ///
    /// Barge/whisper/takeover carry an execution receipt, so a failure inside
    /// the target session surfaces as a failed command response instead of a
    /// "started" event with no media change (the old fire-and-forget behavior
    /// reported success while the session-level leg lookup was still failing,
    /// or — for takeover — while the agent kick had been silently skipped).
    async fn start_supervisor_mode<E>(
        &self,
        action: &str,
        mut command: CallCommand,
        event: E,
        supervisor_call_id: &str,
        target_call_id: &str,
        agent_leg: Option<&str>,
    ) -> Result<CommandResult, CommandError>
    where
        E: crate::rwi::RwiEventSpec,
    {
        let mixer_id = format!("supervisor-{}-{}", supervisor_call_id, target_call_id);
        tracing::info!(
            "supervisor_{}: creating mixer id={} sup={} target={}",
            action,
            mixer_id,
            supervisor_call_id,
            target_call_id
        );

        let handle = self.get_handle(target_call_id).await?;
        // Barge/whisper/takeover have a receipt slot; listen keeps its
        // verified fire-and-forget semantics (it only bridges legs, has no
        // kick step, and its media-level e2e covers the success path).
        let receipt = match &mut command {
            CallCommand::SupervisorBarge { reply, .. }
            | CallCommand::SupervisorWhisper { reply, .. }
            | CallCommand::SupervisorTakeover { reply, .. } => {
                let (tx, rx) = tokio::sync::oneshot::channel();
                *reply = Some(tx);
                Some(rx)
            }
            _ => None,
        };
        handle.send_command(command).map_err(|error| {
            CommandError::CommandFailed(format!(
                "failed to dispatch supervisor {action} to the target session: {error}"
            ))
        })?;
        if let Some(receipt) = receipt {
            // The session applies the mode change (bridges + supervisor join)
            // inline in its command loop; five seconds covers bridge setup
            // with ample headroom.
            let result = tokio::time::timeout(std::time::Duration::from_secs(5), receipt)
                .await
                .map_err(|_| {
                    CommandError::Timeout(format!(
                        "supervisor {action} timed out waiting for the target session"
                    ))
                })?
                .map_err(|_| {
                    CommandError::CommandFailed(format!(
                        "target session dropped the supervisor {action} command"
                    ))
                })?;
            if !result.success {
                return Err(CommandError::CommandFailed(result.message.unwrap_or_else(
                    || format!("supervisor {action} failed in the target session"),
                )));
            }
        }

        info!(
            audit_event = "supervisor_action",
            action = %format!("{}_start", action),
            supervisor_call_id = %supervisor_call_id,
            target_call_id = %target_call_id,
            agent_leg = ?agent_leg,
            result = "success",
            "Supervisor {} mode started", action
        );
        self.audit.submit(crate::audit::AuditEvent {
            actor: self.audit_actor.clone(),
            action: format!("supervisor.{}", action),
            resource: "call".into(),
            resource_id: Some(target_call_id.to_string()),
            method: None,
            path: None,
            status: None,
            source_ip: None,
            before: None,
            after: Some(serde_json::json!({
                "supervisor_call_id": supervisor_call_id,
                "agent_leg": agent_leg,
            })),
        });

        self.gateway
            .read()
            .send_to_owner_at(&supervisor_call_id.to_string(), &event);
        if self.get_handle(target_call_id).await.is_ok() {
            self.gateway
                .read()
                .send_to_owner_at(&target_call_id.to_string(), &event);
        }
        if let Some(agent_leg) = agent_leg
            && !agent_leg.is_empty()
            && self.get_handle(agent_leg).await.is_ok()
        {
            self.gateway
                .read()
                .send_to_owner_at(&agent_leg.to_string(), &event);
        }
        Ok(CommandResult::Success)
    }

    async fn supervisor_listen(
        &self,
        supervisor_call_id: &str,
        target_call_id: &str,
    ) -> Result<CommandResult, CommandError> {
        self.start_supervisor_mode(
            "listen",
            CallCommand::SupervisorListen {
                supervisor_leg: LegId::new(supervisor_call_id),
                target_leg: LegId::new(target_call_id),
                supervisor_session_id: Some(supervisor_call_id.to_string()),
            },
            crate::rwi::SupervisorListenStarted {
                supervisor_call_id: supervisor_call_id.to_string(),
                target_call_id: target_call_id.to_string(),
            },
            supervisor_call_id,
            target_call_id,
            None,
        )
        .await
    }

    async fn supervisor_whisper(
        &self,
        supervisor_call_id: &str,
        target_call_id: &str,
        agent_leg: &str,
    ) -> Result<CommandResult, CommandError> {
        self.start_supervisor_mode(
            "whisper",
            CallCommand::SupervisorWhisper {
                supervisor_leg: LegId::new(supervisor_call_id),
                target_leg: LegId::new(target_call_id),
                // Cross-session: the supervisor leg lives in the supervisor's
                // own session — mirror listen so the target session routes
                // the join through the conference instead of failing the
                // supervisor's session id against its caller/callee legs.
                supervisor_session_id: Some(supervisor_call_id.to_string()),
                agent_leg: (!agent_leg.is_empty()).then(|| agent_leg.to_string()),
                reply: None,
            },
            crate::rwi::SupervisorWhisperStarted {
                supervisor_call_id: supervisor_call_id.to_string(),
                target_call_id: target_call_id.to_string(),
            },
            supervisor_call_id,
            target_call_id,
            Some(agent_leg),
        )
        .await
    }

    async fn supervisor_barge(
        &self,
        supervisor_call_id: &str,
        target_call_id: &str,
        agent_leg: &str,
    ) -> Result<CommandResult, CommandError> {
        self.start_supervisor_mode(
            "barge",
            CallCommand::SupervisorBarge {
                supervisor_leg: LegId::new(supervisor_call_id),
                target_leg: LegId::new(target_call_id),
                // Cross-session: mirror listen/whisper (see above).
                supervisor_session_id: Some(supervisor_call_id.to_string()),
                reply: None,
            },
            crate::rwi::SupervisorBargeStarted {
                supervisor_call_id: supervisor_call_id.to_string(),
                target_call_id: target_call_id.to_string(),
            },
            supervisor_call_id,
            target_call_id,
            Some(agent_leg),
        )
        .await
    }

    async fn supervisor_takeover(
        &self,
        supervisor_call_id: &str,
        target_call_id: &str,
    ) -> Result<CommandResult, CommandError> {
        self.start_supervisor_mode(
            "takeover",
            CallCommand::SupervisorTakeover {
                supervisor_leg: LegId::new(supervisor_call_id),
                target_leg: LegId::new(target_call_id),
                supervisor_session_id: Some(supervisor_call_id.to_string()),
                reply: None,
            },
            crate::rwi::SupervisorTakeoverStarted {
                supervisor_call_id: supervisor_call_id.to_string(),
                target_call_id: target_call_id.to_string(),
            },
            supervisor_call_id,
            target_call_id,
            None,
        )
        .await
    }

    async fn supervisor_stop(
        &self,
        supervisor_call_id: &str,
        target_call_id: &str,
    ) -> Result<CommandResult, CommandError> {
        if let Ok(handle) = self.get_handle(target_call_id).await {
            let _ = handle.send_command(CallCommand::SupervisorStop {
                supervisor_leg: LegId::new(supervisor_call_id),
            });
        }

        info!(
            audit_event = "supervisor_action",
            action = "stop",
            supervisor_call_id = %supervisor_call_id,
            target_call_id = %target_call_id,
            result = "success",
            "Supervisor mode stopped"
        );
        self.audit.submit(crate::audit::AuditEvent {
            actor: self.audit_actor.clone(),
            action: "supervisor.stop".into(),
            resource: "call".into(),
            resource_id: Some(target_call_id.to_string()),
            method: None,
            path: None,
            status: None,
            source_ip: None,
            before: None,
            after: Some(serde_json::json!({
                "supervisor_call_id": supervisor_call_id,
            })),
        });

        let event = crate::rwi::SupervisorModeStopped {
            supervisor_call_id: supervisor_call_id.to_string(),
            target_call_id: target_call_id.to_string(),
        };
        self.gateway
            .read()
            .send_to_owner_at(&supervisor_call_id.to_string(), &event);
        if self.get_handle(target_call_id).await.is_ok() {
            self.gateway
                .read()
                .send_to_owner_at(&target_call_id.to_string(), &event);
        }
        Ok(CommandResult::Success)
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub enum CommandResult {
    /// Dial request queued; progress is reported by leg lifecycle events.
    /// `answer` carries the local SDP answer of a leg added from an offer.
    LegAdded {
        leg_id: String,
        answer: Option<String>,
    },
    Success,
    ListCalls(Vec<CallInfo>),
    CallFound {
        call_id: String,
    },
    Originated {
        call_id: String,
    },
    MediaPlay {
        track_id: String,
    },
    TransferAttended {
        original_call_id: String,
        consultation_call_id: String,
    },
    ConferenceCreated {
        conf_id: String,
    },
    ConferenceMemberAdded {
        conf_id: String,
        call_id: String,
    },
    ConferenceMemberRemoved {
        conf_id: String,
        call_id: String,
    },
    ConferenceMemberMuted {
        conf_id: String,
        call_id: String,
    },
    ConferenceMemberUnmuted {
        conf_id: String,
        call_id: String,
    },
    ConferenceDestroyed {
        conf_id: String,
    },
    SessionResumed {
        replayed_count: u64,
        events: Vec<serde_json::Value>,
    },
    CallResumed {
        call_id: String,
        replayed_count: u64,
        events: Vec<serde_json::Value>,
    },
    CallVar {
        key: String,
        value: Option<String>,
    },
    UserData {
        user_data: serde_json::Value,
    },
    PagerMessageSent {
        contact: String,
        sip_status: u16,
    },
}

/// Default recorder file for an originated call's `record` option:
/// `<output_dir>/<sanitized call_id>.wav` (honoring `[recording].subdir`
/// `daily`/`hourly` using the call's start timestamp `at`), creating the
/// directory when needed.
fn default_originate_recorder_path(
    server: &SipServerRef,
    call_id: &str,
    at: chrono::DateTime<chrono::Utc>,
) -> String {
    let policy = server.base_recording_policy();
    let dir = policy
        .as_ref()
        .map(|policy| policy.recording_output_dir(at))
        .unwrap_or_else(|| std::path::PathBuf::from(crate::config::default_config_recorder_path()));
    let _ = std::fs::create_dir_all(&dir);
    let mut file = dir.join(crate::utils::sanitize_id(call_id));
    file.set_extension("wav");
    file.to_string_lossy().to_string()
}

/// Whether an originate call installs the system-managed ringback segment:
/// the request carries a `record` option, or `[recording].record_ringing`
/// opts every outbound call in. With `record_ringing` the answered path also
/// KEEPS the ringback slice; without it the historical discard-on-answer
/// behavior applies.
fn originate_ringing_requested(has_record_option: bool, policy: Option<&RecordingPolicy>) -> bool {
    has_record_option || policy.is_some_and(|policy| policy.record_ringing_enabled())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CallInfo {
    pub session_id: String,
    pub caller: Option<String>,
    pub callee: Option<String>,
    pub direction: String,
    pub status: String,
    pub started_at: String,
    pub answered_at: Option<String>,
}

/// Session-scoped commands that are safe to route to the session's owner
/// node via the `/cluster/session_op` envelope.  Everything NOT in this list
/// is either node-scoped (`originate`, `list_calls`, `subscribe`,
/// `session.resume` — node-local event cache) or deliberately not routed
/// (transfers/supervisor: multi-call commands).
pub(crate) fn is_session_scoped_routable(command: &RwiCommandPayload) -> bool {
    use RwiCommandPayload as P;
    matches!(
        command,
        P::SetUserData { .. }
            | P::GetUserData { .. }
            | P::SetVar { .. }
            | P::GetVar { .. }
            | P::CallSendDtmf { .. }
            | P::DtmfCollect(_)
            | P::SipMessage { .. }
            | P::SipNotify { .. }
    )
}

/// TERMINAL execution of a routed session op on the node that hosts the
/// session.  This is the endpoint core of `/cluster/session_op` — by contract
/// it contains NO routing: a forwarded request stops here.  Loop-safety
/// checks (consistency, allowlist, hop canary) all live in this one place.
pub async fn execute_session_op_local(
    processor: &RwiCommandProcessor,
    session_id: &str,
    hops: u8,
    command: RwiCommandPayload,
) -> Result<CommandResult, CommandError> {
    // Forwarding-loop canary: the router stamps hops = 1; a terminal that
    // receives anything above 1 means a peer re-routed an already-forwarded
    // request — reject loudly (500 upstream) instead of ping-ponging.
    if hops > 1 {
        return Err(CommandError::CommandFailed(format!(
            "session_op hop limit exceeded (hops={hops}) — forwarding loop detected"
        )));
    }
    // Consistency: the envelope session_id must match the command's own call
    // id, so a mismatched construction can never apply state to another call.
    match command.dispatch_call_id() {
        Some(cid) if cid == session_id => {}
        _ => {
            return Err(CommandError::CommandFailed(
                "session_id does not match the command's call_id".to_string(),
            ))
        }
    }
    // Allowlist: only session-scoped commands may be remotely executed.
    if !is_session_scoped_routable(&command) {
        return Err(CommandError::CommandFailed(
            "command is not session-scoped and cannot be routed".to_string(),
        ));
    }
    processor.process_command_local(command).await
}

#[derive(Debug)]
pub enum CommandError {
    CallNotFound(String),
    CommandFailed(String),
    NotRegistered(String),
    Timeout(String),
    Forbidden(String),
}

impl CommandError {
    pub fn code(&self) -> Option<&'static str> {
        match self {
            CommandError::NotRegistered(_) => Some("not_registered"),
            CommandError::Timeout(_) => Some("timeout"),
            CommandError::Forbidden(_) => Some("forbidden"),
            CommandError::CallNotFound(_) | CommandError::CommandFailed(_) => None,
        }
    }
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommandError::CallNotFound(id) => write!(f, "Call not found: {}", id),
            CommandError::CommandFailed(msg) => write!(f, "Command failed: {}", msg),
            CommandError::NotRegistered(msg) => write!(f, "not_registered: {}", msg),
            CommandError::Timeout(msg) => write!(f, "timeout: {}", msg),
            CommandError::Forbidden(msg) => write!(f, "forbidden: {}", msg),
        }
    }
}

impl serde::Serialize for CommandError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

/// Transfer handling methods for RwiCommandProcessor
impl RwiCommandProcessor {
    /// Handle blind transfer
    async fn handle_transfer(
        &self,
        call_id: String,
        target: String,
        _attended: bool,
    ) -> Result<CommandResult, CommandError> {
        if self.call_registry.get_handle(&call_id).is_none() {
            return Err(CommandError::CallNotFound(call_id));
        }

        // Use TransferController to execute transfer
        let controller = self.transfer_controller.read().await;

        match controller
            .execute_blind_transfer(call_id.clone(), target.clone())
            .await
        {
            Ok(_tx) => {
                Ok(CommandResult::Success)
            }
            Err(e) => {
                Err(CommandError::CommandFailed(format!(
                    "Transfer failed: {}",
                    e.as_str()
                )))
            }
        }
    }

    /// Handle attended transfer initiation
    async fn handle_attended_transfer(
        &self,
        call_id: String,
        target: String,
    ) -> Result<CommandResult, CommandError> {
        if self.call_registry.get_handle(&call_id).is_none() {
            return Err(CommandError::CallNotFound(call_id));
        }

        let controller = self.transfer_controller.read().await;

        match controller
            .initiate_attended_transfer(call_id.clone(), target)
            .await
        {
            Ok(tx) => {
                let consultation_call_id = tx
                    .consultation_call_id
                    .clone()
                    .unwrap_or_else(|| tx.transfer_id.clone());
                Ok(CommandResult::TransferAttended {
                    original_call_id: call_id,
                    consultation_call_id,
                })
            }
            Err(e) => Err(CommandError::CommandFailed(format!(
                "Attended transfer failed: {}",
                e.as_str()
            ))),
        }
    }

    async fn handle_transfer_replace(
        &self,
        call_id: String,
        target: String,
    ) -> Result<CommandResult, CommandError> {
        if self.call_registry.get_handle(&call_id).is_none() {
            return Err(CommandError::CallNotFound(call_id));
        }

        let controller = self.transfer_controller.read().await;

        match controller
            .execute_replace_transfer(call_id.clone(), target)
            .await
        {
            Ok(_) => Ok(CommandResult::Success),
            Err(e) => Err(CommandError::CommandFailed(format!(
                "Replace transfer failed: {}",
                e.as_str()
            ))),
        }
    }

    /// Handle attended transfer completion
    async fn handle_transfer_complete(
        &self,
        call_id: String,
        consultation_call_id: String,
    ) -> Result<CommandResult, CommandError> {
        let controller = self.transfer_controller.read().await;

        match controller
            .complete_attended_transfer(call_id, consultation_call_id)
            .await
        {
            Ok(_tx) => Ok(CommandResult::Success),
            Err(e) => Err(CommandError::CommandFailed(format!(
                "Transfer complete failed: {}",
                e.as_str()
            ))),
        }
    }

    /// Handle attended transfer cancellation
    async fn handle_transfer_cancel(
        &self,
        consultation_call_id: String,
    ) -> Result<CommandResult, CommandError> {
        let controller = self.transfer_controller.read().await;

        match controller
            .cancel_attended_transfer(consultation_call_id)
            .await
        {
            Ok(_tx) => Ok(CommandResult::Success),
            Err(e) => Err(CommandError::CommandFailed(format!(
                "Transfer cancel failed: {}",
                e.as_str()
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::domain::{ReferNotifyEvent, ReferNotifyEventType};
    use crate::proxy::tests::common::create_test_server;
    use crate::rwi::RwiGateway;

    /// §RWI GET: an ADOPTED leg hosting the root's id must NOT serve
    /// root-keyed userdata from the leg's private snapshot — a
    /// `call.get_userdata` for the root id on the agent node must not
    /// return the agent-side view (review: reads must return the MAIN
    /// call's object). Without a cluster server the route cannot forward,
    /// so the command fails closed with a clear error; a cluster node
    /// forwards to the owner instead.
    #[tokio::test]
    async fn rwi_get_userdata_on_an_adopted_leg_node_does_not_return_the_leg_snapshot() {
        let gateway: RwiGatewayRef = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));
        let processor = RwiCommandProcessor::new(
            Arc::new(ActiveProxyCallRegistry::new()),
            gateway.clone(),
            Arc::new(ConferenceManager::new()),
        );
        let root = "adopted-get-call";
        gateway.write().meta_store.insert(
            root.to_string(),
            crate::rwi::proto::CallMeta {
                session_id: Some(root.to_string()),
                child_leg_role: Some("agent".to_string()),
                ..Default::default()
            },
        );
        // The leg's dispatched snapshot (installed by the carry, then
        // shadowed by a late replica of the root's object — the exact
        // shared-key state the snapshot fix exists to prevent serving).
        gateway.write().apply_remote_user_data(
            &root.to_string(),
            Some(serde_json::json!({"agent_side": true})),
        );

        let result = processor
            .userdata_op_local(root, crate::proxy::cluster_forward::UserdataOp::Get);

        match result {
            Ok(CommandResult::UserData { user_data }) => panic!(
                "the adopted leg's snapshot must not be served as the root's userdata: {user_data}"
            ),
            Ok(other) => panic!("expected the command to fail closed, got {other:?}"),
            Err(_) => {
                // Fail-closed: without a cluster route this node cannot
                // produce the main call's object.
            }
        }
    }

    #[tokio::test]
    async fn rwi_userdata_on_live_adopted_leg_forwards_to_owner_and_preserves_response_shape() {
        use axum::{Json, Router, routing::post};
        use crate::proxy::active_call_registry::{ActiveProxyCallEntry, ActiveProxyCallStatus};

        let owner_router = Router::new().route(
            "/ami/v1/cluster/session_op",
            post(|Json(body): Json<serde_json::Value>| async move {
                let cmd: RwiCommandPayload =
                    serde_json::from_value(body["command"].clone()).unwrap();
                match cmd {
                    RwiCommandPayload::GetUserData { .. } => Json(serde_json::json!({
                        "ok": true,
                        "result": CommandResult::UserData {
                            user_data: serde_json::json!({"owner_side": true}),
                        },
                    })),
                    RwiCommandPayload::SetUserData { .. } => Json(serde_json::json!({
                        "ok": true,
                        "result": CommandResult::Success,
                    })),
                    other => panic!("unexpected forwarded command: {other:?}"),
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_port = listener.local_addr().unwrap().port();
        let peer_task = tokio::spawn(async move {
            let _ = axum::serve(listener, owner_router).await;
        });

        let app = crate::app::AppStateBuilder::new()
            .with_config(crate::config::Config {
                database_url: "sqlite::memory:".into(),
                cluster: Some(crate::config::ClusterConfig {
                    peers: vec![crate::config::ClusterPeer {
                        addr: "127.0.0.1".to_string(),
                        sip_port: peer_port,
                        ami_port: peer_port,
                    }],
                    session_registry_backend: "memory".into(),
                    ..Default::default()
                }),
                rwi: Some(Default::default()),
                ..Default::default()
            })
            .with_skip_sip_bind()
            .build()
            .await
            .unwrap();
        let server = app.sip_server().inner.clone();
        let gateway = server
            .rwi_gateway
            .as_ref()
            .expect("config.rwi wires the gateway")
            .clone();

        const ROOT: &str = "adopted-live-rwi-call";
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        server.active_call_registry.upsert(
            ActiveProxyCallEntry {
                session_id: ROOT.into(),
                caller: None,
                callee: None,
                direction: "inbound".into(),
                started_at: chrono::Utc::now(),
                answered_at: None,
                status: ActiveProxyCallStatus::Talking,
            },
            SipSessionHandle::new_for_test(ROOT, tx),
        );
        gateway.write().meta_store.insert(
            ROOT.to_string(),
            crate::rwi::proto::CallMeta {
                session_id: Some(ROOT.to_string()),
                child_leg_role: Some("agent".to_string()),
                ..Default::default()
            },
        );
        gateway.write().apply_remote_user_data(
            &ROOT.to_string(),
            Some(serde_json::json!({"agent_side": true})),
        );
        server
            .session_registry
            .register(&crate::call::runtime::session_registry::SessionInfo::new(
                ROOT,
                format!("127.0.0.1:{peer_port}"),
            ))
            .await
            .unwrap();

        let processor = RwiCommandProcessor::new(
            server.active_call_registry.clone(),
            gateway.clone(),
            Arc::new(ConferenceManager::new()),
        )
        .with_sip_server(server.clone());

        let get_res = processor
            .process_command(RwiCommandPayload::GetUserData {
                call_id: ROOT.to_string(),
            })
            .await
            .expect("adopted leg GetUserData must forward to owner");
        match get_res {
            CommandResult::UserData { user_data } => {
                assert_eq!(user_data, serde_json::json!({"owner_side": true}));
            }
            other => panic!("expected CommandResult::UserData, got {other:?}"),
        }

        let mut data = serde_json::Map::new();
        data.insert("k".to_string(), serde_json::json!("v"));
        let set_res = processor
            .process_command(RwiCommandPayload::SetUserData {
                call_id: ROOT.to_string(),
                data,
            })
            .await
            .expect("adopted leg SetUserData must forward to owner");
        assert!(
            matches!(set_res, CommandResult::Success),
            "expected CommandResult::Success, got {set_res:?}"
        );

        peer_task.abort();
        app.token().cancel();
    }

    #[tokio::test]
    async fn transfer_listener_drop_removes_own_sender_and_preserves_other_listeners() {
        let (server, _) = create_test_server().await;
        // Keep both receivers alive to exercise cleanup before the cancelled
        // consumer tasks have had a chance to exit.
        let (first_tx, _first_rx) = tokio::sync::mpsc::unbounded_channel();
        let (second_tx, mut second_rx) = tokio::sync::mpsc::unbounded_channel();
        let (closed_tx, closed_rx) = tokio::sync::mpsc::unbounded_channel();
        drop(closed_rx);
        server.transfer_notify_subscribers.lock().await.extend([
            first_tx.clone(),
            second_tx.clone(),
            closed_tx,
        ]);
        let first = TransferNotifyListener {
            server: server.clone(),
            tx: first_tx,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let second = TransferNotifyListener {
            server: server.clone(),
            tx: second_tx.clone(),
            cancel: tokio_util::sync::CancellationToken::new(),
        };

        for (listener, remaining) in [(first, 1), (second, 0)] {
            let cancel = listener.cancel.clone();
            drop(listener);
            assert!(cancel.is_cancelled());
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let subscribers = server.transfer_notify_subscribers.lock().await;
                    if subscribers.len() == remaining {
                        if remaining == 1 {
                            assert!(subscribers[0].same_channel(&second_tx));
                            subscribers[0]
                                .send(ReferNotifyEvent {
                                    call_id: "remaining-call".into(),
                                    sip_status: 200,
                                    reason: None,
                                    event_type: ReferNotifyEventType::Notify,
                                })
                                .unwrap();
                            assert_eq!(second_rx.try_recv().unwrap().call_id, "remaining-call");
                        }
                        break;
                    }
                    drop(subscribers);
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("drop must remove its sender without another registration");
        }
    }

    // ── originate explicit session_id override ──────────────────────────────

    /// Accepted explicit ids: any safe caller-chosen string rides VERBATIM —
    /// hex, dashed UUIDs, arbitrary word-char tokens; there is no shape
    /// normalization on the custom channel.
    #[test]
    fn originate_explicit_session_id_wins_verbatim() {
        for explicit in [
            "0b9e6c1e1b404e8f9c212f5a8d3e7b61",
            "0b9e6c1e-1b40-4e8f-9c21-2f5a8d3e7b61",
            "call-2026-00042",
            "tenant_a.batch.99",
            "1234567890",
        ] {
            assert_eq!(
                RwiCommandProcessor::resolve_originate_session_id(Some(explicit), "client-call-id")
                    .unwrap(),
                explicit,
                "custom session id must ride verbatim"
            );
        }
    }

    /// Invalid explicit ids FAIL the originate instead of silently
    /// generating: empty/whitespace, over the 120-char bound, or characters
    /// outside the safe set (path separators, control chars, spaces).
    #[test]
    fn originate_invalid_explicit_session_id_fails() {
        let overlong = "a".repeat(crate::call::session_id::CUSTOM_ID_MAX + 1);
        for junk in ["", "   ", "path/traversal", "back\\slash", "has space", "a\nb", &overlong] {
            let err = RwiCommandProcessor::resolve_originate_session_id(Some(junk), "call-id")
                .expect_err("invalid explicit session_id must fail");
            assert!(
                err.to_string().contains("invalid session_id"),
                "error must name the invalid field: {err}"
            );
        }
    }

    /// No override → the legacy Call-ID derivation. A garbage Call-ID
    /// (host part) yields a fresh generated id — settings-agnostic shape
    /// assertions only.
    #[test]
    fn originate_without_override_derives_from_call_id() {
        let derived = RwiCommandProcessor::resolve_originate_session_id(None, "leg@host")
            .expect("no override never fails");
        assert!(derived.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(
            (crate::call::session_id::LENGTH_MIN..=crate::call::session_id::LENGTH_MAX)
                .contains(&derived.len())
        );
        assert!(derived.bytes().any(|b| b != b'0'));
    }
}

/// The result of routing an owner-routed op: apply locally, or the owner
/// answered with (status, body).
enum RoutedOutcome {
    Local,
    Forwarded(reqwest::StatusCode, serde_json::Value),
}
