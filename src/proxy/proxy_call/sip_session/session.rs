use super::builtin_app_factory::BuiltinAppFactory;
use super::prelude::*;
use super::supervisor::SupervisorMode;
use super::util::{
    CalleeError, format_duration_ms, forward_dtmf_event, has_event_package,
    inject_dtmf_into_app, into_callee_err, normalize_call_hangup_by, other_header_ci,
    parse_dial_target, parse_dtmf_digit, parse_sipfrag_status, route_outbound_leg,
    sip_status_to_hangup_reason, trunk_host_port,
};
use super::{live_quality, transfer};
use crate::call::app::queue::QueueSignal;
use crate::call::{DialDirection, OutboundTrunkContext, TrunkContext};
use crate::proxy::call::parse_allowed_codecs;
use rsipstack::sip::{HeadersExt, ToTypedHeader};

const CMD_CHANNEL_CAPACITY: usize = 256;
const RUSTPBX_COMMAND_CT: &str = "application/vnd.rustpbx+json";
const RECORDING_STOP_ATTEMPTS: usize = 3;
const RECORDING_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const RECORDING_STOP_RETRY_DELAY: Duration = Duration::from_millis(100);
pub(super) const BLIND_RELEASE_HEADER: &str = "X-RustPBX-Blind-Release";
/// Carries the committed seat-transfer release to the agent leg's home node
/// on the cluster BYE that clears the leg (API-transfer path). The receiving
/// child session validates and attaches the same object to its leg hangup.
pub(super) const SEAT_RELEASE_HEADER: &str = "X-RustPBX-Seat-Release";

#[derive(Clone, Default)]
struct RingTimeoutNotifications(HashMap<LegId, Box<rsipstack::dialog::invitation::InviteOption>>);

/// A committed seat-transfer release waiting for the transferor leg's own
/// leg-scoped hangup. Stored per session; consumed exactly once by
/// `emit_typed_rwi_event` when that leg reports its teardown.
#[derive(Clone)]
pub(crate) struct PendingSeatTransferRelease {
    pub leg_id: LegId,
    pub lifecycle_id: uuid::Uuid,
    pub release: crate::rwi::event::SeatTransferRelease,
}

/// Merge routed application parameters with caller-provided Step-IVR variables.
fn merge_ivr_exec_app_params(
    base_params: Option<serde_json::Value>,
    ivr_params: Option<serde_json::Value>,
    route_point: Option<&str>,
) -> serde_json::Value {
    let mut params = match base_params {
        Some(serde_json::Value::Object(params)) => params,
        _ => serde_json::Map::new(),
    };
    let mut variables = match params.remove("ivr_params") {
        Some(serde_json::Value::Object(variables)) => variables,
        _ => serde_json::Map::new(),
    };
    if let Some(serde_json::Value::Object(invocation_variables)) = ivr_params {
        variables.extend(invocation_variables);
    }
    if let Some(route_point) = route_point.filter(|value| !value.trim().is_empty()) {
        // The command target is authoritative over an untrusted duplicate variable.
        variables.insert(
            "route_point".to_string(),
            serde_json::Value::String(route_point.to_string()),
        );
    }
    if !variables.is_empty() {
        params.insert(
            "ivr_params".to_string(),
            serde_json::Value::Object(variables),
        );
    }
    serde_json::Value::Object(params)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SessionSnapshot {
    pub id: SessionId,
    pub state: SessionState,
    pub leg_count: usize,
    pub bridge_active: bool,
    pub media_path: MediaPathMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_sdp: Option<String>,
    #[serde(skip)]
    pub callee_dialogs: Vec<DialogId>,
}
pub(super) enum TimerAction {
    Refresh,
    Expired,
}
pub(super) enum UpdateRefreshOutcome {
    Refreshed,
    Retry,
    FallbackToReinvite,
    Failed(anyhow::Error),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DialogSide {
    Caller,
    Callee,
}
struct PendingRefer {
    dialog: InviteDialog,
    transferor: LegId,
    target: String,
    source: Option<crate::rwi::TransferSource>,
}

/// In-flight customer-anchored handoff awaiting the target dial outcome.
/// SIP blind transfer releases the agent at dispatch. A routed IVR jump
/// keeps the original participants while it waits for usable target media.
pub(super) struct PendingCustomerTransferRelease {
    pub agent_leg: LegId,
    pub customer_leg: LegId,
    pub target_leg: LegId,
    pub target_display: String,
    pub transfer_source: Option<crate::rwi::TransferSource>,
    /// The attribution hand-over has run (answer events must enrich with the
    /// TARGET from here on); only the release half remains.
    pub attribution_handed_over: bool,
    pub routed_jump: Option<super::transfer::RoutedJump>,
}

pub(super) struct ConferenceAttachment {
    pub leg_id: LegId,
    pub conference_id: crate::call::runtime::ConferenceId,
    pub pre_transfer_state: Option<LegState>,
}

/// One consulted third party in the client-side local 3-way room: the leg
/// identity, its plain role (`agent` for a consulted agent, `callee` for an
/// external third party) and the agent identity behind it (absent for an
/// external third party).
#[derive(Debug, Clone)]
pub(super) struct LocalThreeWayThirdParty {
    pub leg_id: LegId,
    pub role: String,
    pub agent_id: Option<String>,
    pub agent_name: Option<String>,
}

/// Client-side local 3-way room (restsend `consult-state=merged` marker).
///
/// The conference exists only inside the transferor's UA — the server never
/// mixes audio — and the room hangs on the MAIN call: every event of the
/// family carries the main call id, so the consumer attributes the room
/// (and its `conference_mode=client_local`) to the main call instead of
/// classifying it as a consult fact on the consult connection
/// (2026-12-08 vendor feedback P0-3).
///
/// The room is latched at the merge edge; re-sent markers and the `talk`
/// edge stay idempotent. Exactly one `conference_member_left` is emitted
/// per membership end, attributed per `left_reason`.
#[derive(Debug, Clone)]
pub(super) struct LocalThreeWayRoom {
    pub conf_id: String,
    /// Main call id — every event of the family is emitted under this id.
    pub main_call_id: String,
    /// Consult connection id (`consult_session_id` on the events).
    pub consult_call_id: String,
    /// Chairman identity and the main call's direction, captured from the
    /// parent meta at the merge edge.
    pub chair_agent_id: Option<String>,
    pub chair_agent_name: Option<String>,
    pub direction: Option<String>,
    /// The consulted third party that joined the room. `None` when the
    /// third party carries no agent identity (external callee) — its
    /// membership is still tracked and reported under the chairman.
    pub third_party: Option<LocalThreeWayThirdParty>,
    /// The main call's RWI meta at the merge edge. The room-end deletion can
    /// fire after the main call's session (and its meta) is gone — the
    /// snapshot is re-pinned for the enrichment of that one emission and
    /// dropped afterwards (vendor feedback: the late 70 must not lose the
    /// main-call face).
    pub context_meta: Option<crate::rwi::proto::CallMeta>,
}

/// Resolved local-3-way identity at the merge edge: who chairs the room,
/// which main call it belongs to, and that call's direction. Sourced from
/// the parent main call's RWI meta plus the caller leg's agent identity
/// (both live on the agent's registered node, same as this session).
#[derive(Debug, Clone)]
pub(super) struct LocalThreeWayIdentity {
    /// Main call id — every local-3-way event is emitted under this id.
    pub main_call_id: String,
    pub direction: Option<String>,
    pub chairman: Option<String>,
    pub chair_name: Option<String>,
}

struct RoutedConsultationOrigin {
    agent_id: String,
    root_session_id: String,
    connected: bool,
}

#[derive(Clone)]
struct RoutedConsultationDataJoin {
    parent_session_id: String,
    session_id: String,
    originating_agent_id: String,
    peer_dialog_ids: HashSet<String>,
    sip_headers: HashMap<String, String>,
}

#[derive(Clone)]
struct EndedConferenceAgent((String, uuid::Uuid));

/// Cross-session hold path for the attended-transfer room. After the
/// transferor departs, the in-session bridged peer is the retired consult
/// dialog — the real peer leg lives in the partner session. Hold/unhold for
/// the room peer routes to the partner, which applies its own proven
/// propagate path (hold re-INVITE + hold music) on its leg.
#[derive(Clone)]
pub(crate) struct TransferPartnerBinding {
    pub cmd_tx: crate::call::domain::CallCommandTx,
    pub partner_session: String,
    pub their_leg: LegId,
    retained_agent: Option<(String, uuid::Uuid)>,
}

/// A REFER relayed to the transferee UA, awaiting the replacement outcome
/// (see [`SipSession::pending_relayed_refer`]).
#[derive(Clone)]
pub(crate) struct PendingRelayedRefer {
    /// The referrer's dialog — receives the deferred final NOTIFY.
    pub source_dialog: rsipstack::dialog::DialogId,
    /// Only the dialog asked to execute the replacement can report its outcome.
    pub transferee_dialog: rsipstack::dialog::DialogId,
    /// The verbatim Refer-To (target URI + Replaces query).
    pub refer_to: String,
    /// The raw `Replaces` value (`call-id;to-tag=…;from-tag=…`) — the room
    /// fallback parses the replaced dialog identity from it.
    pub replaces: String,
    pub deadline: tokio::time::Instant,
}

pub struct SipSession {
    pub id: SessionId,
    pub state: SessionState,
    pub legs: crate::proxy::proxy_call::leg_registry::LegRegistry,
    pub bridge: BridgeConfig,
    pub media_profile: MediaRuntimeProfile,
    pub app_runtime: Arc<dyn AppRuntime>,
    pub snapshot_cache: Arc<RwLock<Option<SessionSnapshot>>>,

    pub server: SipServerRef,
    /// The primary caller dialog (A leg). `None` while a UAC/outbound session
    /// (for example RWI originate) prepares and sends its first INVITE, then
    /// populated when that answered dialog is attached.
    pub caller_dialog: Option<InviteDialog>,
    pub callee_dialogs: Arc<DashMap<DialogId, ()>>,

    pub context: CallContext,
    /// Statistics belong to the session that minted the ID, even after agent transfers.
    owns_statistics: bool,
    /// Shared owner for every concurrent-call permit held by this
    /// call. Cleanup releases the complete set; Drop is the safety net.
    pub concurrent_call_lease: crate::call::concurrent_call_limiter::ConcurrentCallLease,
    /// Concurrent-call leases acquired by routing app/transfer/originate legs
    /// through `match_invite`. Stored separately (permits are private to
    /// `ConcurrentCallLease`) and released during cleanup/Drop alongside the
    /// primary lease so route-acquired trunk/tenant slots are never leaked.
    transient_leases: Vec<crate::call::concurrent_call_limiter::ConcurrentCallLease>,
    pub call_record_sender: Option<CallRecordSender>,

    pub cancel_token: CancellationToken,
    pub pending_hangup: HashSet<DialogId>,
    /// Exact remote transferor dialogs whose normal BYE accompanies an authoritative transfer.
    pub(super) blind_release_byes: HashMap<DialogId, (Dialog, Vec<rsipstack::sip::Header>)>,
    /// Transferors detached from media after successful REFER; await their BYE.
    pending_refers: HashMap<LegId, PendingRefer>,
    /// Customer-anchored blind transfer waiting for the target leg's answer
    /// before the transferor is released (see `PendingCustomerTransferRelease`).
    pub(super) pending_customer_transfer_release: Option<PendingCustomerTransferRelease>,
    /// Outbound agent hand-off target: when a REFER/blind transfer originates
    /// from the **caller** leg (the agent on an agent-dialed call), the
    /// in-session successor app (IVR / queue / route point / …) must serve the
    /// OTHER party — the customer, which is the `callee` leg. The app layer
    /// targets the "caller" leg by default, so this redirects the app's
    /// caller-scoped media/leg commands to the customer leg and marks the
    /// caller leg as a transferor whose BYE releases only itself (the app and
    /// the customer connection continue). `None` for the classic inbound
    /// shape (customer == caller), where the default is already correct.
    pub(super) app_media_leg: Arc<RwLock<Option<LegId>>>,
    /// This session contributes one leg while retaining its SIP dialog ownership.
    pub(super) conference: Option<ConferenceAttachment>,
    /// Latched client-side local 3-way room (see [`LocalThreeWayRoom`]).
    /// Mutex because the member-left emitter runs on `&self` teardown paths.
    local_three_way: parking_lot::Mutex<Option<LocalThreeWayRoom>>,
    /// Cancel handle for the parent-end safety-net watcher armed while a
    /// local-3-way room is latched: dropped when the room ends, which exits
    /// the watcher. Session-scoped state, not a global.
    /// Cancel token of the parent-end safety net. Clonable so the room-end
    /// classification can decide from its deferred task whether the net
    /// stays armed (a `talk` edge riding a dead parent is the user hangup —
    /// the consult must still be torn down) or is retired (a real split
    /// back to a two-party consult, or this session itself ending).
    local_three_way_parent_watch: Option<tokio_util::sync::CancellationToken>,
    /// Set by the parent-end safety net right before it hangs the consult
    /// legs up itself. The teardown classification reads it to tell a
    /// user-hangup联动拆 (branch ③-4, `parent_call_ended`) apart from the
    /// chairman hanging the whole call up (branch ③-3, `chairman_exit`) —
    /// in both the parent main call is already gone when the consult
    /// session tears down, so registry liveness alone cannot distinguish
    /// them.
    local_three_way_parent_ended_by_watch: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// True from the merge edge until the session ends: the local-3-way
    /// merge happened in this session, so A-side consult release facts
    /// (origin `released`, the chairman leg's `call_hangup`) carry the
    /// `consult_released_at_merge` marker for the consumer to suppress the
    /// duplicate release.
    /// Arc'd so the deferred room-end classification can disarm the
    /// suppression from its task (a per-session flag, not global state).
    local_three_way_merged: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub meta: crate::proxy::proxy_call::call_meta::CallMeta,
    /// This session's `call_leg` correlation span: `spanid` binds to the
    /// session id at creation, `traceid` is recorded once the logical root is
    /// confirmed (and re-recorded on adoption). `Span::none()` when the
    /// session was not created under an instrumented entry (RWI originate
    /// drives its own task). Log renderers read these fields.
    pub call_span: tracing::Span,
    pub media: crate::proxy::proxy_call::media_state::MediaState,

    timers: HashMap<DialogId, SessionTimerState>,
    update_refresh_disabled: HashSet<DialogId>,
    timer_queue: DelayQueue<DialogId>,
    timer_keys: HashMap<DialogId, delay_queue::Key>,

    pub callee_event_tx: Option<mpsc::UnboundedSender<DialogState>>,
    /// Dynamic dialogs can receive in-dialog requests after ACK but before the
    /// separately queued `LegConnected` command attaches them to `legs`.
    pending_dynamic_dialogs: Arc<DashMap<DialogId, LegId>>,
    pub callee_guards: Vec<ClientDialogGuard>,

    pub dtmf_digits: Vec<char>,

    pub reporter: Option<CallReporter>,
    cdr_sent: Arc<std::sync::atomic::AtomicBool>,
    /// One-shot latch for the core `call_answered` event: `accept_call`
    /// (direct UAS answer) and the queue-agent `LegConnected` branch can both
    /// observe an answer moment for the same logical call (app-startup race);
    /// only the first emits. A transfer to a new agent runs in a NEW
    /// session with its own latch, so per-agent attribution is preserved.
    answered_event_emitted: std::sync::Arc<std::sync::atomic::AtomicBool>,

    /// Set once any leg of this session transitions into `LegState::Connected`.
    /// Drives the cleanup safety net for the session-level-only
    /// `call_answered` policy: if a leg connected but the session-level event
    /// never fired on a session that never ran an app, a call shape is
    /// missing its emit site.
    any_leg_reached_connected: bool,

    /// Child-leg session only: a leg-scoped `call_hangup` already reported
    /// the agent role for this session's dialog (the emitter removes the
    /// leg with the report). The session-level teardown must not re-claim
    /// the role then — and MUST claim it otherwise, including ring-timeout
    /// teardowns where no leg ever connected (no leg-scoped report exists).
    pub(super) child_role_hangup_reported: std::sync::atomic::AtomicBool,

    pub app_event_bridge: crate::proxy::proxy_call::state::AppEventBridge,

    /// Per-session typed extensions bag (session cookie) for cross-addon data
    /// sharing. Cloned into every `CallSessionContext` so all hook callbacks
    /// share the same underlying bag.
    pub extensions: crate::proxy::proxy_call::session_hooks::SessionExtensions,

    pub conference_bridge: crate::call::runtime::SessionConferenceBridge,

    /// Attended-transfer room partner (see [`TransferPartnerBinding`]). Set
    /// on both sessions during the Replaces handshake; drives the
    /// cross-session hold/unhold routing.
    pub(crate) transfer_partner: Option<TransferPartnerBinding>,
    /// Business attribution at the owner of the retained agent's physical leg.
    retained_transfer: Option<(LegId, crate::rwi::proto::RetainedTransfer)>,
    routed_consultation_origin: Option<RoutedConsultationOrigin>,
    routed_consultation_data_join: Option<RoutedConsultationDataJoin>,
    /// The join a retained outcome was reported under, kept until the commit
    /// UPDATE is answered: a refusal closes that promise (the join itself is
    /// consumed by the report, so cleanup cannot do it).
    reported_retained_commit: Option<(LegId, RoutedConsultationDataJoin)>,
    consultation_peer_dialog_id: Option<String>,

    /// REFER-Replaces chain: a REFER relayed to the transferee UA whose
    /// replacement outcome is still pending. While armed, the transferee's
    /// REFER NOTIFY (RFC 3515 subscription on the source dialog) drives the
    /// final NOTIFY to the referrer — success passes 200 through, failure
    /// rolls the transfer into the room fallback. Replaces the premature
    /// "relay accepted → final 200" that released the transferor before the
    /// replacement ever answered.
    pub(crate) pending_relayed_refer: Option<PendingRelayedRefer>,

    /// This session instance's registry identity token (the handle's
    /// instance uuid). Two sessions may share one registry key (the
    /// REFER-Replaces replacement inherits the root id while the root lives)
    /// — teardown must only remove the entry it owns.
    pub(crate) registry_instance: uuid::Uuid,

    /// Sender used to forward DTMF digits (as JSON text frames) to the
    /// active bridge WebSocket. Set by `connect_bridge()`, cleared when the
    /// bridge ends. SIP INFO DTMF is also forwarded through this channel.
    pub bridge_dtmf_tx:
        Arc<parking_lot::RwLock<Option<tokio::sync::mpsc::UnboundedSender<String>>>>,

    /// Originating IVR node context of the active bridge (step_id / extra).
    /// Armed by `connect_bridge()` from `_rst_*` URI params injected by the
    /// step executor; used to report bridge DTMF as `ivr_step_trace`.
    pub(crate) bridge_trace_context:
        Arc<parking_lot::Mutex<Option<super::transfer::BridgeTraceContext>>>,

    /// Snapshot of `bridge_trace_context` taken when the voip bridge WS
    /// closes (`VoipBridgeClosed`). Consumed by `handle_start_return_app` so
    /// a resume WITHOUT buffered digits can still self-describe
    /// (`bridge_step_ctx` → provider `resume_from_step_id`), while an
    /// unrelated later return (CSAT / agent disconnect) can never attach a
    /// stale context from a bridge that ended long ago.
    pub(crate) resumed_bridge_ctx:
        Arc<parking_lot::Mutex<Option<super::transfer::BridgeTraceContext>>>,

    /// DTMF digits captured while a bridge was active, replayed into the
    /// return-app IVR params when the bridge disconnects.
    pub(crate) bridge_dtmf_digits: Arc<parking_lot::Mutex<Vec<String>>>,

    /// Active external (WebSocket) media bridge — voip (`connect_bridge`)
    /// or realtime AI voice (`CallCommand::RealtimeStart`). Cleared by
    /// `VoipBridgeClosed` / `RealtimeStop` / teardown. Must stay out of
    /// `conference_bridge`: that slot's `conf_id` gates
    /// `update_media_path()` and would block later media-route updates.
    pub(crate) external_bridge: Option<crate::proxy::proxy_call::media_state::ExternalBridgeHandle>,

    pub cmd_tx: Option<mpsc::Sender<CallCommand>>,

    /// Cluster session-registry RAII guard: registers this session's owning
    /// node at birth and unregisters on drop (any exit path). `None` when the
    /// registry is a no-op backend (single-node) or registration failed.
    session_registry_guard: Option<crate::call::runtime::SessionGuard>,
    dialog_registry_guards: HashMap<String, crate::call::runtime::SessionGuard>,

    /// This session's own handle (used to send commands back into the session
    /// from spawned tasks, e.g. restore the media route after playback).
    pub handle: SipSessionHandle,

    /// In-flight `media.play` bookkeeping for the call trace: track_id → what
    /// is playing and when it started. Used to emit `Play` trace events with
    /// duration + interruption. `record_play_end` is idempotent via `remove`.
    active_plays: std::collections::HashMap<String, crate::proxy::proxy_call::state::ActivePlay>,

    /// Inspection state, owned by call policy or explicit administrative commands.
    pub(crate) live_quality: Option<live_quality::LiveQuality>,

    /// Currently active mid-call / auto recording (if any).
    active_recording: Option<crate::callrecord::ActiveRecording>,
    /// Completed recording segments for this leg (full-call + mid-call slices).
    completed_recording_segments: Vec<crate::callrecord::RecordingSegment>,
    /// 1-based counter feeding auto-generated segment file names
    /// (`{session_id}_{seq}_{label}.wav`). Per-session; `segmented_wav_path`
    /// bumps on file collision for cross-session (transfer) segments.
    recording_seq: u32,

    /// Whether this session was constructed in UAC mode (RWI/CC originate).
    /// The caller (A) media leg is then the *dialed destination*, not an
    /// inbound caller — required by stereo `external_left` resolution.
    primary_leg_uac: bool,
}
#[derive(Clone)]
pub struct SipSessionHandle {
    session_id: SessionId,
    cmd_tx: mpsc::Sender<CallCommand>,
    snapshot_cache: Arc<RwLock<Option<SessionSnapshot>>>,
    app_event_bridge: crate::proxy::proxy_call::state::AppEventBridge,
    application_source: bool,
    /// Unique per underlying session instance. Two sessions may share one
    /// registry key (a REFER-Replaces replacement inherits the root session
    /// id while the root session is still alive) — the token lets the
    /// registry's removal tell them apart so the first session's teardown
    /// cannot delete the second session's entry.
    instance: uuid::Uuid,
}
impl SipSessionHandle {
    /// Unique token of the underlying session instance (see [`Self::instance`]).
    pub(crate) fn instance_token(&self) -> uuid::Uuid {
        self.instance
    }

    pub(crate) fn for_application(&self) -> Self {
        Self {
            application_source: true,
            ..self.clone()
        }
    }

    fn sourced_command(&self, command: CallCommand) -> CallCommand {
        if self.application_source {
            CallCommand::FromApplication {
                command: Box::new(command),
            }
        } else {
            command
        }
    }

    pub fn send_command(&self, cmd: CallCommand) -> anyhow::Result<()> {
        match self.cmd_tx.try_send(self.sourced_command(cmd)) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!(session_id = %self.session_id.0, "SipSession command channel full, command dropped");
                Err(anyhow::anyhow!("command channel full"))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                debug!(session_id = %self.session_id.0, "SipSession command channel closed, command dropped");
                Err(anyhow::anyhow!("command channel closed"))
            }
        }
    }

    pub async fn send_command_async(&self, cmd: CallCommand) -> anyhow::Result<()> {
        self.cmd_tx
            .send(self.sourced_command(cmd))
            .await
            .map_err(|e| anyhow::anyhow!("channel closed: {}", e))
    }

    pub(crate) async fn query_recorder_status(
        &self,
    ) -> anyhow::Result<crate::media::media_recorder::RecorderStatus> {
        let (reply, response) = oneshot::channel();
        self.cmd_tx
            .send(CallCommand::QueryRecorderStatus { reply })
            .await?;
        tokio::time::timeout(Duration::from_secs(5), response)
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for recorder query"))?
            .map_err(|_| anyhow::anyhow!("session closed before answering recorder query"))?
    }

    /// Query the owning session and queue loops; no cached snapshot is consulted.
    pub async fn queue_dispatch_diagnostic(
        &self,
        recover: bool,
        request_id: String,
        expected_skill_group: Option<String>,
    ) -> Result<crate::call::app::QueueDispatchDiagnostic, String> {
        const QUEUE_DIAGNOSTIC_TIMEOUT: Duration = Duration::from_secs(5);
        let (request, response) = crate::call::app::QueueDiagnosticRequest::new(
            recover, request_id, expected_skill_group, QUEUE_DIAGNOSTIC_TIMEOUT,
        );
        let deadline = request.deadline;
        tokio::time::timeout_at(deadline, self.cmd_tx.send(
            CallCommand::QueueDispatchDiagnostic { request },
        )).await.map_err(|_| "request_expired".to_string())?
            .map_err(|_| "session_closed".to_string())?;
        tokio::time::timeout_at(deadline, response).await
            .map_err(|_| "result_unknown_timeout".to_string())?
            .map_err(|_| "queue_actor_closed".to_string())?
    }

    pub fn session_id(&self) -> &str {
        &self.session_id.0
    }

    /// Raw command sender for peer-session bindings (transfer-room hold
    /// routing): the binding stores the sender directly so partner hold
    /// commands bypass the application-source wrapper.
    pub(crate) fn command_sender(&self) -> crate::call::domain::CallCommandTx {
        self.cmd_tx.clone()
    }

    pub fn snapshot(&self) -> Option<SessionSnapshot> {
        self.snapshot_cache.read().clone()
    }

    pub fn send_app_event(&self, event: crate::call::app::ControllerEvent) -> bool {
        self.app_event_bridge.send_app_event(event)
    }

    pub fn set_app_event_sender(
        &self,
        sender: Option<mpsc::UnboundedSender<crate::call::app::ControllerEvent>>,
    ) {
        self.app_event_bridge.set_app_event_sender(sender);
    }
}
impl SipSessionHandle {
    /// Create a handle for testing (no real bridge/snapshot).
    #[cfg(test)]
    pub fn new_for_test(
        session_id: &str,
        cmd_tx: mpsc::Sender<crate::call::domain::CallCommand>,
    ) -> Self {
        Self {
            session_id: SessionId::from(session_id.to_string()),
            cmd_tx,
            snapshot_cache: Arc::new(RwLock::new(None)),
            app_event_bridge: crate::proxy::proxy_call::state::AppEventBridge::new(),
            application_source: false,
            instance: uuid::Uuid::new_v4(),
        }
    }
}
pub(super) enum ConstructMode<'a> {
    Uas { server_dialog: &'a InviteDialog },
    Uac,
}

impl SipSession {
    pub const CALLER_TRACK_ID: &'static str = "caller-track";
    pub const CALLEE_TRACK_ID: &'static str = "callee-track";
    const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
    const CALLER_REJECTION_ACK_TIMEOUT: Duration = Duration::from_secs(3);
    const MID_DIALOG_TIMEOUT: Duration = Duration::from_secs(30);

    /// Whether this session had to adopt its logical root's session id as
    /// its OWN (the dispatching node did not split the dial): it shares the
    /// root's gateway keys with the root session on the root's home node, so
    /// neither carried-object installs nor root-key user-data removals may
    /// run here (case 096 review P1-2).
    fn shares_root_session_key(&self, session_id: &str) -> bool {
        self.meta.child_leg_role.is_some()
            && self.meta.root_session_id.as_deref() == Some(session_id)
    }

    /// Bound for relaying a consult-state marker to the opposite side.
    /// Registered endpoints and cluster hops answer within milliseconds;
    /// external trunk legs never answer a marker UPDATE at all, and the
    /// chairman's device must not wait on them (vendor A5 — removing an
    /// external leg must not stall on the relay).
    const CONSULT_STATE_RELAY_TIMEOUT: Duration = Duration::from_secs(2);
    /// Lifetime of the merge retrieve mark on the main call (see
    /// [`crate::rwi::proto::MergeResumeMark`]): the announcing device's own
    /// resume budget — one re-INVITE timeout plus its instant-failure retries.
    const MERGE_RESUME_MARK_TTL: Duration = Duration::from_secs(15);
    /// Minimum length (ms) a `tone://` cue is rendered for. Shorter specs are
    /// padded up to this so a failure tone is always audible before the reject.
    const MIN_TONE_DURATION_MS: u64 = 1000;
    // ── Shared helpers extracted from sub-modules to eliminate duplication ──

    /// Construct a composite LegId of the form `"{session_id}-{leg_id}"` for
    /// conference participant registration and media-bridge calls.
    pub(super) fn participant_leg(&self, leg: &LegId) -> LegId {
        LegId::new(format!("{}-{}", self.id.0, leg))
    }

    /// Return a reference to a leg or fail with a uniform "Leg not found" error.
    pub(super) fn require_leg(&self, leg_id: &LegId) -> Result<&Leg> {
        self.legs
            .get(leg_id)
            .ok_or_else(|| anyhow!("Leg not found: {}", leg_id))
    }

    /// Whether app/transfer/RWI-originated calls on this session should be
    /// routed through the route table: session-level dialplan override falling
    /// back to the global `ProxyConfig.route_originated_calls`.
    pub(super) fn route_originated_enabled(&self) -> bool {
        self.context
            .dialplan
            .route_originated_calls
            .unwrap_or(self.server.proxy_config.load().route_originated_calls)
    }

    /// Route a not-registered (external) leg target through the route table
    /// when `route_originated_calls` is enabled. Returns the possibly-rewritten
    /// `Location` plus routing hints the caller must release on teardown (via
    /// [`SipSession::track_routed_leg_hints`]). `Forward` rewrites the target,
    /// `Abort` surfaces as `Err`; every other outcome dials the original
    /// target unchanged.
    pub(super) async fn route_originated_leg(
        &self,
        location: &crate::call::Location,
    ) -> Result<(crate::call::Location, Option<crate::config::DialplanHints>)> {
        if !self.route_originated_enabled() {
            return Ok((location.clone(), None));
        }
        let caller = match self.context.dialplan.caller.clone() {
            Some(c) => c,
            None => return Ok((location.clone(), None)),
        };
        let contact = self
            .server
            .contact_uri_for_location_with_sip_contact(
                location,
                self.context.dialplan.media.sip_contact.as_ref(),
            )
            .unwrap_or_else(|| caller.clone());
        // Carry original caller headers (X-CRM-*, X-CC-*, etc.) so header-based
        // match/rewrite rules behave like the inbound path.
        let carry_headers: Vec<rsipstack::sip::Header> = self
            .caller_dialog
            .as_ref()
            .map(|d| d.initial_request().headers.iter().cloned().collect())
            .unwrap_or_default();

        match route_outbound_leg(
            &self.server,
            &location.aor,
            &caller,
            &contact,
            if carry_headers.is_empty() {
                None
            } else {
                Some(carry_headers)
            },
            self.context.cookie.clone(),
        )
        .await?
        {
            Some(crate::config::RouteResult::Forward(option, hints)) => {
                let mut routed = location.clone();
                routed.aor = option.callee.clone();
                routed.destination = option.destination.clone();
                routed.credential = option.credential.clone();
                routed.headers = option.headers.clone();
                routed.contact_raw = Some(option.callee.to_string());
                routed.outbound_trunk = hints
                    .as_ref()
                    .and_then(|hints| hints.extensions.get::<OutboundTrunkContext>())
                    .cloned();
                Ok((routed, hints))
            }
            Some(crate::config::RouteResult::NotHandled(_, _))
            | Some(crate::config::RouteResult::Queue { .. })
            | Some(crate::config::RouteResult::Application { .. })
            | None => Ok((location.clone(), None)),
            Some(crate::config::RouteResult::Abort(code, reason)) => Err(anyhow!(
                "route aborted for originated leg: {} {}",
                code.code(),
                reason.unwrap_or_default()
            )),
        }
    }

    /// Track routing hints (concurrency holds + concurrent-call lease) acquired
    /// by `route_originated_leg` so they are released with the session on
    /// teardown (cleanup + Drop).
    pub(super) fn track_routed_leg_hints(&mut self, hints: Option<crate::config::DialplanHints>) {
        if let Some(hints) = hints {
            if !hints.concurrency_holds.is_empty() {
                self.context
                    .dialplan
                    .concurrency_holds
                    .lock()
                    .extend(hints.concurrency_holds);
            }
            if !hints.concurrent_call_lease.is_empty() {
                self.transient_leases.push(hints.concurrent_call_lease);
            }
        }
    }

    /// Forward a `CallCommand` to another session via the active-call registry.
    pub(super) fn forward_command(
        &self,
        session_id: &str,
        cmd: CallCommand,
        label: &str,
    ) -> Result<()> {
        let registry = &self.server.active_call_registry;
        if let Some(handle) = registry.get_handle(session_id) {
            handle
                .send_command(cmd)
                .map_err(|e| anyhow!("Failed to {}: {}", label, e))?;
            info!(target_session = %session_id, "{}", label);
            Ok(())
        } else {
            Err(anyhow!("Session {} not found in registry", session_id))
        }
    }

    /// Whether the auto recorder should install at `stage` (dialplan
    /// switches): `None` matches any stage, `Some(s)` only when the dialplan
    /// asks for exactly that stage.
    fn should_auto_start_recording(
        &self,
        stage: Option<crate::config::RecordingAutoStartAt>,
    ) -> bool {
        let recording = &self.context.dialplan.recording;
        recording.enabled
            && recording.auto_start
            && stage.map_or(true, |s| recording.auto_start_at == s)
    }

    /// Core `call_ringing` RWI event (session-level when `leg_id` is None).
    /// Leg-level events carry the leg's own pinned agent attribution;
    /// session-level events leave it `None` (call-meta enrichment).
    fn emit_call_ringing(
        &self,
        leg_id: Option<String>,
        early_media: bool,
        leg_agent_id: Option<String>,
    ) {
        // Child-leg session: the AGENT dialog rings on its `callee` leg —
        // that leg-level event (role = the declared child role) is the one
        // authoritative ringing. The session-level emission would duplicate
        // it (~µs apart, both role-attributed) — consumers counting agent
        // ringings saw two. Mirrors the answered shape (session-level
        // `call_answered` is suppressed for child sessions already).
        if leg_id.is_none() && self.meta.child_leg_role.is_some() {
            return;
        }
        let agent_id = leg_agent_id.or_else(|| self.pinned_agent_id());
        let agent_name = agent_id.as_deref().and_then(|id| {
            let published = self.session_ext_get("agent_id")?;
            (published == id)
                .then(|| self.session_ext_get("agent_name"))
                .flatten()
        });
        self.emit_typed_rwi_event(&crate::rwi::CallRinging {
            // Child-leg session: the callee slot IS the agent dialog — the
            // declared role rides it (the dispatcher-hop caller leg keeps
            // its positional role). Non-child sessions: the leg's own role.
            leg_role: leg_id.as_deref().and_then(|id| self.leg_role_of(id)),
            leg_id,
            call_id: self.context.session_id.clone(),
            early_media,
            agent_id,
            agent_name,
        });
    }

    /// RWI `leg_role` for a leg id — `None` (omitted) for unknown legs or
    /// session-scoped events. See [`crate::call::domain::Leg::leg_role`].
    /// The peer's child role belongs only to the original callee slot;
    /// added consult/transfer legs keep their own identity and ownership.
    ///
    /// Home-proxy-routed legs (`Leg::remote_registered`) yield `None`: the
    /// INVITE left for the endpoint's registration node, which owns the
    /// leg-role-attributed events (its child-leg session stamps
    /// `leg_role: "agent"` via the UUI marker). Stamping here as well would
    /// give consumers a duplicate, second-attribution event stream for the
    /// same agent leg.
    pub(crate) fn leg_role_of(&self, leg_id: &str) -> Option<String> {
        self.legs
            .get(&LegId::from(leg_id))
            .filter(|leg| !leg.remote_registered)
            .map(|leg| {
                // A trusted peer declares the home node's endpoint role. A
                // replacement dial parks that identity until its outcome is known.
                if leg_id == "callee" && !self.meta.transfer_in_progress {
                    if let Some(role) = self.meta.child_leg_role.as_ref() {
                        return role.clone();
                    }
                }
                leg.leg_role().to_string()
            })
    }

    /// Whether the party on the REMOTE end of `leg` is a CC agent: RAW leg
    /// attribution (`agent_id`, or an explicit agent dial intent), independent
    /// of [`Self::leg_role_of`] (which suppresses the role for
    /// home-proxy-routed legs whose home node owns the role event).
    ///
    /// Single decision point for the first-BYE `hangup_by_side` stamps: the
    /// SIP dialog position says nothing about whether the remote is the
    /// agent (queue-dispatch agent leg) or the customer (direct softphone
    /// outbound B leg).
    pub(crate) fn leg_remote_is_agent(&self, leg_id: &LegId) -> bool {
        self.legs.get(leg_id).is_some_and(|leg| {
            leg.agent_id.is_some() || leg.purpose == Some(crate::call::domain::LegPurpose::Agent)
        })
    }

    /// First-BYE `hangup_by_side` stamp for a REMOTE BYE on the caller/A
    /// dialog. The remote is an agent for a direct softphone outbound (the
    /// seat) or a queue-dispatched agent dialed as the caller leg; otherwise
    /// it is the dialed customer.
    pub(crate) fn caller_remote_bye_side(&self) -> &'static str {
        if self.leg_remote_is_agent(&LegId::from("caller")) {
            "caller_remote_agent"
        } else {
            "caller_remote_customer"
        }
    }

    /// First-BYE `hangup_by_side` stamp for a REMOTE BYE on a callee dialog.
    /// Agent-attributed callee legs (queue dispatch / agent bridge / transfer
    /// target) keep `"agent"`; a plain customer callee leg normalizes to
    /// `"callee"` instead of being mislabeled by SIP dialog position.
    pub(crate) fn callee_remote_bye_side(&self, leg_id: Option<&LegId>) -> &'static str {
        if leg_id.is_some_and(|id| self.leg_remote_is_agent(id)) {
            "callee_remote_agent"
        } else {
            "callee_remote_customer"
        }
    }

    fn record_callee_remote_bye(&mut self, leg_id: Option<&LegId>) {
        if self.meta.hangup_reason.is_none() {
            self.meta.hangup_reason = Some(CallRecordHangupReason::ByCallee);
            self.meta.hangup_by_side = Some(self.callee_remote_bye_side(leg_id).to_string());
        }
    }

    /// Established CC-role legs (agent / consult / transfer) still registered
    /// at session teardown — each gets its own leg-scoped `call_hangup` so
    /// consumers filtering by role see every teardown. Home-proxy-routed legs
    /// are excluded: the registration node's child-leg session already
    /// reports their teardown with the role, and a second leg-level event
    /// here would double-report the same agent leg.
    pub(crate) fn cc_leg_teardowns(&self) -> Vec<(String, String)> {
        self.legs
            .iter()
            .filter(|(_, leg)| {
                !leg.remote_registered
                    && !matches!(
                        leg.state,
                        crate::call::domain::LegState::Initializing
                            | crate::call::domain::LegState::Ringing
                            | crate::call::domain::LegState::EarlyMedia
                            | crate::call::domain::LegState::Ending
                    )
                    && (matches!(leg.leg_role(), "agent" | "consult" | "transfer")
                        // A caller leg carrying CC attribution (dispatcher /
                        // IVR root with an attributed seat) reports its own
                        // teardown too — its raw role stays "caller" (prd
                        // S17 A10), but the leg-scoped hangup still names it.
                        || (leg.id.as_str() == "caller" && leg.agent_id.is_some()))
            })
            .map(|(id, leg)| (id.0.clone(), leg.leg_role().to_string()))
            .collect()
    }

    /// Session-scoped `call_answered` (`leg_id: None`), emitted at most once
    /// per session via the `answered_event_emitted` latch.
    ///
    /// DEPRECATED duplicate of the per-leg `call_answered` events that
    /// `update_leg_state` now emits for every leg answer — kept one version
    /// for downstream migration, removed next version.
    ///
    /// Suppressed for child-leg sessions (`meta.child_leg_role`): when a
    /// cluster peer dispatched a queue agent / consult / transfer leg to this
    /// node, the dispatching node already emitted the call's session-level
    /// `call_answered` — this session is one leg of that logical call, not a
    /// new call, and a second answered would break the one-answered-per-call
    /// contract.
    fn emit_session_call_answered_once(&self) {
        if self.meta.child_leg_role.is_some() {
            return;
        }
        if !self
            .answered_event_emitted
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.answered_event_emitted
                .store(true, std::sync::atomic::Ordering::Relaxed);
            self.emit_typed_rwi_event(&crate::rwi::CallAnswered {
                leg_id: None,
                leg_role: None,
                call_id: self.context.session_id.clone(),
            });
        }
    }

    // ── MediaBridge helpers ─────────────────────────────────────────────

    /// Cancel and drop any external (voip/realtime) WS bridge handle.
    /// Idempotent; safe from Drop (cancel is synchronous).
    pub(crate) fn teardown_external_bridge(&mut self, why: &str) {
        if let Some(handle) = self.external_bridge.take() {
            handle.cancel.cancel();
            debug!(session_id = %self.id, why, kind = ?handle.kind, "external bridge torn down");
        }
    }

    pub(super) fn bridge(&self) -> Option<&MediaBridge> {
        self.media.bridge.as_ref()
    }
    pub(super) fn bridge_mut(&mut self) -> Option<&mut MediaBridge> {
        self.media.bridge.as_mut()
    }

    /// Build a `LegConfig` for a MediaBridge leg from the dialplan media
    /// settings. Shared by all leg-creation paths (`ensure_media_leg`,
    /// `ensure_caller_leg`, `create_callee_track`) so transport/codec/port
    /// handling stays consistent.
    /// Whether the media path carries video: only `VideoPolicy::Strip`
    /// disables it (video transcoding is not implemented, so the other
    /// policies all relay at the transport level).
    fn video_relay_enabled(&self) -> bool {
        !matches!(
            self.context.dialplan.media.video_policy,
            Some(crate::proxy::routing::VideoPolicy::Strip)
        )
    }

    fn video_caps_from_sdp(&self, sdp: &str) -> Vec<rustrtc::VideoCapability> {
        let proxy_config = self.server.proxy_config.load();
        crate::media::negotiate::MediaNegotiator::video_caps_for_config(
            &crate::media::negotiate::MediaNegotiator::extract_video_codecs(sdp),
            &proxy_config.video_codecs,
        )
    }

    fn build_leg_config(
        &self,
        transport: MediaTransport,
        codecs: Vec<crate::media::negotiate::CodecInfo>,
        video_codecs: Vec<rustrtc::config::VideoCapability>,
    ) -> crate::media::leg::LegConfig {
        let is_webrtc = transport == MediaTransport::WebRtc;
        let rtp_port_range = if is_webrtc {
            self.context
                .dialplan
                .media
                .webrtc_port_start
                .zip(self.context.dialplan.media.webrtc_port_end)
        } else {
            self.context
                .dialplan
                .media
                .rtp_start_port
                .zip(self.context.dialplan.media.rtp_end_port)
        };
        crate::media::leg::LegConfig {
            quality_stats: self.context.dialplan.media.quality_stats.clone(),
            volume_stats: self.context.dialplan.media.volume_stats.clone(),
            // WebRTC legs gather ICE candidates; relay-only (per dialplan)
            // strips host/srflx so the browser must use the TURN path.
            ice_servers: self
                .context
                .dialplan
                .media
                .ice_servers
                .clone()
                .unwrap_or_default(),
            relay_only: self.context.dialplan.media.relay_only,
            transport,
            codecs,
            video_codecs,
            rtp_port_range,
            external_ip: self.context.dialplan.media.external_ip.clone(),
            // WebRTC must gather host candidates across interfaces. A fixed
            // SIP/RTP bind address is only appropriate for RTP/SDES legs.
            bind_ip: if is_webrtc {
                None
            } else {
                self.context.dialplan.media.bind_ip.clone()
            },
            cname: Some(self.server.rtc_cname.clone()),
            comfort_noise: self.context.dialplan.media.comfort_noise,
            comfort_noise_level_db: self.context.dialplan.media.comfort_noise_level_db,
            // ICE-lite only ever applies to plain-RTP legs (`LegConfig` forces
            // it off for WebRTC/Srtp), so pass the dialplan flag through
            // unconditionally — WebRTC callers are unaffected.
            enable_ice_lite: self.context.dialplan.media.ice_lite,
            // Symmetric-RTP latching: on plain RTP/SRTP legs, follow the
            // peer's observed source address so NAT'd softphones whose SDP
            // advertises a private `c=` still receive audio. WebRTC legs
            // resolve their address via ICE and ignore this.
            enable_latching: self.context.dialplan.media.enable_latching,
            probation_max_packets: self.context.dialplan.media.probation_max_packets,
            // Tag rustrtc media/ICE logs with the session (call) id.
            call_id: Some(self.context.session_id.clone()),
            root_session_id: Some(self.root_session_id_str()),
            relay_ready_timeout: self
                .context
                .dialplan
                .media
                .relay_ready_timeout_secs
                .map(std::time::Duration::from_secs),
            ingress_stall_warn_secs: self
                .context
                .dialplan
                .media
                .ingress_stall_warn_secs
                .unwrap_or(crate::media::ingress_stall::DEFAULT_INGRESS_STALL_WARN_SECS),
        }
    }

    /// Media endpoints outlive bridge membership and are owned by the session.
    pub(super) fn media_leg(&self, id: &LegId) -> Option<crate::media::leg::Leg> {
        self.legs.media_leg(id)
    }

    pub(crate) fn media_side_for_leg(&self, id: &LegId) -> Option<LegSide> {
        self.bridge().and_then(|mb| mb.side_for_leg(id))
    }

    pub fn with_handle(id: SessionId) -> (SipSessionHandle, mpsc::Receiver<CallCommand>) {
        let (cmd_tx, cmd_rx) = mpsc::channel(CMD_CHANNEL_CAPACITY);
        let snapshot_cache: Arc<RwLock<Option<SessionSnapshot>>> = Arc::new(RwLock::new(None));

        let handle = SipSessionHandle {
            session_id: id,
            cmd_tx,
            snapshot_cache,
            app_event_bridge: crate::proxy::proxy_call::state::AppEventBridge::new(),
            application_source: false,
            instance: uuid::Uuid::new_v4(),
        };

        (handle, cmd_rx)
    }

    /// Create the capture queue and task before constructing caller leg A.
    /// The sender becomes immutable state on the leg's plaintext RTP tap.
    /// Recording capture is attached to the caller peer so a call can
    /// start recording on demand at any later stage (IVR node, agent
    /// connect, API command) even when no recording policy enabled it.
    /// Until a backend is requested, the tap skips recording queue work.
    fn setup_recording_capture(
        &mut self,
    ) -> Result<Option<crate::media::media_recorder::RecorderSender>> {
        let _media_runtime_guard = crate::utils::media_enter();
        // Match the recorder's target so enabling its logs also enables call context.
        let sender = tracing::info_span!(target: "rustpbx_media::recorder", "recording", session_id = %self.id)
            .in_scope(|| self.media.recording.setup_recorder_task_for_session(&self.id.to_string()))?;
        Ok(Some(sender))
    }

    /// Effective enable policy owns inspection; subtitle subscriptions are passive.
    pub(crate) async fn maybe_autostart_live_quality(&mut self, at: crate::call::quality::QualityStartWhen) {
        if self.live_quality.is_some() { return; }
        // Cluster child legs never inspect: the root session at the
        // dispatching node already streams both sides — a second tap here
        // would double-bill ASR and duplicate transcripts under one id.
        if self.context.dialplan.extensions.get::<crate::call::cookie::ClusterChildLeg>().is_some() {
            debug!(session_id = %self.id, "cluster child leg: quality inspection stays on the root session");
            return;
        }
        let mut config = self.server.proxy_config.load().quality.clone().unwrap_or_default();
        if let Some(plan) = self.context.dialplan.extensions.get::<crate::call::quality::QualityPlan>() {
            config.apply(plan);
        }
        if !config.enabled { return; }
        if at == crate::call::quality::QualityStartWhen::EarlyMedia
            && config.start_when != crate::call::quality::QualityStartWhen::EarlyMedia
        { return; }
        if let Err(error) = self.start_live_quality().await {
            warn!(session_id = %self.id, ?at, %error, "Auto start quality inspection failed");
            self.emit_transcript_rwi_event(&crate::rwi::TranscriptError {
                call_id: self.context.session_id.clone(), side: None, error: error.to_string(),
            });
        }
    }

    /// Fill missing file options from per-call policy, then server policy.
    /// Explicit RecorderOption values win, including stereo_swap = false.
    fn recorder_option(&self, path: String) -> crate::media::recorder::RecorderOption {
        let policy_guard = self.server.recording_policy.load();
        let global = policy_guard.as_ref().as_ref();
        let local = self.context.dialplan.recording_policy.as_ref();
        let mut option = self
            .context
            .dialplan
            .recording
            .option
            .clone()
            .unwrap_or_default();
        option.recorder_file = path;
        option.samplerate = option
            .samplerate
            .or_else(|| local.and_then(|p| p.samplerate))
            .or_else(|| global.and_then(|p| p.samplerate));
        option.ptime = option
            .ptime
            .or_else(|| local.and_then(|p| p.ptime))
            .or_else(|| global.and_then(|p| p.ptime));
        self.resolve_stereo_assignment(&mut option, local, global);
        option
    }

    /// Resolve the stereo channel assignment for this call into
    /// `option.stereo_swap`, the value every recorder backend consumes.
    ///
    /// `stereo_mode` (per-call option → per-call policy → dialplan → global
    /// policy, default `caller_left`) is the authoritative setting; the
    /// deprecated `stereo_swap` is honoured only when no layer configures a
    /// mode, so legacy deployments keep their behaviour until they migrate.
    /// The `external_left` / `external_right` policies classify the external
    /// party per call (`external_right` is the mirror, placing it right).
    pub(crate) fn resolve_stereo_assignment(
        &self,
        option: &mut crate::media::recorder::RecorderOption,
        local: Option<&crate::config::RecordingPolicy>,
        global: Option<&crate::config::RecordingPolicy>,
    ) {
        use crate::media::recorder::StereoChannelMode;
        let mode = option
            .stereo_mode
            .or_else(|| local.and_then(|p| p.stereo_mode))
            .or(self.context.dialplan.recording.stereo_mode)
            .or_else(|| global.and_then(|p| p.stereo_mode));
        let legacy_swap = option
            .stereo_swap
            .or_else(|| local.and_then(|p| p.stereo_swap))
            .or_else(|| self.context.dialplan.recording.stereo_swap.then_some(true))
            .or_else(|| global.and_then(|p| p.stereo_swap));
        option.stereo_mode = mode;
        option.stereo_swap = Some(match mode {
            Some(StereoChannelMode::CalleeLeft) => true,
            Some(StereoChannelMode::ExternalLeft) => self.external_party_on_left(),
            Some(StereoChannelMode::ExternalRight) => !self.external_party_on_left(),
            Some(StereoChannelMode::CallerLeft) => false,
            // Deprecated fallback: honoured only when no mode is configured.
            None => legacy_swap.unwrap_or(false),
        });
    }

    /// `StereoChannelMode::ExternalLeft` resolution: `true` puts the callee
    /// (leg B) on the left channel, `false` keeps the caller (leg A) there.
    /// `StereoChannelMode::ExternalRight` negates the result so the external
    /// party lands on the right instead.
    ///
    /// The recording tap rides the caller leg (`Ingress → leg A`), so the
    /// question is which side of the call is the external party:
    ///
    /// - UAC originate (RWI/CC): leg A **is** the dialed destination — the
    ///   external customer when a trunk is involved — so it already sits on
    ///   the left. Dialing an internal target leaves both sides internal;
    ///   either way the caller leg stays left.
    /// - Inbound from a trunk (or an external realm, which the routing layer
    ///   folds into `DialDirection::Inbound`): the caller leg is external.
    /// - Extension-dialed outbound: the caller leg is the local extension
    ///   and the callee leg rides the trunk.
    /// - Internal calls: indistinguishable → caller left (documented
    ///   fallback), unless routing sent the call out through a trunk
    ///   (mid-call forward), which makes the callee leg external.
    ///
    /// `ExternalRight` consumes `!external_party_on_left()`, so the
    /// indistinguishable case falls back to caller-right instead.
    fn external_party_on_left(&self) -> bool {
        if self.primary_leg_uac {
            return false;
        }
        if self
            .context
            .cookie
            .get_extension::<TrunkContext>()
            .is_some()
        {
            return false;
        }
        match self.context.dialplan.direction {
            DialDirection::Inbound => false,
            DialDirection::Outbound => true,
            DialDirection::Internal => self
                .context
                .dialplan
                .extensions
                .get::<OutboundTrunkContext>()
                .is_some(),
        }
    }

    /// Clear the `discard` marker on the active recording segment. The
    /// originate failure path uses this to KEEP the pre-answer ringback slice
    /// (an unanswered call's artifact) when it stops the recorder — answered
    /// calls instead stop while the marker is armed, deleting the file.
    pub(crate) fn clear_active_recording_discard(&mut self) {
        if let Some(active) = self.active_recording.as_mut() {
            active.discard = false;
        }
    }

    /// Close the active recording segment when the session hands control to a
    /// successor application (transfer / queue / IVR jump). App-scoped sources
    /// ([`crate::callrecord::RecordingSource::Ivr`]) end with their owning
    /// app — the IVR stage's file is finalized at the hand-off ("截断") so the
    /// agent stage records as its own segment. Policy full-call recordings
    /// (`full`) and external segments keep rolling across the hand-off.
    pub(crate) async fn close_app_scoped_recording(&mut self) {
        let is_app_scoped = self
            .active_recording
            .as_ref()
            .is_some_and(|a| a.source == crate::callrecord::RecordingSource::Ivr);
        if !is_app_scoped {
            return;
        }
        match self.stop_and_publish_recording().await {
            Ok(Some(path)) => {
                info!(
                    session_id = %self.id,
                    path = %path,
                    "IVR recording segment closed at app hand-off"
                );
            }
            Ok(None) => {}
            Err(error) => {
                warn!(
                    session_id = %self.id,
                    %error,
                    "Failed to close IVR recording segment at app hand-off"
                );
            }
        }
    }

    /// Install the recorder implementation selected for this call. Signaling
    /// call sites decide when automatic installation is allowed.
    pub(crate) async fn set_auto_recorder(&mut self) -> Result<()> {
        let recording = self.context.dialplan.recording.clone();
        if self.media.recording.has_recorder().await {
            return Ok(());
        }

        // Source-scoped auto start ([recording].auto_start_except): a call
        // routed to an exempt application (e.g. IVR) installs no auto
        // recorder — the IVR flow records only via its smart-node
        // `record start` actions (segmented IVR/agent recordings).
        let routed_app = match &self.context.dialplan.flow {
            crate::call::DialplanFlow::Application { app_name, .. } => Some(app_name.as_str()),
            _ => None,
        };
        {
            let policy_guard = self.server.recording_policy.load();
            let policy = policy_guard.as_ref().as_ref().or(self
                .context
                .dialplan
                .recording_policy
                .as_ref());
            if let Some(policy) = policy
                && !policy.auto_start_covers_app(routed_app)
            {
                debug!(
                    session_id = %self.id,
                    routed_app = routed_app.unwrap_or("(none)"),
                    "auto recorder skipped: routed app exempted by [recording].auto_start_except"
                );
                self.record_trace(
                    crate::call_errors::TraceEvent::new(
                        crate::call_errors::TraceKind::Recording,
                        format!(
                            "Auto recording skipped (app '{}' exempted by [recording].auto_start_except)",
                            routed_app.unwrap_or("(none)")
                        ),
                    )
                    .severity(crate::call_errors::ErrSeverity::Info)
                    .code(crate::callrecord::recording_upload::recording_trace_codes::AUTOSTART_SKIPPED)
                    .detail(serde_json::json!({ "routed_app": routed_app })),
                );
                return Ok(());
            }
        }

        if recording.uses_file_media() || recording.option.is_some() {
            let path = recording
                .option
                .as_ref()
                .map(|option| option.recorder_file.clone())
                .ok_or_else(|| anyhow!("file recording strategy has no output path"))?;
            if path.trim().is_empty() {
                return Err(anyhow!("file recording strategy has no output path"));
            }
            let profile = self
                .media_leg(&LegId::from("caller"))
                .and_then(|peer| peer.negotiated())
                .ok_or_else(|| anyhow!("No caller media profile for recording"))?;
            let option = self.recorder_option(path.clone());
            self.media
                .recording
                .start_recording(profile, option, 2, false, None)
                .await?;
            self.active_recording = Some(crate::callrecord::ActiveRecording {
                path,
                segment_type: "full".to_string(),
                source: crate::callrecord::RecordingSource::Full,
                segment_id: "full".to_string(),
                seq: 1,
                label: "full".to_string(),
                started_at: chrono::Utc::now(),
                notify_app: false,
                unique_id: uuid::Uuid::new_v4().to_string(),
                discard: false,
                metadata: Default::default(),
            });
            debug!(session_id = %self.id, backend = "file", "auto recorder installed");
            self.record_trace(
                crate::call_errors::TraceEvent::new(
                    crate::call_errors::TraceKind::Recording,
                    "Recording started (auto, full call)",
                )
                .severity(crate::call_errors::ErrSeverity::Info)
                .code(crate::callrecord::recording_upload::recording_trace_codes::STARTED)
                .detail(serde_json::json!({
                    "backend": "file",
                    "path": self.active_recording.as_ref().map(|r| r.path.clone()),
                    "segment_type": "full",
                    "recording_type": format!("{:?}", recording.recording_type),
                })),
            );
            return Ok(());
        }

        let sipflow_backend = self
            .server
            .sip_flow
            .as_ref()
            .and_then(|flow| flow.backend())
            .ok_or_else(|| anyhow!("SipFlow recording strategy has no backend"))?;
        // RTP capture stores leg ids per packet; resolving the stereo mode
        // here lets the capture swap them so the external party lands on
        // leg 0 — the left channel of every exported WAV.
        let policy_guard = self.server.recording_policy.load();
        let mut channel_option = crate::media::recorder::RecorderOption::default();
        self.resolve_stereo_assignment(
            &mut channel_option,
            self.context.dialplan.recording_policy.as_ref(),
            policy_guard.as_ref().as_ref(),
        );
        let recorder = crate::media::media_recorder::SipflowRecorder::new(
            sipflow_backend,
            self.context.session_id.clone(),
        )
        .with_swapped_legs(channel_option.stereo_swap.unwrap_or(false));
        self.media
            .recording
            .set_recorder(Box::new(recorder), None)
            .await?;
        debug!(session_id = %self.id, backend = "sipflow", "auto recorder installed");
        self.record_trace(
            crate::call_errors::TraceEvent::new(
                crate::call_errors::TraceKind::Recording,
                "Recording started (auto, sipflow capture)",
            )
            .severity(crate::call_errors::ErrSeverity::Info)
            .code(crate::callrecord::recording_upload::recording_trace_codes::STARTED)
            .detail(serde_json::json!({
                "backend": "sipflow",
                "recording_type": format!("{:?}", recording.recording_type),
            })),
        );
        Ok(())
    }

    /// Install the auto recorder when the dialplan asks for `stage`, tracing
    /// the outcome into the call trace: `recording.start_failed` (kind error,
    /// severity warn) when installation fails — previously this path only
    /// logged and the CDR could not explain a call without its recording.
    pub(crate) async fn set_auto_recorder_traced(
        &mut self,
        stage: Option<crate::config::RecordingAutoStartAt>,
    ) {
        if !self.should_auto_start_recording(stage) {
            return;
        }
        if let Err(error) = self.set_auto_recorder().await {
            warn!(session_id = %self.id, %error, "Auto recorder installation failed");
            self.record_trace(
                crate::call_errors::TraceEvent::new(
                    crate::call_errors::TraceKind::Error,
                    format!("Recording failed to start: {error}"),
                )
                .severity(crate::call_errors::ErrSeverity::Warn)
                .code(crate::callrecord::recording_upload::recording_trace_codes::START_FAILED)
                .detail(serde_json::json!({ "error": error.to_string() })),
            );
        }
    }

    pub(super) fn root_session_id_str(&self) -> String {
        self.meta
            .root_session_id
            .clone()
            .unwrap_or_else(|| self.context.session_id.clone())
    }

    fn routing_session_id(
        context: &CallContext,
        peer_dispatch_id: Option<&str>,
        root_id: Option<&str>,
    ) -> Option<String> {
        if context
            .dialplan
            .extensions
            .get::<crate::proxy::call::TrunkReentryCorrelation>()
            .is_some()
        {
            return Some(context.session_id.clone());
        }
        peer_dispatch_id
            .filter(|dispatch| root_id.is_some_and(|root| root != *dispatch))
            .map(str::to_owned)
    }

    fn recording_root_dir(&self) -> String {
        self.server
            .recording_policy
            .load()
            .as_ref()
            .as_ref()
            .map(|p| p.recorder_path())
            .unwrap_or_else(|| "recordings".to_string())
    }

    /// Resolve the file-name label for a recording segment: explicit
    /// `config.label` → resolved/known agent id → ivr name (session
    /// extensions) → `segment_type`. Extensions are populated by the routing
    /// layer (`ivr`) and the CC addon (`resolved_agent_id` / `agent_id`) as
    /// the call progresses, so the same session yields `main-ivr` during the
    /// IVR stage and `1001` once an agent answers.
    fn recording_label(&self, config_label: Option<&str>, segment_type: &str) -> String {
        config_label
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.pinned_agent_id())
            .or_else(|| self.session_ext_get("agent_id"))
            .or_else(|| self.session_ext_get("ivr"))
            .unwrap_or_else(|| segment_type.to_string())
    }

    /// Close out the active recording segment: move
    /// [`crate::callrecord::ActiveRecording`] into a completed
    /// [`crate::callrecord::RecordingSegment`]. Returns `None` for a
    /// `discard`-flagged segment (file deleted, CDR entry suppressed);
    /// otherwise `(notify_app, unique_id)` — the id carried on RWI
    /// `record_stopped` — plus whether the running CallApp is notified.
    fn finalize_active_recording_segment(
        &mut self,
        result: &crate::media::media_recorder::RecordingResult,
    ) -> Option<(bool, Option<String>)> {
        let ended_at = chrono::Utc::now();
        let active = self.active_recording.take();
        if active.as_ref().is_some_and(|a| a.discard) {
            let path = std::path::Path::new(&result.path);
            if let Err(error) = std::fs::remove_file(path) {
                warn!(
                    session_id = %self.id,
                    path = %result.path,
                    %error,
                    "Failed to discard recording segment file"
                );
            }
            let _ = std::fs::remove_file(crate::callrecord::upload_failed_marker_path(path));
            return None;
        }
        let (segment_type, segment_id, seq, label, started_at, unique_id, notify_app, metadata) =
            if let Some(active) = active {
                (
                    active.segment_type,
                    active.segment_id,
                    active.seq,
                    active.label,
                    Some(active.started_at.to_rfc3339()),
                    Some(active.unique_id),
                    active.notify_app,
                    active.metadata,
                )
            } else {
                (
                    "full".to_string(),
                    "full".to_string(),
                    0,
                    "full".to_string(),
                    None,
                    Some(uuid::Uuid::new_v4().to_string()),
                    false,
                    Default::default(),
                )
            };
        self.completed_recording_segments
            .push(crate::callrecord::RecordingSegment {
                path: result.path.clone(),
                size: result.file_size,
                segment_type,
                segment_id,
                seq,
                label,
                started_at,
                ended_at: Some(ended_at.to_rfc3339()),
                duration_secs: result.duration_secs,
                unique_id: unique_id.clone(),
                metadata,
            });
        Some((notify_app, unique_id))
    }

    /// Put a leg on hold playing a file as hold music (looping).
    /// Ensure a conference exists — create it if missing.

    pub(super) async fn ensure_conference(&self, conf_id: &str, max: Option<usize>) -> Result<()> {
        let conf_id_obj = crate::call::runtime::ConferenceId::from(conf_id);
        if self
            .server
            .conference_server
            .get_conference(&conf_id_obj)
            .await
            .is_none()
        {
            info!(session_id = %self.id, conf_id = %conf_id, "Creating conference");
            self.server
                .conference_server
                .create_conference(conf_id_obj, max)
                .await
                .map_err(|e| anyhow!("Failed to create conference '{}': {}", conf_id, e))?;
        }
        Ok(())
    }

    /// Attach one participant to a mixer and retain its bridge on the local
    /// leg. Other participants in this session keep their own bridge handles.
    pub(super) async fn try_start_and_store_bridge(
        &mut self,
        conf_id: &str,
        leg: &LegId,
        label: &str,
    ) -> Result<()> {
        let prefix = format!("{}-", self.id);
        let local_leg = LegId::from(leg.as_str().strip_prefix(&prefix).unwrap_or(leg.as_str()));
        self.require_leg(&local_leg)?;
        let participant_leg = self.participant_leg(&local_leg);
        let current_room = self
            .server
            .conference_server
            .get_conference_id_for_leg(&participant_leg)
            .await;
        if let Some(room) = current_room.as_ref() {
            if room.0 == conf_id
                && self
                    .legs
                    .conference_bridge_handle(&local_leg)
                    .is_some_and(|handle| !handle.cancel_token.is_cancelled())
            {
                return Ok(());
            }
        }
        // Moving to another mixer must stop the old bridge and remove its
        // membership before registering this participant in the new room.
        drop(self.legs.remove_conference_bridge_handle(&local_leg));
        if let Some(room) = current_room {
            self.server
                .conference_server
                .remove_participant(&room, &participant_leg)
                .await?;
        }
        if self.conference_bridge.conf_id.is_none() {
            if let Some(mb) = self.bridge_mut() {
                mb.unbridge().await?;
            }
        }
        let handle = self
            .start_conference_media_bridge(conf_id, &participant_leg)
            .await
            .map_err(|error| {
                warn!(session_id = %self.id, %participant_leg, %error, "Failed to start {}", label);
                error
            })?;
        self.legs.set_conference_bridge_handle(local_leg, handle);
        self.conference_bridge.conf_id = Some(conf_id.to_string());
        info!(session_id = %self.id, leg_id = %participant_leg, "{} started", label);
        Ok(())
    }

    /// Start (or restart if already running) an application.
    pub(crate) async fn ensure_app_running(
        &self,
        kind: &str,
        params: Option<serde_json::Value>,
        label: &str,
    ) -> Result<()> {
        self.ensure_app_running_with(kind, params, true, label, None)
            .await
    }

    pub(crate) async fn ensure_app_running_with_route_context(
        &self,
        kind: &str,
        params: Option<serde_json::Value>,
        auto_answer: bool,
        label: &str,
        route_context: crate::call::app::AppRouteContext,
    ) -> Result<()> {
        self.ensure_app_running_with(kind, params, auto_answer, label, Some(route_context))
            .await
    }

    /// Like [`Self::ensure_app_running`] but with an explicit `auto_answer`.
    ///
    /// Shared by `ensure_app_running` and `start_queue_app`: the app runtime
    /// keeps the previously-started app registered (e.g. an IVR that handed
    /// control over via `AppAction::Transfer`) until an explicit `stop_app`,
    /// so `start_app` returns [`AppRuntimeError::AlreadyRunning`]. All app
    /// transitions recover by stopping the stale app and restarting instead of
    /// failing into dead air.
    async fn ensure_app_running_with(
        &self,
        kind: &str,
        params: Option<serde_json::Value>,
        auto_answer: bool,
        label: &str,
        route_context: Option<crate::call::app::AppRouteContext>,
    ) -> Result<()> {
        use crate::call::runtime::AppRuntimeError;
        let result = if let Some(context) = route_context.clone() {
            self.app_runtime
                .start_app_with_route_context(kind, params.clone(), auto_answer, context)
                .await
        } else {
            self.app_runtime
                .start_app(kind, params.clone(), auto_answer)
                .await
        };
        match result {
            Ok(()) => {
                // App now drives the session — suppress the RTP watchdog unless
                // a real callee is already bridged.
                self.sync_rtp_timeout_pause();
                Ok(())
            }
            Err(AppRuntimeError::AlreadyRunning(_)) => {
                warn!(session_id = %self.id, app = %label, "runtime still marked running, restarting app");
                match self
                    .app_runtime
                    .stop_app(Some(format!("restart {}", label)))
                    .await
                {
                    Ok(()) | Err(AppRuntimeError::NotRunning) => {}
                    Err(stop_err) => {
                        warn!(session_id = %self.id, error = ?stop_err, "Failed to stop existing {} app", label)
                    }
                }
                let restarted = if let Some(context) = route_context {
                    self.app_runtime
                        .start_app_with_route_context(kind, params, auto_answer, context)
                        .await
                } else {
                    self.app_runtime.start_app(kind, params, auto_answer).await
                };
                restarted
                    .map(|()| self.sync_rtp_timeout_pause())
                    .map_err(|e| anyhow!("Failed to restart {}: {:?}", label, e))
            }
            Err(e) => Err(anyhow!("Failed to start {}: {:?}", label, e)),
        }
    }

    pub(super) async fn bind_suspended_ivr_exec_to_current_app(&self) {
        if let Some(invocation) = self.app_runtime.current_app_invocation().await {
            crate::proxy::proxy_call::ivr_exec_hook::bind_ivr_exec(
                &self.extensions,
                invocation.app_execution_id,
            );
        }
    }

    pub(super) async fn complete_suspended_ivr_exec(&mut self, outcome: Result<String, &str>) {
        let exact_result_leg = outcome.is_ok();
        if crate::proxy::proxy_call::ivr_exec_hook::finish_suspended_ivr_exec(
            &self.extensions,
            outcome,
        ) {
            self.run_app_exit_hooks(None, exact_result_leg).await;
        }
    }

    pub(super) async fn fail_suspended_ivr_handoff(&mut self, reason: &str, detail: String) {
        if self.meta.ivr_flow_suspended {
            self.meta.ivr_flow_suspended = false;
            self.emit_suspended_flow_session_end(
                crate::call::app::ivr::provider::SessionEndReason {
                    reason: crate::call::app::ivr::provider::SessionEndTag::Error,
                    detail: Some(detail),
                },
            )
            .await;
        }
        self.complete_suspended_ivr_exec(Err(reason)).await;
    }

    /// Map a REFER status code to a human-readable reason string.
    pub(super) fn refer_reason_for_status(status: u16) -> Option<&'static str> {
        match status {
            202 | 100..=199 => None,
            405 | 420 | 501 => Some("refer_not_supported"),
            _ if status >= 400 => Some("refer_rejected"),
            _ => Some("unexpected_response"),
        }
    }

    /// Unified constructor shared by [`new`] (UAS) and [`new_uac`] (UAC).
    fn new_inner(
        server: SipServerRef,
        cancel_token: CancellationToken,
        call_record_sender: Option<CallRecordSender>,
        context: CallContext,
        mode: ConstructMode<'_>,
        use_media_proxy: bool,
    ) -> (Self, SipSessionHandle, mpsc::Receiver<CallCommand>) {
        let session_id_str = context.session_id.clone();
        let original_caller = context.original_caller.clone();
        let original_callee = context.original_callee.clone();
        let concurrent_call_lease = context.dialplan.concurrent_call_lease.take();

        let session_id = SessionId::from(session_id_str.clone());

        let media_profile = if use_media_proxy {
            MediaRuntimeProfile::from_media_path(MediaPathMode::Anchored)
        } else {
            MediaRuntimeProfile::from_media_path(MediaPathMode::Bypass)
        };

        let cmd_capacity = server.proxy_config.load().session_cmd_channel_capacity;
        let (cmd_tx, cmd_rx) = mpsc::channel(cmd_capacity);
        let snapshot_cache: Arc<RwLock<Option<SessionSnapshot>>> = Arc::new(RwLock::new(None));
        let app_event_bridge = crate::proxy::proxy_call::state::AppEventBridge::new();

        let sip_handle = SipSessionHandle {
            session_id: session_id.clone(),
            cmd_tx: cmd_tx.clone(),
            snapshot_cache: snapshot_cache.clone(),
            app_event_bridge: app_event_bridge.clone(),
            application_source: false,
            instance: uuid::Uuid::new_v4(),
        };

        // Build ApplicationContext for call apps (IVR, voicemail, etc.).
        // UAS mode extracts SIP headers from the inbound INVITE; UAC mode has
        // no inbound request.
        let sip_headers = match mode {
            ConstructMode::Uas { server_dialog } => {
                Self::routed_sip_headers(&context, &server_dialog.initial_request())
            }
            ConstructMode::Uac => Default::default(),
        };
        // Resolve the root session id for the whole logical call.
        // UAS: an inbound INVITE re-attaches this leg to an existing root
        // session when it carries, in priority order:
        //   1. a SIP `Session-ID` header (RFC 7989) whose local-uuid is the
        //      upstream PBX/cluster global session id (B2BUA legs stamped by
        //      `session_id_for_outgoing_leg`);
        //   2. a CC User-to-User header (RFC 7433, purpose=call-center) —
        //      legacy channel, kept for mixed-version clusters.
        // Otherwise this session IS the root.
        // UAC (originate): this session is the root by definition.
        //
        // The same UUI may also declare the leg's dial intent (`leg=agent` /
        // `consult` / `transfer`), with trust split by source:
        //   - from a CLUSTER PEER → `child_leg_role`: this session is a child
        //     leg of a call dispatched by another node — not a new call — so
        //     it suppresses its duplicate lifecycle and stamps `leg_role`. An
        //     external caller must not be able to plant this.
        //   - from anyone else (the agent's own self-dialed INVITE, restsend
        //     consult / Replaces transfer-target) → `dial_leg_role`: a stats
        //     marker — persisted into `cc_calls.leg_role` by the CC hook and
        //     excluded from the agent's today metrics (a consult/transfer leg
        //     is part of an existing logical call, not a new business call).
        //     It never shapes the lifecycle.
        // Anonymous `X-*` headers are not allowed on the wire, so the device
        // declares through the same RFC 7433 header; its data part may be
        // junk, so the UUI fallback only seeds root linkage from UUID-like
        // data when a leg intent is declared (legacy peer correlation without
        // `leg=` stays raw for mixed-version clusters).
        let mut peer_dispatch_id = None;
        let (mut root_session_id, child_leg_role, dial_leg_role) = match mode {
            ConstructMode::Uas { server_dialog } => {
                let request = server_dialog.initial_request();
                let cc_uui = crate::call::uui::extract_cc_uui(&request.headers);
                // Trunk-level correlation header outranks the standard
                // channels for root linkage too: a trunk declaring
                // `session_id_header` merges/roots its calls by THAT header —
                // a standard `Session-ID` header riding the same INVITE
                // (e.g. added by an intermediate SBC) must not re-root it.
                // Registered clients (no `TrunkContext`) cannot plant it.
                let trunk_root = context
                    .cookie
                    .get_extension::<TrunkContext>()
                    .and_then(|trunk| server.data_context.session_id_header_for(Some(&trunk.name)))
                    .and_then(|name| {
                        crate::call::session_id::extract_from_source_header(&request, &name)
                    });
                let from_peer = Self::from_cluster_peer(&server, &context.cookie);
                let from_trunk = context.cookie.get_extension::<TrunkContext>().is_some();
                let device_custom_roots = server
                    .proxy_config
                    .load()
                    .session_id_device_custom_root;
                let (inherited, uui_root) = if trunk_root.is_some() {
                    (None, None)
                } else {
                    let inherited = crate::call::session_id::extract_inherited(&request);
                    // Peer-trusted seam: a peer may dispatch a child leg of a
                    // call whose root is a CUSTOM correlation string — accept
                    // it so the agent-home node keeps one id across the
                    // logical call. Untrusted sources stay hex-only — unless
                    // the operator opted in (`session_id_device_custom_root`):
                    // first-party LAN devices forwarding business correlation
                    // ids on CC legs (`leg=` + a normalize_custom-shaped data
                    // part) then link the same way. The UUI data part IS the
                    // root candidate (`parse_uui` maps the first segment).
                    let uui_root = cc_uui
                        .as_ref()
                        .filter(|uui| {
                            uui.leg.is_none()
                                || crate::call::session_id::normalize_inherited(&uui.session_id)
                                    .is_some()
                                || (from_peer
                                    && crate::call::session_id::normalize_custom(
                                        &uui.session_id,
                                    )
                                    .is_some())
                                || (crate::call::session_id::device_custom_root_linkage_allowed(
                                    device_custom_roots,
                                    from_peer,
                                    from_trunk,
                                    uui.leg.as_deref(),
                                    &uui.session_id,
                                ) && crate::call::session_id::normalize_custom(
                                    &uui.session_id,
                                )
                                .is_some())
                        })
                        .map(|uui| uui.session_id.clone());
                    (inherited, uui_root)
                };
                let root = match (inherited, uui_root) {
                    (Some(header), Some(uui)) => {
                        // RFC wire padding changes the representation, not the root.
                        // Only matching UUI can recover its original short length;
                        // legitimate leading-zero UUIDs otherwise remain intact.
                        let original = crate::call::session_id::normalize_inherited(&uui)
                            .filter(|id| id.len() < crate::call::session_id::LENGTH_MAX)
                            .filter(|id| format!("{id:0>32}") == header);
                        Some(original.unwrap_or(header))
                    }
                    (header, uui) => header.or(uui),
                };
                let declared = cc_uui
                    .as_ref()
                    .and_then(|uui| uui.leg.as_deref())
                    .filter(|leg| crate::call::uui::is_known_leg_role(leg))
                    .map(str::to_string);
                let child = if from_peer { declared.clone() } else { None };
                let dial = if from_peer { None } else { declared };
                // A split delivery takes the dispatching session as its
                // binding and the marker's root as its logical root. An
                // adopted agent dial — its root candidate already IS the
                // marker's root (`reentry_marker_means_split`) — is NOT a
                // split delivery: it gets no binding, so it never owns the
                // CDR row the minting session writes (`CdrRowOwner`).
                let root = if child.is_some()
                    && let Some(dispatch_id) = root.as_ref()
                    && let Some(logical_root) = crate::call::session_id::extract_peer_reentry_root(&request)
                    && crate::call::session_id::reentry_marker_means_split(
                        child.as_deref(),
                        dispatch_id,
                        &logical_root,
                    )
                {
                    peer_dispatch_id = Some(dispatch_id.clone());
                    Some(logical_root)
                } else {
                    root
                };
                let root = context
                    .dialplan
                    .extensions
                    .get::<crate::proxy::call::TrunkReentryCorrelation>()
                    .map(|correlation| correlation.0.clone())
                    .or(root);
                (root, child, dial)
            }
            ConstructMode::Uac => (None, None, None),
        };
        let peer_consultation_ids = match mode {
            ConstructMode::Uas { server_dialog } if child_leg_role.is_some() => {
                crate::call::session_id::extract_peer_consultation_ids(
                    &server_dialog.initial_request(),
                )
            }
            _ => None,
        };
        let consultation_peer_dialog_id = match mode {
            ConstructMode::Uas { server_dialog }
                if child_leg_role.as_deref() == Some("agent")
                    && peer_consultation_ids.is_some()
                    && crate::call::session_id::peer_consultation_uses_data_join(
                        &server_dialog.initial_request(),
                    ) => Some(server_dialog.id().call_id),
            _ => None,
        };
        let consult_parent_session_id = peer_consultation_ids
            .as_ref()
            .map(|(parent, _)| parent.clone());
        let consult_session_id = peer_consultation_ids.map(|(_, child)| child);
        let call_info = CallInfo {
            session_id: session_id_str.clone(),
            caller: original_caller.clone(),
            callee: original_callee.clone(),
            direction: context.dialplan.direction.to_string(),
            started_at: chrono::Utc::now(),
            sip_headers,
            route_name: context
                .metadata
                .as_ref()
                .and_then(|m| m.get("route_name").cloned()),
        };
        let session_extensions = crate::proxy::proxy_call::session_hooks::SessionExtensions::new();
        let split_peer_delivery = peer_dispatch_id.is_some();
        let routing_session_id =
            Self::routing_session_id(&context, peer_dispatch_id.as_deref(), root_session_id.as_deref());
        if let Some(dispatch_id) = peer_dispatch_id {
            session_extensions
                .write()
                .insert(crate::proxy::proxy_call::session_hooks::PeerDispatchSessionId(dispatch_id));
        }
        if let Some(replaced) = context
            .dialplan
            .extensions
            .get::<crate::call::ReplacedSessionRecord>()
        {
            root_session_id = Some(replaced.root_session_id.clone());
            session_extensions.write().insert(replaced.clone());
        }

        let mut app_ctx = ApplicationContext::new(
            server.database.clone().unwrap_or_default(),
            call_info,
            Arc::new(crate::config::Config {
                proxy: (*server.proxy_config.load_full()).clone(),
                ..Default::default()
            }),
            server.http_client.clone(),
        );
        app_ctx.rwi_gateway = server.rwi_gateway.clone();
        app_ctx.ivr_trace = server.ivr_trace.clone();
        app_ctx.session_extensions = session_extensions.clone();

        let app_factory = Arc::new(BuiltinAppFactory::new(
            server.addon_registry.clone(),
            server.agent_registry.clone(),
        ));
        app_ctx.app_factory = Some(app_factory.clone());

        // Populate RWI CallMetaStore so events emitted from this session
        // (call_hangup, call_no_answer, etc.) are enriched with call context.
        if let Some(ref gw) = server.rwi_gateway {
            // Device-dialed transfer leg (RFC 7433 UUI `leg=consult` /
            // `leg=transfer` — restsend-call consult & Replaces
            // transfer-target INVITEs): synthesize the transfer-flow origin
            // from the dialing party so every event of this leg reports
            // `transfer_source`. The cluster child-leg role
            // (`child_leg_role`) is deliberately excluded — the dispatching
            // node owns the origin; this node cannot know the transferor.
            let device_transfer_source = dial_leg_role.as_deref().and_then(|_| {
                crate::models::call_record::extract_sip_username(&original_caller).map(
                    |agent_id| crate::rwi::TransferSource {
                        source_type: "agent".to_string(),
                        name: None,
                        ivr_node_id: None,
                        agent_id: Some(agent_id),
                        agent_name: None,
                    },
                )
            });
            let meta = crate::rwi::proto::CallMeta {
                session_id: Some(
                    root_session_id
                        .clone()
                        .unwrap_or_else(|| session_id_str.clone()),
                ),
                routing_session_id,
                caller: Some(original_caller.clone()),
                callee: Some(original_callee.clone()),
                caller_name: extract_sip_username(&original_caller),
                callee_name: extract_sip_username(&original_callee),
                direction: Some(context.dialplan.direction.to_string()),
                trunk: context
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("trunk").cloned()),
                // UAS: root = this session's own call context (root=self).
                // UAC: no cross-session propagation for originated legs.
                root: match mode {
                    ConstructMode::Uas { .. } => Some(crate::rwi::proto::RootCallInfo {
                        caller: Some(original_caller.clone()),
                        caller_name: extract_sip_username(&original_caller),
                        callee: Some(original_callee.clone()),
                        callee_name: extract_sip_username(&original_callee),
                        call_id: Some(session_id_str.clone()),
                        start_time: Some(context.created_at.clone()),
                    }),
                    ConstructMode::Uac => None,
                },
                consult_parent_session_id: consult_parent_session_id.clone(),
                consult_session_id: consult_session_id.clone(),
                ..Default::default()
            };
            // A device-dialed transfer leg also marks the ROOT session's
            // meta (same node): the root's later events (customer hold,
            // completing REFER, teardown) then carry the same origin. Keep
            // the root's existing stash if a transfer was already in flight.
            let mut meta = meta;
            if let Some(source) = device_transfer_source.clone() {
                meta.transfer_source = Some(source.clone());
                if let Some(ref root) = root_session_id
                    && root != &session_id_str
                {
                    let g = gw.read();
                    if let Some(mut root_meta) = g.meta_store.get_sync(root)
                        && root_meta.transfer_source.is_none()
                    {
                        root_meta.transfer_source = Some(source);
                        g.meta_store.insert(root.clone(), root_meta);
                    }
                }
            }
            gw.read().meta_store.insert(session_id_str.clone(), meta);
        }

        let app_runtime: Arc<dyn AppRuntime> = Arc::new(
            DefaultAppRuntime::new(AppRuntimeConfig {
                session_id: session_id_str.clone(),
                handle: sip_handle.clone(),
                context: Arc::new(app_ctx),
            })
            .with_factory(app_factory),
        );

        let mut meta = crate::proxy::proxy_call::call_meta::CallMeta::default();
        meta.root_session_id = root_session_id;
        meta.consult_parent_session_id = consult_parent_session_id;
        meta.consult_session_id = consult_session_id;
        meta.child_leg_role = child_leg_role;
        meta.dial_leg_role = dial_leg_role;
        let owns_statistics = !split_peer_delivery && crate::proxy::proxy_call::session_hooks::owns_statistics_at_birth(
            meta.child_leg_role.is_some(),
            meta.child_leg_role.as_deref(),
            meta.root_session_id.as_deref(),
            &session_id_str,
        );
        meta.routed_caller = context.dialplan.caller.as_ref().map(|uri| uri.to_string());
        meta.routed_callee = context
            .dialplan
            .first_target()
            .map(|target| target.aor.to_string());

        // Caller offer SDP: UAS extracts from the inbound INVITE; UAC has none
        // yet (populated later when media is set up).
        let caller_offer = match mode {
            ConstructMode::Uas { server_dialog } => {
                Self::extract_sdp(server_dialog.initial_request().body())
            }
            ConstructMode::Uac => None,
        };

        // Caller dialog + leg wiring differs by mode.
        let (caller_dialog_field, caller_leg_dialog) = match mode {
            ConstructMode::Uas { server_dialog } => (
                Some(server_dialog.clone()),
                Some(rsipstack::dialog::dialog::Dialog::Invite(
                    server_dialog.clone(),
                )),
            ),
            ConstructMode::Uac => (None, None),
        };
        // UAC sessions (RWI/CC originate) own the dialed destination on their
        // caller (A) media leg — the direction enum cannot describe that
        // topology, so recording channel resolution needs this flag.
        let primary_leg_uac = matches!(mode, ConstructMode::Uac);

        let session = Self {
            id: session_id.clone(),
            state: SessionState::Initializing,
            bridge: BridgeConfig::new(),
            media_profile: media_profile.clone(),
            app_runtime,
            snapshot_cache: snapshot_cache.clone(),
            server,
            caller_dialog: caller_dialog_field,
            callee_dialogs: Arc::new(DashMap::new()),
            legs: {
                use crate::proxy::proxy_call::leg_registry::LegRegistry;
                let mut lr = LegRegistry::new();
                let caller_id = LegId::from("caller");
                lr.add_leg(caller_id.clone(), Leg::new(caller_id), caller_leg_dialog);
                // Placeholder "callee" slot: dial flows overwrite it when the
                // B leg attaches. Without it, an early `update_media_path`
                // (e.g. ResumeMedia after ringback playback) sees an
                // incomplete bridge pair and clears the route. The leg's own
                // id MUST match the registry key — hangup queues BYEs by
                // `leg.id` and an empty id would never resolve its dialog.
                lr.insert(LegId::from("callee"), Leg::new(LegId::from("callee")));
                lr
            },
            pending_hangup: HashSet::new(),
            blind_release_byes: HashMap::new(),
            pending_refers: HashMap::new(),
            pending_customer_transfer_release: None,
            app_media_leg: Arc::new(RwLock::new(None)),
            conference: None,
            local_three_way: parking_lot::Mutex::new(None),
            local_three_way_parent_watch: None,
            local_three_way_parent_ended_by_watch: None,
            local_three_way_merged: std::sync::Arc::new(
                std::sync::atomic::AtomicBool::new(false),
            ),
            context,
            owns_statistics,
            concurrent_call_lease,
            transient_leases: Vec::new(),
            call_record_sender,
            cancel_token,
            meta,
            call_span: tracing::Span::current(),
            media: crate::proxy::proxy_call::media_state::MediaState::new(caller_offer),
            timers: HashMap::new(),
            update_refresh_disabled: HashSet::new(),
            timer_queue: DelayQueue::new(),
            timer_keys: HashMap::new(),
            callee_event_tx: None,
            pending_dynamic_dialogs: Arc::new(DashMap::new()),
            callee_guards: Vec::new(),
            reporter: None,
            cdr_sent: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            answered_event_emitted: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            any_leg_reached_connected: false,
            child_role_hangup_reported: std::sync::atomic::AtomicBool::new(false),
            app_event_bridge: app_event_bridge.clone(),
            extensions: session_extensions,
            conference_bridge: crate::call::runtime::SessionConferenceBridge::new(),
            transfer_partner: None,
            retained_transfer: None,
            routed_consultation_origin: None,
            routed_consultation_data_join: None,
            reported_retained_commit: None,
            consultation_peer_dialog_id,
            pending_relayed_refer: None,
            registry_instance: sip_handle.instance_token(),
            bridge_dtmf_tx: Arc::new(parking_lot::RwLock::new(None)),
            bridge_trace_context: Arc::new(parking_lot::Mutex::new(None)),
            resumed_bridge_ctx: Arc::new(parking_lot::Mutex::new(None)),
            bridge_dtmf_digits: Arc::new(parking_lot::Mutex::new(Vec::new())),
            external_bridge: None,
            cmd_tx: Some(cmd_tx.clone()),
            handle: sip_handle.clone(),
            session_registry_guard: None,
            dialog_registry_guards: HashMap::new(),
            dtmf_digits: Vec::new(),
            active_plays: std::collections::HashMap::new(),
            live_quality: None,
            active_recording: None,
            completed_recording_segments: Vec::new(),
            recording_seq: 0,
            primary_leg_uac,
        };

        // Seed the call trace with the resolved dialplan snapshot (ts≈0):
        // routing summary plus the effective media/recording parameters. The
        // full parameter block is persisted separately as
        // `metadata["dialplan"]` when the CDR snapshot is built.
        let mut session = session;
        session.record_trace(
            crate::call_errors::TraceEvent::new(
                crate::call_errors::TraceKind::Dialplan,
                session.context.dialplan.summary_line(),
            )
            .detail(session.context.dialplan.snapshot_json()),
        );

        // Record the correlation facts on the session's call span — the
        // data plane log renderers read; no line rendering here.
        let root = session
            .meta
            .root_session_id
            .clone()
            .unwrap_or_else(|| session.context.session_id.clone());
        if let Some(field) = session
            .call_span
            .metadata()
            .and_then(|meta| meta.fields().field("traceid"))
        {
            session.call_span.record(&field, root);
        }

        (session, sip_handle, cmd_rx)
    }

    pub fn new(
        server: SipServerRef,
        cancel_token: CancellationToken,
        call_record_sender: Option<CallRecordSender>,
        context: CallContext,
        server_dialog: InviteDialog,
        use_media_proxy: bool,
    ) -> (Self, SipSessionHandle, mpsc::Receiver<CallCommand>) {
        Self::new_inner(
            server,
            cancel_token,
            call_record_sender,
            context,
            ConstructMode::Uas {
                server_dialog: &server_dialog,
            },
            use_media_proxy,
        )
    }

    /// Construct a SipSession in **UAC / outbound mode** (no inbound caller
    /// dialog). RWI originate prepares MediaBridge A after construction, uses
    /// its SDP for the first outbound INVITE, and attaches the answered dialog
    /// to that same leg. Later call.leg_add dialogs use the callee state channel.
    #[allow(clippy::too_many_arguments)]
    pub fn new_uac(
        server: SipServerRef,
        cancel_token: CancellationToken,
        call_record_sender: Option<CallRecordSender>,
        context: CallContext,
        use_media_proxy: bool,
    ) -> (Self, SipSessionHandle, mpsc::Receiver<CallCommand>) {
        Self::new_inner(
            server,
            cancel_token,
            call_record_sender,
            context,
            ConstructMode::Uac,
            use_media_proxy,
        )
    }

    /// Resolve the effective ring/setup timeout for a call.
    ///
    /// Precedence: per-call/route/trunk `dialplan.max_ring_time`, then the
    /// live (hot-reloadable) global `ProxyConfig.max_ring_time`. `None` means
    /// the ring timeout is disabled (ring until answered or caller cancels).
    fn effective_ring_timeout(
        dialplan: &crate::call::Dialplan,
        server: &SipServerRef,
    ) -> Option<std::time::Duration> {
        dialplan.max_ring_time.or_else(|| {
            server
                .proxy_config
                .load()
                .max_ring_time
                .filter(|&secs| secs > 0)
                .map(std::time::Duration::from_secs)
        })
    }

    /// Seed the RWI `CallMeta` + session attribution with the originating
    /// agent for direct softphone outbound INVITEs (UAS path; the RWI
    /// originate path seeds its own meta in `rwi/processor.rs`).
    ///
    /// Resolution prefers the **authenticated** user (proxy auth validated the
    /// INVITE's `X-Auth-Token` → `cookie.get_user()`; survives hotline-style
    /// From overrides), then the From user part, then the Contact user part
    /// (non-JWT deployments). Registry-confirmed only — every candidate must
    /// resolve to a registered agent before anything is attributed.
    ///
    /// Guards keep the previous behaviour for every non-agent-dial path:
    /// outbound direction only (inbound trunk/customer calls unaffected) and
    /// non-application flow (`cc_app_routed` rationale — a caller that merely
    /// happens to be a registered agent must not claim a self-service IVR/
    /// queue session). A2A dials seed `CallMeta` but skip the session
    /// attribution pin, leaving callee-side hook attribution intact at
    /// connect (mirrors the originate path guard in `rwi/processor.rs`).
    /// Seed the caller leg from the same resolved identity as CallMeta, so
    /// authenticated callers with an overridden From keep consistent roles.
    /// Returns `true` when the call was attributed (meta seeded) — the
    /// `agent_outbound_seeded` gate for the caller-leg early stamp and the
    /// `call_created` role: both newly role-attributed surfaces must be
    /// guaranteed a seeded `meta.agent_id` (client_ip derives from it).
    async fn seed_originating_agent_attribution(
        server: &SipServerRef,
        session: &mut SipSession,
        auth_user: &Option<String>,
        initial_request: rsipstack::sip::Request,
        original_callee: &str,
    ) -> bool {
        if !session.owns_originating_seat() {
            return false;
        }
        let (Some(registry), Some(gw)) = (&server.agent_registry, &server.rwi_gateway) else {
            return false;
        };

        let from_user = extract_sip_username(&session.context.original_caller);
        let contact_user = initial_request
            .contact_header()
            .ok()
            .and_then(|c| c.typed().ok())
            .map(|c| c.uri)
            .and_then(|u| u.user().map(str::to_string))
            .filter(|s| !s.trim().is_empty());

        let mut candidates: Vec<String> = Vec::new();
        for c in [auth_user.clone(), from_user, contact_user]
            .into_iter()
            .flatten()
        {
            let c = c.trim().to_string();
            if !c.is_empty() && !candidates.contains(&c) {
                candidates.push(c);
            }
        }
        if candidates.is_empty() {
            return false;
        }
        let dest_user = extract_sip_username(original_callee).unwrap_or_default();
        let dest_is_agent = !dest_user.is_empty() && registry.get_agent(&dest_user).await.is_some();
        if session.context.dialplan.direction == DialDirection::Internal && !dest_is_agent {
            return false;
        }

        for cand in candidates {
            let Some(agent) = registry.get_agent(&cand).await else {
                continue;
            };
            if let Some(meta) = gw.read().meta_store.get_sync(&session.context.session_id) {
                let mut meta = meta;
                meta.agent_id = Some(cand.clone());
                meta.agent_name = Some(agent.display_name.clone());
                gw.read()
                    .meta_store
                    .insert(session.context.session_id.clone(), meta);
            }
            // Pin the session attribution so the CC hook's priority-1 read
            // (`agent_attribution()`) drives ringing/connect attribution —
            // this repairs hotline-overridden-From dials that used to lose
            // busy marking / CDR agent. A2A dials (callee also a registered
            // agent) stay unpinned: the hook attributes them to the callee.
            if !dest_is_agent {
                session.extensions.set_agent_attribution(&cand);
                // Keep the producing state, before downstream responses or queued events.
                session.extensions.write().insert(
                    crate::proxy::proxy_call::session_hooks::OriginatingAgentSnapshot(agent),
                );
            }
            session.set_caller_agent_identity(cand.clone());
            debug!(
                session_id = %session.context.session_id,
                agent_id = %cand,
                "INVITE attributed to originating agent"
            );
            return true;
        }
        false
    }

    pub async fn serve(
        server: SipServerRef,
        context: CallContext,
        tx: &mut rsipstack::transaction::transaction::Transaction,
        cancel_token: CancellationToken,
        call_record_sender: Option<CallRecordSender>,
    ) -> Result<()> {
        use tracing::Instrument;
        // The session's correlation span: `spanid` binds to the session id,
        // `traceid` is recorded once the logical root is confirmed. Child
        // tasks inherit it through the spawn helpers. Lifetime = this
        // future, so the span data is freed when the session ends — no
        // global registry.
        let span = tracing::info_span!(
            target: "call",
            "call_leg",
            traceid = tracing::field::Empty,
            spanid = %context.session_id
        );
        Self::serve_inner(server, context, tx, cancel_token, call_record_sender)
            .instrument(span)
            .await
    }

    /// Total time a leg creation may spend fetching a dispatch object that
    /// could not ride the INVITE. A LAN round trip is milliseconds; the bound
    /// only matters when the dispatching node's HTTP endpoint is down while
    /// its SIP is not.
    const DISPATCH_USER_DATA_PULL_BUDGET: Duration = Duration::from_secs(1);

    /// The object a dispatch INVITE carried by name: the resolved
    /// `user_data` of session `source`, read from the node hosting it — the
    /// same owner-routed `userdata get` that `call.get_userdata` uses. `None`
    /// when the owner does not answer within
    /// [`Self::DISPATCH_USER_DATA_PULL_BUDGET`] or answers without an object;
    /// the caller then keeps the plain nearest-object order, exactly as if
    /// nothing had been carried.
    async fn fetch_dispatch_user_data(
        server: &SipServerRef,
        source: &str,
    ) -> Option<serde_json::Map<String, serde_json::Value>> {
        let self_node_id = server
            .cluster_self_addr
            .as_ref()
            .map(|addr| addr.to_string());
        let ami_path = server
            .proxy_config
            .load()
            .ami_path
            .clone()
            .unwrap_or_else(|| crate::config::DEFAULT_AMI_PATH.to_string());
        let fetched = tokio::time::timeout(
            Self::DISPATCH_USER_DATA_PULL_BUDGET,
            crate::proxy::cluster_forward::routed_op_on_owner(
                &server.session_registry,
                &server.cluster_peers,
                self_node_id.as_deref(),
                &ami_path,
                &server.http_client,
                source,
                &crate::proxy::cluster_forward::UserdataOp::Get,
            ),
        )
        .await;
        let data = match fetched {
            Ok(crate::proxy::cluster_forward::OwnerOpOutcome::Applied(status, body))
                if status == reqwest::StatusCode::OK =>
            {
                body.get("data")
                    .and_then(|data| data.as_object())
                    // The pull is stamped only for an object too large for the
                    // INVITE, never for an empty one, so an empty answer is
                    // never the dispatched object. It comes from a node still
                    // running a terminal without the liveness guard, or from
                    // a clear that landed after the INVITE. Either way it is
                    // a miss for this leg, never a clear.
                    .filter(|data| !data.is_empty())
                    .cloned()
            }
            _ => None,
        };
        if data.is_none() {
            metrics::counter!(
                "rwi_dispatch_user_data_carry_fallback_total",
                "reason" => "pull_failed"
            )
            .increment(1);
            warn!(
                source,
                "dispatch user_data could not be fetched from its owner — the leg keeps the nearest-object order"
            );
        }
        data
    }

    async fn serve_inner(
        server: SipServerRef,
        context: CallContext,
        tx: &mut rsipstack::transaction::transaction::Transaction,
        cancel_token: CancellationToken,
        call_record_sender: Option<CallRecordSender>,
    ) -> Result<()> {
        let session_id = context.session_id.clone();
        info!(session_id = %session_id, "Starting unified SIP session");

        // Save commonly-needed fields before consuming context
        let original_caller = context.original_caller.clone();
        let original_callee = context.original_callee.clone();
        // Authenticated caller identity (proxy auth validated the INVITE's
        // `X-Auth-Token` and stamped the cookie; non-JWT deployments carry a
        // From-derived fallback here). Consumed by the originating-agent
        // attribution seed below.
        let auth_user = context
            .cookie
            .get_user()
            .map(|u| u.username)
            .filter(|s| !s.trim().is_empty());
        let max_ring_time = Self::effective_ring_timeout(&context.dialplan, &server);

        let local_contact = context
            .dialplan
            .extensions
            .get::<crate::proxy::call::ConferenceFocusContext>()
            .and_then(|focus| rsipstack::sip::Uri::try_from(focus.uri.as_str()).ok())
            .or_else(|| server.contact_uri_for_transaction(tx))
            .or_else(|| server.default_contact_uri());

        let (state_tx, state_rx) = mpsc::unbounded_channel();

        let server_dialog = server
            .dialog_layer
            .get_or_create_server_invite(tx, state_tx, None, local_contact.clone())
            .map_err(|e| anyhow!("Failed to create server dialog: {}", e))?;

        let use_media_proxy = Self::check_media_proxy(&context, &context.dialplan.media.proxy_mode);

        let (mut session, handle, cmd_rx) = SipSession::new(
            server.clone(),
            cancel_token.clone(),
            call_record_sender,
            context,
            server_dialog.clone(),
            use_media_proxy,
        );

        let dialog_guard = ServerDialogGuard::new(server.dialog_layer.clone(), server_dialog.id());
        if let Some(ref gateway) = server.rwi_gateway
            && let Some(data) = session
                .context
                .dialplan
                .extensions
                .get::<crate::call::InitialUserData>()
        {
            let mut gateway = gateway.write();
            if let Err(error) = gateway.initialize_user_data(&session_id, data.0.clone()) {
                gateway.call_finished(&session_id);
                return Err(anyhow!("Failed to initialize call user data: {error}"));
            }
        }

        // Cross-node dispatch carry: the dispatching node freezes its resolved
        // user_data into the INVITE — install it as this leg's own data
        // BEFORE any callback, so the first ringing/answered already carry the
        // current queue access's business data. Cluster user_data replication
        // is fire-and-forget and can land after them (production 2026-12-11:
        // callbacks with an EMPTY kz_GVPID). Only cluster-peer sources are
        // trusted to carry it; the header is stamped only for agent-facing
        // peer dispatches, and an installed own entry also pins the leg
        // against later rewrites of the routing session (attempt-scoped
        // attribution). An object too large for the INVITE arrives by name
        // and is fetched from its owner here — still before any callback.
        //
        // Not for an adopted CONSULT leg (a dispatching node that does not
        // split its consult dial — the mixed-version shape): it shares the
        // main call's key, so the object would be installed under the main
        // call's key here, and a later write or the leg's teardown on this
        // node would reach the main call's object there (vendor review
        // 2026-12-16). An adopted AGENT leg (a queue dispatch) KEEPS the
        // install — the carry is what keeps its user_data reads race-free
        // (production 2026-12-11, empty kz_GVPID), its teardown is
        // separately guarded from broadcasting, and the routing session
        // stays the data owner (its writes replicate over the installed
        // copy). Such a leg without an install keeps the replicated copies.
        let shares_root_key = session.meta.child_leg_role.as_deref() == Some("consult")
            && session.meta.root_session_id.as_deref() == Some(session_id.as_str());
        if shares_root_key {
            warn!(
                session_id = %session_id,
                root = ?session.meta.root_session_id,
                "dispatch user_data not installed: an adopted consult leg shares the main call's session id"
            );
        }
        if !shares_root_key
            && let Some(ref gateway) = server.rwi_gateway
            && SipSession::from_cluster_peer(&server, &session.context.cookie)
        {
            // Owned copies only: nothing may borrow the request across the fetch.
            let (inline, pull_from) = {
                let initial = server_dialog.initial_request();
                let dispatch_header = |name: &str| {
                    initial
                        .headers
                        .iter()
                        .find(|header| header.name().eq_ignore_ascii_case(name))
                };
                let inline = dispatch_header(crate::call::session_id::DISPATCH_USER_DATA_HEADER)
                    .and_then(|header| {
                        crate::call::session_id::carried_dispatch_user_data(header.value())
                    });
                let pull_from = dispatch_header(
                    crate::call::session_id::DISPATCH_USER_DATA_PULL_HEADER,
                )
                .map(|header| header.value().trim().to_string())
                .filter(|source| !source.is_empty());
                (inline, pull_from)
            };
            let carried = match inline {
                Some(carried) => Some(carried),
                None => match pull_from {
                    Some(source) => Self::fetch_dispatch_user_data(&server, &source).await,
                    None => None,
                },
            };
            if let Some(carried) = carried {
                gateway
                    .write()
                    .apply_remote_user_data(&session_id, Some(serde_json::Value::Object(carried)));
            }
        }

        session.reporter = Some(CallReporter {
            server: server.clone(),
            context: session.context.clone(),
            call_record_sender: session.call_record_sender.clone(),
        });

        // Mark the moment this leg joined its logical call (the
        // leg-establishment record point). Root-less sessions are their own
        // root and stay silent.
        if let Some(root) = session.meta.root_session_id.as_ref()
            && *root != session_id
        {
            info!(
                target: "call.leg",
                event = "leg_bind",
                session_id = %session_id,
                root = %root,
                "call leg bound to its logical call"
            );
        }

        if use_media_proxy {
            let offer_sdp =
                String::from_utf8_lossy(server_dialog.initial_request().body()).to_string();
            session.media.caller_offer = Some(offer_sdp.clone());
            // Preserve the caller's raw original offer for hold/unhold
            // re-INVITE SDP (Chrome rejects PBX-rewritten re-offers).
            session.media.raw_caller_offer = Some(offer_sdp);
        }

        let (callee_state_tx, callee_state_rx) = mpsc::unbounded_channel();
        session.callee_event_tx = Some(callee_state_tx);

        // Attribute the call to the originating agent (direct softphone
        // INVITE) before any RWI event fans out — same goal as the RWI
        // originate path seeding `CallMeta.agent_id` in `rwi/processor.rs`
        // (the CC hook only publishes agent context at ringing, too late for
        // `call_created`).
        let agent_outbound_seeded = Self::seed_originating_agent_attribution(
            &server,
            &mut session,
            &auth_user,
            server_dialog.initial_request(),
            &original_callee,
        )
        .await;
        // Agent-initiated outbound: stamp the CALLER leg's agent identity
        // before any RWI event fans out. A failed dial (404/486/no-answer /
        // CANCEL teardown) never reaches `accept_call`, so without this the
        // failure teardown carries no `leg_role: "agent"` — the prd contract
        // requires the agent dialog's full call_* stream to be attributed.
        // Gated on the seed: every newly role-attributed event is then
        // guaranteed a seeded `meta.agent_id` (client_ip derives from it);
        // app flows (queue/IVR) keep their hook-time attribution. Idempotent
        // with the `accept_call` stamp (success-path behavior unchanged).
        if agent_outbound_seeded {
            session.stamp_caller_agent_identity().await;
        }

        server
            .active_call_registry
            .register_handle(session_id.clone(), handle.clone());

        server
            .active_call_registry
            .register_dialog_identity(&server_dialog.id(), handle.clone());

        session.initialize_agent_consultation().await;

        // Publish this session's owning node in the cluster session registry
        // (no-op backend in single-node mode).
        session.register_in_session_registry().await;

        // Emit CallCreated event via RWI gateway if configured. The `direction`
        // field is injected by CallMetaStore enrichment (meta was inserted
        // above, before this event is dispatched).
        let incoming_sip_headers =
            Self::routed_sip_headers(&session.context, &server_dialog.initial_request());
        // The RWI app announces the call when it is ready, in its route context.
        // Child-leg sessions (a cluster peer dispatched a queue agent /
        // consult / transfer leg to this node) stay silent: the dispatching
        // node already announced this logical call — emitting a second
        // `call_created` would make the leg look like a new call.
        if let Some(ref gw) = server.rwi_gateway
            && session.meta.child_leg_role.is_none()
            && !matches!(&session.context.dialplan.flow,
                crate::call::DialplanFlow::Application { app_name, .. } if app_name == "rwi")
        {
            let ev = crate::rwi::CallCreated {
                leg_id: Some("caller".to_string()),
                // Agent-initiated outbound: the caller leg IS the agent
                // dialog — the early stamp resolved its role and
                // `meta.agent_id` is already seeded (client_ip derives from
                // it), so created aligns with the answered/teardown
                // attribution on the same leg. Every other shape keeps the
                // positional "caller".
                leg_role: if agent_outbound_seeded {
                    session
                        .leg_role_of("caller")
                        .or_else(|| Some("caller".to_string()))
                } else {
                    Some("caller".to_string())
                },
                call_id: session_id.clone(),
                context: "default".into(),
                caller: original_caller,
                callee: original_callee,
                trunk: None,
                sip_headers: incoming_sip_headers,
                caller_name: None,
                callee_name: None,
                called_phone: None,
                app_id: None,
                routing_target: None,
                uuid: None,
                routing_path: None,
            };
            let gw = gw.clone();
            crate::utils::spawn(async move {
                let g = gw.read();
                // Incoming calls have no RWI owner yet. Notify subscribers so
                // a client can discover the call and explicitly attach to it.
                g.fan_out(&ev.context, &ev);
            });
        }

        let mut server_dialog_clone = server_dialog.clone();

        let setup_flow = tx
            .connection
            .as_ref()
            .filter(|conn| matches!(conn.get_addr().r#type, Some(Transport::Ws | Transport::Wss)))
            .and_then(|conn| conn.cancel_token());
        let setup_dialog = server_dialog.clone();
        let setup_cancel = cancel_token.clone();
        let setup_session_id = session_id.clone();
        crate::utils::spawn(async move {
            let processing = session.process(state_rx, callee_state_rx, cmd_rx, dialog_guard);
            tokio::pin!(processing);
            tokio::select! {
                result = &mut processing => result,
                _ = async move {
                    match setup_flow {
                        Some(flow) => flow.cancelled_owned().await,
                        None => futures::future::pending::<()>().await,
                    }
                } => {
                    // REGISTER cannot move a pending INVITE's responses to a new
                    // flow. Only an ACK-confirmed dialog may outlive its original WS.
                    if !setup_dialog.state().is_confirmed() {
                        info!(session_id = %setup_session_id, "WebSocket disconnected before caller ACK, cancelling call setup");
                        setup_cancel.cancel();
                    }
                    processing.await
                }
            }
        });

        // Backstop for the whole setup phase: ring timeout + 15s slack so the
        // session's own ring-timeout rejection (with no-answer tone) can fire
        // first. When no ring timeout is configured this backstop is disabled
        // (the call rings until answered or cancelled). No clamp is applied —
        // the configured value is honored verbatim.
        let max_setup_duration: Option<std::time::Duration> =
            max_ring_time.map(|d| d + Duration::from_secs(15));
        let mut timeout: futures::future::BoxFuture<'static, ()> = match max_setup_duration {
            Some(d) => tokio::time::sleep(d).boxed(),
            None => futures::future::pending().boxed(),
        };
        let mut session_cancelled = false;

        loop {
            tokio::select! {
                r = server_dialog_clone.handle(tx) => {
                    debug!(session_id = %session_id, "Server dialog handle returned");
                    if let Err(ref e) = r {
                        warn!(session_id = %session_id, error = %e, "Server dialog handle returned error");
                        cancel_token.cancel();
                    } else if server_dialog_clone.state().is_terminated() {
                        cancel_token.cancel();
                    }
                    break;
                }
                _ = cancel_token.cancelled(), if !session_cancelled => {
                    debug!(session_id = %session_id, "Call cancelled via token");
                    if matches!(
                        server_dialog_clone.state(),
                        DialogState::Terminated(_, TerminatedReason::UasDecline)
                    ) {
                        session_cancelled = true;
                        timeout = tokio::time::sleep(Self::CALLER_REJECTION_ACK_TIMEOUT).boxed();
                        continue;
                    }
                    if !server_dialog_clone.state().is_terminated() {
                        if let Err(e) = tx.reply(rsipstack::sip::StatusCode::RequestTerminated).await {
                            warn!(session_id = %session_id, error = %e, "Failed to reply 487 on cancel");
                        }
                    }
                    break;
                }
                _ = &mut timeout => {
                    warn!(session_id = %session_id, "Call setup timed out");
                    cancel_token.cancel();
                    if !server_dialog_clone.state().is_terminated() {
                        if let Err(e) = tx.reply(rsipstack::sip::StatusCode::RequestTerminated).await {
                            warn!(session_id = %session_id, error = %e, "Failed to reply 487 on setup timeout");
                        }
                    }
                    break;
                }
            }
        }

        Ok(())
    }

    pub(crate) fn check_media_proxy(context: &CallContext, mode: &MediaProxyMode) -> bool {
        if context.dialplan.recording.enabled {
            return true;
        }

        let app_or_queue_flow = matches!(
            context.dialplan.flow,
            crate::call::DialplanFlow::Application { .. } | crate::call::DialplanFlow::Queue { .. }
        );

        match mode {
            MediaProxyMode::All => true,
            // In Auto/NAT mode, keep media anchored for app/queue flows because
            // they require playback/injection capabilities.
            MediaProxyMode::Auto | MediaProxyMode::Nat => app_or_queue_flow,
            MediaProxyMode::None => false,
            _ => false,
        }
    }

    /// This node's identity for home-proxy self detection — must match the
    /// address the registrar stamps as `home_proxy` (see `route_via_home_proxy`).
    fn self_ident_addr(&self) -> Option<SipAddr> {
        self.server.cluster_self_addr.clone().or_else(|| {
            self.server
                .default_contact_uri()
                .and_then(|uri| SipAddr::try_from(uri).ok())
        })
    }

    /// Decide whether the callee leg must be routed to the registration's home
    /// node (`true`) or delivered locally (`false`).
    ///
    /// Delegates to [`Location::routes_via_remote_home_proxy`] — the shared
    /// criterion also used by the queue's agent-locality checker.
    fn route_via_home_proxy(
        target: &Location,
        cluster_enabled: bool,
        self_ident: Option<&SipAddr>,
    ) -> bool {
        target.routes_via_remote_home_proxy(cluster_enabled, self_ident)
    }

    fn resolve_outbound_callee_uri(
        target: &Location,
        route_via_home_proxy: bool,
    ) -> rsipstack::sip::Uri {
        if route_via_home_proxy && let Some(registered_aor) = target.registered_aor.as_ref() {
            let mut uri = registered_aor.clone();
            if let Some(home_proxy) = target.home_proxy.as_ref() {
                uri.host_with_port = home_proxy.addr.clone();
                // The cluster hop uses the home proxy's transport, not the
                // endpoint transport carried by the registered AoR.
                uri.params
                    .retain(|param| !matches!(param, rsipstack::sip::Param::Transport(_)));
                if let Some(transport) = home_proxy.r#type {
                    uri.params.push(rsipstack::sip::Param::Transport(transport));
                }
            }
            return uri;
        }

        target.aor.clone()
    }

    /// True when media bypasses the local bridge entirely (pure B2BUA
    /// passthrough at the signaling layer).
    pub(super) fn bypasses_local_media(&self) -> bool {
        self.media_profile.path == MediaPathMode::Bypass
            && self.media_leg(&LegId::from("caller")).is_none()
    }

    /// Resolve the RTP inactivity timeout (dialplan override → proxy config).
    /// A proxy-level value of `0` explicitly disables the timeout.
    fn rtp_timeout_config(&self) -> Option<Duration> {
        self.context.dialplan.rtp_timeout.or_else(|| {
            self.server
                .proxy_config
                .load()
                .rtp_timeout
                .filter(|secs| *secs > 0)
                .map(Duration::from_secs)
        })
    }

    /// Arm the RTP inactivity timeout on both legs after a call is answered.
    /// If no RTP arrives on either leg within the configured window, send a
    /// Hangup command so the session tears down with `rtpTimeout` reason.
    fn arm_bridged_rtp_timeouts(
        mb: &crate::media::media_bridge::MediaBridge,
        rtp_timeout: Option<Duration>,
        cmd_tx: Option<mpsc::Sender<CallCommand>>,
        session_id: &str,
    ) {
        let Some(timeout) = rtp_timeout else {
            return;
        };
        for side in [
            crate::media::media_bridge::LegSide::A,
            crate::media::media_bridge::LegSide::B,
        ] {
            let Some(rx) = mb.arm_rtp_timeout(side, timeout) else {
                continue;
            };
            let cmd_tx = cmd_tx.clone();
            let sid = session_id.to_string();
            let rtp_side = match side {
                crate::media::media_bridge::LegSide::A => {
                    crate::call::domain::RtpTimeoutSide::Caller
                }
                crate::media::media_bridge::LegSide::B => {
                    crate::call::domain::RtpTimeoutSide::Callee
                }
            };
            crate::utils::spawn(async move {
                if rx.await.is_ok() {
                    warn!(session_id = %sid, leg_side = ?side, "RTP inactivity timeout fired");
                    if let Some(tx) = cmd_tx {
                        let _ = tx.try_send(CallCommand::Hangup(
                            crate::call::domain::HangupCommand::all(None, None)
                                .with_rtp_timeout_side(rtp_side),
                        ));
                    }
                }
            });
        }
    }

    /// Spawn a monitor for fast-path relay arming failure. When the relay
    /// cannot be armed (e.g. a WebRTC leg's DTLS/SRTP transport never becomes
    /// ready), the bridge latch flips and the monitor sends
    /// `CallCommand::RelayArmFailure` so the session re-bridges in transcode
    /// mode instead of going silently dead.
    fn arm_relay_arm_failure_monitor(
        mb: &crate::media::media_bridge::MediaBridge,
        cmd_tx: Option<mpsc::Sender<CallCommand>>,
        session_id: &str,
    ) {
        let mut rx = mb.relay_arm_failed_rx();
        let cmd_tx = cmd_tx.clone();
        let sid = session_id.to_string();
        crate::utils::spawn(async move {
            loop {
                if *rx.borrow_and_update() {
                    break;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
            warn!(session_id = %sid, "fast-path relay arming failed");
            if let Some(tx) = cmd_tx {
                let _ = tx.try_send(CallCommand::RelayArmFailure);
            }
        });
    }

    /// Monitor the bridge's media-health snapshots: append a bounded number
    /// of `media_health` trace entries (periodic + at first stall) and fire
    /// `proxy.media_stalled` (CDR error chip + RWI `call_error`) once per
    /// leg that keeps receiving zero inbound RTP while the route is active —
    /// the mid-call signal for firewall / mis-advertised-address black holes.
    pub(crate) fn arm_media_health_monitor(
        mb: &crate::media::media_bridge::MediaBridge,
        cmd_tx: Option<mpsc::Sender<CallCommand>>,
        session_id: &str,
        stall_detect_secs: Option<u64>,
        trace_interval_secs: Option<u64>,
    ) {
        match stall_detect_secs {
            // `0` disables stall detection: route age can never reach
            // `Duration::MAX`, so no leg is ever flagged stalled.
            Some(0) => mb.set_stall_detect(std::time::Duration::MAX),
            Some(secs) => {
                mb.set_stall_detect(std::time::Duration::from_secs(secs));
            }
            None => {} // bridge default (15s)
        }
        let mut rx = mb.health_rx();
        let sid = session_id.to_string();
        let reported: Arc<parking_lot::Mutex<std::collections::HashSet<String>>> =
            Arc::new(parking_lot::Mutex::new(std::collections::HashSet::new()));
        // Periodic snapshots: 5s sampler tick, publish every
        // `trace_interval_secs`, bounded to 20 entries per call so long
        // calls cannot bloat the CDR metadata.
        let every_ticks = match trace_interval_secs.unwrap_or(30) {
            0 => 0,
            secs => (secs as usize / 5).max(1),
        };
        let tick: Arc<std::sync::atomic::AtomicUsize> = Arc::default();
        let periodic_emitted: Arc<std::sync::atomic::AtomicUsize> = Arc::default();
        const MAX_PERIODIC_TRACE_EVENTS: usize = 20;
        crate::utils::spawn(async move {
            loop {
                match rx.changed().await {
                    Ok(()) => {}
                    Err(_) => return, // bridge dropped — session is over
                }
                let Some(snapshot) = rx.borrow_and_update().clone() else {
                    continue;
                };
                let n = tick.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if every_ticks > 0
                    && n % every_ticks == 0
                    && periodic_emitted.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        < MAX_PERIODIC_TRACE_EVENTS
                {
                    if let Ok(detail) = serde_json::to_value(snapshot.as_ref()) {
                        if let Some(tx) = &cmd_tx {
                            let _ = tx.try_send(CallCommand::Trace {
                                event: crate::call_errors::TraceEvent::new(
                                    crate::call_errors::TraceKind::MediaHealth,
                                    format!("media health @ {:.0}s", snapshot.route_age_secs),
                                )
                                .detail(detail),
                            });
                        }
                    }
                }
                for side in snapshot.stalled_sides() {
                    if !reported.lock().insert(side.to_string()) {
                        continue; // once per leg per call
                    }
                    let detail = serde_json::to_value(snapshot.as_ref()).ok();
                    warn!(
                        session_id = %sid,
                        leg = side,
                        route_age_s = format!("{:.0}", snapshot.route_age_secs),
                        "media stalled: no inbound RTP on connected leg"
                    );
                    if let Some(tx) = &cmd_tx {
                        let _ = tx.try_send(CallCommand::ReportCallError {
                            stage: "proxy".to_string(),
                            app: "proxy".to_string(),
                            code: "proxy.media_stalled".to_string(),
                            severity: crate::call_errors::ErrSeverity::Warn,
                            message: format!("no inbound media on {side} leg"),
                            sip_status: None,
                            detail,
                        });
                    }
                }
            }
        });
    }

    /// Reconcile the RTP-inactivity watchdog suppression against the current
    /// session state: apps keep the watchdog active (a caller dropping media
    /// without a BYE must still be detected); only a blind transfer in
    /// progress suppresses it. Hold is handled separately via
    /// `pause_rtp_timeout` on the held leg.
    pub(crate) fn sync_rtp_timeout_pause(&self) {
        let waiting_for_peer = self.bridge.active
            && self.bridge.legs.iter().any(|id| {
                self.legs.get(id).is_some_and(|leg| {
                    leg.source_leg.is_some()
                        && matches!(leg.state, LegState::Initializing | LegState::Ringing)
                })
            });
        for id in self.legs.keys() {
            if let Some(peer) = self.media_leg(id) {
                let detached = self
                    .conference
                    .as_ref()
                    .is_some_and(|member| &member.leg_id != id);
                peer.set_app_paused(self.meta.transfer_in_progress || waiting_for_peer || detached);
            }
        }
    }

    /// Fast-path relay arming failed (e.g. a WebRTC leg's DTLS/SRTP transport
    /// never became ready). Fall back to transcoding so the call keeps media.
    async fn handle_relay_arm_failure(&mut self) -> Result<()> {
        let Some(mb) = self.media.bridge.as_mut() else {
            return Ok(());
        };
        mb.force_transcode().await
    }

    /// Human-readable label for the leg that stopped sending RTP: the session
    /// leg's display name + endpoint when available, falling back to the
    /// routing metadata (routed / connected URI), and finally to the running
    /// app name (IVR / voicemail / queue) for app-driven calls.
    fn rtp_timeout_leg_label(&self, side: crate::call::domain::RtpTimeoutSide) -> String {
        let leg_key = match side {
            crate::call::domain::RtpTimeoutSide::Caller => "caller",
            crate::call::domain::RtpTimeoutSide::Callee => "callee",
        };
        let leg = self.legs.get(&LegId::from(leg_key));
        let endpoint = leg.and_then(|l| l.endpoint.clone());
        let (name, endpoint) = match side {
            crate::call::domain::RtpTimeoutSide::Caller => {
                let name = self.meta.routed_caller.clone();
                let endpoint = endpoint
                    .or_else(|| self.meta.routed_caller.clone())
                    .or_else(|| Some(self.context.original_caller.clone()));
                (name, endpoint)
            }
            crate::call::domain::RtpTimeoutSide::Callee => {
                let name = self
                    .meta
                    .routed_callee
                    .clone()
                    .or_else(|| self.meta.connected_callee.clone());
                let endpoint = endpoint
                    .or_else(|| self.meta.connected_callee.clone())
                    .or_else(|| self.meta.routed_callee.clone());
                (name, endpoint)
            }
        };
        match (name, endpoint) {
            (Some(n), Some(e)) => format!("{} <{}>", n, e),
            (Some(n), None) => n,
            (None, Some(e)) => e,
            (None, None) => self
                .meta
                .app_name
                .clone()
                .map(|a| format!("app:{}", a))
                .unwrap_or_else(|| "unknown".to_string()),
        }
    }
    /// Adapter that makes an optional caller-dialog receiver behave like a
    /// real one in `run_main_loop`. When `None` (UAC mode) it parks forever so
    /// the corresponding `select!` arm never fires.
    async fn recv_opt_state(
        rx: &mut Option<mpsc::UnboundedReceiver<DialogState>>,
    ) -> Option<DialogState> {
        match rx {
            Some(r) => r.recv().await,
            None => std::future::pending::<Option<DialogState>>().await,
        }
    }

    pub(crate) async fn recv_recorder_finished(
        recording: &mut crate::media::media_recorder::RecordingSession,
    ) -> Option<crate::media::media_recorder::RecordingCompletion> {
        let result = recording.recv_recorder_finished().await;
        match result {
            Some(result) => Some(result),
            None => std::future::pending().await,
        }
    }

    /// Unified event loop shared by [`process`] (UAS) and [`process_uac`] (UAC).
    ///
    /// Drives hangup drain, cancellation, caller/callee dialog-state events,
    /// command dispatch, session-timer refresh, and max-call-duration. Exits
    /// when cancelled, all hangups drained, and all dialogs terminated.
    async fn run_main_loop(
        &mut self,
        mut state_rx: Option<mpsc::UnboundedReceiver<DialogState>>,
        mut callee_state_rx: mpsc::UnboundedReceiver<DialogState>,
        mut cmd_rx: mpsc::Receiver<CallCommand>,
    ) -> Result<()> {
        let hangup_futures = FuturesUnordered::new();
        let timeout = futures::future::pending::<()>().boxed();
        let mut cancelled = false;
        tokio::pin!(hangup_futures);
        tokio::pin!(timeout);

        let max_duration_sleep = {
            // Fallback of last resort: a dialplan without `max_call_duration`
            // must still have a hard ceiling, otherwise a call that loses both
            // its RTP watchdog (un-bridged media) and its peers can hang
            // forever. Dialplans normally carry 1h from `Dialplan::default`.
            const FALLBACK_MAX_CALL_DURATION: std::time::Duration =
                std::time::Duration::from_secs(3600);
            let max_dur = self
                .context
                .dialplan
                .max_call_duration
                .unwrap_or(FALLBACK_MAX_CALL_DURATION);
            debug!(session_id = %self.context.session_id, ?max_dur, "Max call duration timer armed");
            tokio::time::sleep(max_dur).boxed()
        };
        tokio::pin!(max_duration_sleep);

        // Event-loop heartbeat for the CC stuck-binding watchdog.
        let mut heartbeat_tick = tokio::time::interval(std::time::Duration::from_secs(10));
        heartbeat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            self.server
                .active_call_registry
                .touch_heartbeat(&self.context.session_id);
            for dialog_id in self.pending_hangup.drain() {
                let (transfer_dialog, headers) = self.blind_release_byes.remove(&dialog_id).unzip();
                let dialog = transfer_dialog
                    .or_else(|| {
                        self.server.dialog_layer.get_dialog(&dialog_id)
                            .filter(|dialog| !dialog.state().is_terminated())
                    })
                    .or_else(|| {
                        // Ids recorded from the peer's perspective (transfer
                        // metadata, cross-session events) don't exact-match
                        // the locally tracked key — retry every local dialog
                        // on the same Call-ID.
                        //
                        // Sibling-leg guard: the `-r{n}` Call-ID scheme gives
                        // every later leg of the logical call the same root
                        // prefix, so an alias lookup must never BYE a dialog
                        // that belongs to one of THIS session's tracked legs
                        // (the transfer target died mid-setup exactly this
                        // way — production 2026-11-14 cross-node blind
                        // transfer). Only dialogs untracked by any leg
                        // qualify as aliases.
                        //
                        // Pending customer transfer: the target dial's dialog
                        // is in flight — its Call-ID shares this root and it
                        // is NOT yet tracked in the legs map (the dialog slot
                        // fills at answer), so the prefix alias would match
                        // and CANCEL the ringing transfer dial (production
                        // 2026-11-15: 发起即释放 released the transferor, a
                        // second drain round's alias killed the target dial,
                        // 487 before the answer; the ACW queue_e2e case).
                        if self.pending_customer_transfer_release.is_some() {
                            return None;
                        }
                        let prefix = format!("{}-", dialog_id.call_id);
                        let tracked: Vec<String> = self
                            .legs
                            .values()
                            .filter_map(|leg| self.legs.get_dialog(&leg.id).map(|d| d.id().to_string()))
                            .collect();
                        self.server
                            .dialog_layer
                            .all_dialog_ids()
                            .into_iter()
                            .filter(|key| key.starts_with(&prefix))
                            .find(|key| !tracked.contains(key))
                            .and_then(|key| {
                                self.server
                                    .dialog_layer
                                    .get_dialog_with(&key)
                                    .filter(|dialog| !dialog.state().is_terminated())
                            })
                    });
                if let Some(dialog) = dialog.filter(|dialog| !dialog.state().is_terminated()) {
                    hangup_futures.push(async move {
                        let res = dialog.hangup_with_headers(headers).await;
                        (dialog_id, res)
                    });
                }
            }

            if cancelled
                && hangup_futures.is_empty()
                && self.pending_hangup.is_empty()
                && self
                    .caller_dialog
                    .as_ref()
                    .is_none_or(|d| d.state().is_terminated())
                && self.callee_dialogs.is_empty()
            {
                break;
            }

            let transfer_deadline = self.meta.pending_transfer.as_ref()
                .and_then(|pending| pending.deadline);
            let relayed_refer_deadline = self
                .pending_relayed_refer
                .as_ref()
                .map(|refer| refer.deadline);
            tokio::select! {
                _ = async {
                    if let Some(deadline) = relayed_refer_deadline {
                        tokio::time::sleep_until(deadline).await;
                    }
                }, if relayed_refer_deadline.is_some() && !cancelled => {
                    if let Some(pending) = self.pending_relayed_refer.take() {
                        warn!(
                            session_id = %self.id,
                            call_id = %pending.source_dialog.call_id,
                            transferee_call_id = %pending.transferee_dialog.call_id,
                            leg = "transferor",
                            direction = "pbx_to_transferor",
                            "Relayed attended REFER timed out"
                        );
                        self.finish_attended_refer(&pending.source_dialog, &pending.refer_to, 408).await;
                    }
                }
                _ = async {
                    if let Some(deadline) = transfer_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        futures::future::pending::<()>().await;
                    }
                }, if transfer_deadline.is_some() => {
                    if let Some(pending) = self.meta.pending_transfer.as_mut() {
                        pending.deadline = None;
                        pending.outcome = crate::call::domain::TransferOutcome::MaxDuration;
                    }
                    // End only the transfer target; its normal teardown returns the result to the waiting app.
                    if let Some(dialog_id) = self.meta.connected_callee_dialog_id.clone() {
                        self.pending_hangup.insert(dialog_id);
                    }
                }
                res = hangup_futures.next(), if !hangup_futures.is_empty() => {
                    if let Some((dialog_id, result)) = res {
                        tracing::info!(session_id = %self.id, dialog_id = ?result.as_ref().map(|_| &dialog_id).ok(), "Hangup completed");
                        // Remove the dialog from callee_dialogs immediately so the
                        // break condition can be satisfied without waiting for a
                        // callee_state_rx Terminated event (which may arrive late or
                        // never in some race conditions).
                        if result.is_ok() {
                            self.callee_dialogs.remove(&dialog_id);
                        } else if self.meta.pending_transfer.as_ref().is_some_and(|pending| {
                            pending.outcome == crate::call::domain::TransferOutcome::MaxDuration
                        }) && self.meta.connected_callee_dialog_id.as_ref() == Some(&dialog_id) {
                            // The segment deadline is terminal locally even when BYE cannot be sent.
                            // Reuse normal target teardown so media, ownership and the waiting app agree.
                            if let Err(error) = self.handle_callee_state(DialogState::Terminated(
                                dialog_id.clone(), TerminatedReason::Timeout,
                            )).await {
                                warn!(session_id = %self.id, leg_id = "callee", %dialog_id, %error,
                                    "Timed transfer target teardown failed");
                            }
                        }
                    }
                }
                _ = self.cancel_token.cancelled(), if !cancelled => {
                    *timeout = tokio::time::sleep(Self::SHUTDOWN_DRAIN_TIMEOUT).boxed();
                    cancelled = true;
                }

                Some(state) = Self::recv_opt_state(&mut state_rx) => {
                    let result = match state {
                        DialogState::Refer(id, request, transaction) => {
                            self.handle_received_refer(id, request, transaction, &mut callee_state_rx).await
                        }
                        state => self.handle_dialog_state(state).await,
                    };
                    if let Err(e) = result {
                        warn!(session_id = %self.id, error = %e, "Error handling dialog state");
                    }
                }

                Some(state) = callee_state_rx.recv() => {
                    let result = match state {
                        DialogState::Refer(id, request, transaction) => {
                            self.handle_received_refer(id, request, transaction, &mut callee_state_rx).await
                        }
                        state => self.handle_callee_state(state).await,
                    };
                    if let Err(e) = result {
                        warn!(session_id = %self.id, error = %e, "Error handling callee state");
                    }
                }

                Some(cmd) = cmd_rx.recv() => {
                    let result = self
                        .execute_command(cmd, Some(&mut callee_state_rx))
                        .await;
                    if !result.success {
                        warn!(session_id = %self.id, error = ?result.message, "Command execution failed");
                    }
                }

                Some(result) = Self::recv_recorder_finished(&mut self.media.recording) => {
                    match result {
                        Ok(Some(result)) => {
                            self.publish_recording_complete(result);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            warn!(session_id = %self.id, %error, "recording task failed");
                        }
                    }
                }

                _ = &mut timeout, if cancelled => {
                    break;
                }

                Some(expired) = self.timer_queue.next(), if !cancelled && !self.timer_queue.is_empty() => {
                    let scheduled = expired.into_inner();

                    match self.next_timer_action(&scheduled) {
                        Some(TimerAction::Refresh) => {
                            let refresh_ok = match if self.caller_dialog.is_some()
                                && scheduled == self.caller_dialog_id()
                            {
                                self.send_server_session_refresh().await
                            } else {
                                self.send_callee_session_refresh(&scheduled).await
                            } {
                                Ok(()) => true,
                                Err(e) => {
                                    warn!(session_id = %self.id, dialog_id = %scheduled, error = %e, "Failed to send session refresh");
                                    false
                                }
                            };

                            if refresh_ok {
                                self.schedule_timer(scheduled);
                            } else {
                                self.schedule_expiration_timer(scheduled);
                            }
                        }
                        Some(TimerAction::Expired) => {
                            warn!(session_id = %self.id, dialog_id = %scheduled, "Session timer expired, terminating session");
                            self.meta.hangup_reason = Some(CallRecordHangupReason::Autohangup);
                            self.pending_hangup.insert(scheduled);
                        }
                        None => {}
                    }
                }

                // RTP timeout handled via MediaBridge callback → cmd channel

                _ = &mut max_duration_sleep => {
                    warn!(session_id = %self.id,
                        session_id = %self.context.session_id,
                        max_duration = ?self.context.dialplan.max_call_duration,
                        "Max call duration exceeded, terminating session"
                    );
                    self.meta.hangup_reason = Some(CallRecordHangupReason::Autohangup);
                    self.cancel_token.cancel();
                }

                // Liveness tick: keep the registry heartbeat fresh.
                _ = heartbeat_tick.tick() => {}
            }
        }

        Ok(())
    }

    pub async fn process(
        &mut self,
        state_rx: mpsc::UnboundedReceiver<DialogState>,
        mut callee_state_rx: mpsc::UnboundedReceiver<DialogState>,
        cmd_rx: mpsc::Receiver<CallCommand>,
        _dialog_guard: ServerDialogGuard,
    ) -> Result<()> {
        let _cancel_guard = self.cancel_token.clone().drop_guard();

        // Start watching before 183/setup. The same receiver is reused by the
        // established-call loop below.
        // RTP timeout is handled via MediaBridge::start_rtp_timeout
        // which fires a callback → cmd_tx → process_command(CallCommand::RtpTimeout).

        let ring_audio = self
            .context
            .dialplan
            .audio_profile
            .as_ref()
            .and_then(|p| p.ring.clone());

        let setup_cancel_token = self.cancel_token.clone();
        // Borrow-free handle to the answered latch, so the timeout arm below
        // can check it while `setup` borrows `self` mutably.
        let answered_latch = self.answered_event_emitted.clone();
        // Ring/setup timeout: how long to keep dialing before giving up on a
        // no-answer call. Configurable per call (default 60s). Firing here —
        // rather than in `serve` — keeps the caller-dialog message pump alive
        // so a configured no-answer tone can play as 183 before the rejection.
        // `None` (max_ring_time disabled) rings indefinitely.
        let ring_timeout = Self::effective_ring_timeout(&self.context.dialplan, &self.server);
        let setup_result = {
            let setup = async {
                if let Some(ref audio) = ring_audio {
                    info!(session_id = %self.id,
                        session_id = %self.context.session_id,
                        audio = %audio,
                        "Sending proactive 183 Session Progress with ringback tone"
                    );
                    if let Err(e) = self.send_early_media_tone(audio).await {
                        warn!(session_id = %self.context.session_id, error = %e, "Failed to send proactive 183");
                    }
                }

                if self.context.dialplan.is_empty() {
                    Ok(())
                } else {
                    self.execute_dialplan(&mut callee_state_rx).await
                }
            };
            tokio::pin!(setup);

            tokio::select! {
                biased;
                result = &mut setup => result,
                _ = tokio::time::sleep(
                    ring_timeout.unwrap_or(std::time::Duration::from_secs(24 * 60 * 60))
                ), if ring_timeout.is_some() => {
                    // A parallel-fork winner can answer while this future is
                    // still considered "setup" (loser teardown). If the call
                    // was already answered, the ring timeout is moot — wait
                    // for the call to run its course instead of rejecting an
                    // established call with 408.
                    if answered_latch.load(std::sync::atomic::Ordering::Relaxed) {
                        setup.await
                    } else {
                        Err(into_callee_err(
                            &StatusCode::RequestTimeout,
                            Some("Ring timeout".to_string()),
                        ))
                    }
                }
                _ = setup_cancel_token.cancelled() => Err(into_callee_err(
                    &StatusCode::RequestTerminated,
                    Some("Call cancelled during setup".to_string()),
                )),
            }
        };

        let mut setup_error = setup_result.err();

        if let Some((status_code, text, reason)) = setup_error.as_ref() {
            warn!(session_id = %self.context.session_id, ?status_code, ?text, ?reason, "Dialplan execution failed");

            let caller_cancelled = self.caller_dialog.as_ref().is_some_and(|dialog| {
                matches!(
                    dialog.state(),
                    DialogState::Terminated(_, TerminatedReason::UacCancel)
                )
            });

            if caller_cancelled {
                info!(
                    session_id = %self.context.session_id,
                    "Caller cancelled during setup; skipping rejection and failure tone"
                );
                self.meta.error_code =
                    Some(&crate::proxy::proxy_call::error_catalog::DIAL_CALLER_CANCELLED);
                self.meta.last_error = Some((
                    StatusCode::RequestTerminated,
                    Some("Caller cancelled".to_string()),
                ));
                self.meta.invite_final_status.get_or_insert(487);
                self.meta.hangup_reason = Some(CallRecordHangupReason::Canceled);
                self.cleanup().await;
                return Ok(());
            }
        }

        // Busy-wait (camp-on): on a 486 Busy from the callee, park the caller
        // with looping hold audio and re-dial the targets until one becomes
        // free or the wait budget expires.
        if !self.is_refer_replacement()
            && setup_error.as_ref()
            .is_some_and(|(code, _, _)| *code == StatusCode::BusyHere.code())
            && let Some(plan) = self.context.dialplan.busy_wait.clone()
        {
            match self.busy_wait_and_redial(plan, &mut callee_state_rx).await {
                Ok(()) => {
                    info!(
                        session_id = %self.id,
                        session_id = %self.context.session_id,
                        "busy_wait succeeded; callee became free, connecting caller"
                    );
                    self.meta.error_code = None;
                    setup_error = None;
                }
                Err(err) => {
                    // The caller may have hung up while camping on the busy
                    // target — mirror the caller-cancelled path instead of
                    // rejecting a dead dialog.
                    let caller_gone = self
                        .caller_dialog
                        .as_ref()
                        .is_none_or(|d| d.state().is_terminated());
                    if caller_gone {
                        info!(
                            session_id = %self.context.session_id,
                            "Caller gone during busy_wait; skipping rejection"
                        );
                        self.meta.error_code =
                            Some(&crate::proxy::proxy_call::error_catalog::DIAL_CALLER_CANCELLED);
                        self.meta.last_error = Some((
                            StatusCode::RequestTerminated,
                            Some("Caller cancelled".to_string()),
                        ));
                        self.meta
                            .invite_final_status
                            .get_or_insert(StatusCode::RequestTerminated.code());
                        self.meta.hangup_reason = Some(CallRecordHangupReason::Canceled);
                        self.cleanup().await;
                        return Ok(());
                    }
                    setup_error = Some(err);
                }
            }
        }

        if let Some((status_code, text, reason)) = setup_error {
            if let Err(e) = self
                .reject_with_tone(status_code, text.clone(), reason.clone())
                .await
            {
                warn!(session_id = %self.context.session_id, error = %e, "Failed to send rejection with tone");
            }
            // Store error so cleanup/CDR can report the failure reason
            self.meta.last_error =
                Some((StatusCode::Other(status_code, text.clone()), reason.clone()));
            self.meta.invite_final_status.get_or_insert(status_code);
            self.meta.hangup_reason = Some(sip_status_to_hangup_reason(status_code));
            // Ensure cleanup runs (generates CDR) even on early failure
            self.cleanup().await;
            return Err(anyhow!("Dialplan failed: {} {:?}", status_code, reason));
        }

        self.run_main_loop(Some(state_rx), callee_state_rx, cmd_rx)
            .await?;

        self.cleanup().await;

        let _ = _cancel_guard;

        Ok(())
    }

    /// Run loop for a **UAC / outbound** session (RWI originate). Skips the
    /// inbound setup phase (no ringback / early-media / dialplan); the first
    /// outbound `ClientInviteDialog` is attached via [`attach_caller_dialog`].
    /// Drives caller + callee dialog-state events, command processing, and
    /// session-timer refresh / max-duration / hangup drain.
    pub async fn process_uac(
        &mut self,
        caller_state_rx: mpsc::UnboundedReceiver<DialogState>,
        callee_state_rx: mpsc::UnboundedReceiver<DialogState>,
        cmd_rx: mpsc::Receiver<CallCommand>,
        _dialog_guard: ClientDialogGuard,
    ) -> Result<()> {
        let _cancel_guard = self.cancel_token.clone().drop_guard();

        self.run_main_loop(Some(caller_state_rx), callee_state_rx, cmd_rx)
            .await?;

        self.cleanup().await;
        let _ = _cancel_guard;
        Ok(())
    }

    /// Attach a callee `ClientInviteDialog` (B leg) to this UAC session after
    /// the outbound INVITE is answered. Registers the dialog in `callee_dialogs`
    /// and the leg registry so the command loop and media bridge can drive it.
    pub async fn attach_callee_dialog(&mut self, dialog: InviteDialog, callee_sdp: Option<String>) {
        let dialog_id = dialog.id();
        info!(session_id = %self.id, %dialog_id, "Attaching callee dialog to UAC session");

        self.callee_dialogs.insert(dialog_id.clone(), ());
        // REFER, Replaces, and CTI resolve the owning session by bare Call-ID.
        let registry = &self.server.active_call_registry;
        if let Some(handle) = registry.get_handle(&self.context.session_id) {
            registry.register_dialog_identity(&dialog_id, handle);
        }

        // Register the callee leg with a real dialog.
        let callee_id = LegId::from("callee");
        let dialog_enum = rsipstack::dialog::dialog::Dialog::Invite(dialog);
        self.legs.set_dialog(callee_id.clone(), dialog_enum);

        // Ensure the B leg exists and apply the callee's answer SDP.
        if let Some(sdp) = callee_sdp {
            // Detect the transport from the callee's SDP (DTLS fingerprint /
            // a=setup implies WebRTC, RTP/SAVP or a=crypto implies SDES-SRTP,
            // otherwise plain RTP) instead of assuming RTP — a WebRTC callee
            // (DTLS-SRTP) must build its MediaBridge leg with the matching
            // transport or SRTP negotiation will fail.
            let mut transport = crate::media::negotiate::detect_transport(&sdp);
            if transport == MediaTransport::Srtp {
                // The outbound INVITE offer on originated legs is generated by
                // RtpTrackBuilder without `a=crypto`, so a SAVP+crypto answer
                // cannot be honored: the remote expects SRTP but never
                // received our SDES key. Keep the leg plain and surface the
                // config gap instead of producing one-way-protected media.
                warn!(session_id = %self.id,
                    "Callee answered with SDES-SRTP but the outbound offer was plain RTP; keeping plain RTP leg (enable SRTP for originated legs to fix)");
                transport = MediaTransport::Rtp;
            }
            if let Err(e) = self.ensure_media_leg(LegSide::B, &sdp, transport).await {
                warn!(session_id = %self.id, error = %e, "Failed to create callee MediaBridge leg");
                return;
            }
            {
                if let Some(leg) = self.media_leg(&callee_id) {
                    // UAC mode: the leg has no local offer yet (the INVITE SDP
                    // was generated before this attach). Generate an offer with
                    // the answer's codecs so set_remote_description(answer) has
                    // a matching local offer and the negotiated profile lands.
                    if leg.negotiated().is_none() {
                        if let Ok(offer) = leg.create_offer().await {
                            debug!(session_id = %self.id, offer_len = offer.len(), "Generated UAC local offer for callee MediaBridge leg");
                        } else {
                            warn!(session_id = %self.id, "Failed to generate UAC offer for callee leg");
                        }
                    }
                    if let Err(e) = leg.apply_sdp(&sdp, rustrtc::SdpType::Answer).await {
                        warn!(session_id = %self.id, error = %e, "Failed to apply callee SDP to MediaBridge B leg");
                    }
                }
            }
        }
    }

    /// Every installed media leg reports ingress stalls through the session error path.
    fn attach_media_leg(&mut self, id: &LegId, peer: crate::media::leg::Leg) {
        self.legs.set_media_leg(id, peer);
        if let Some(task) = self.spawn_leg_ingress_stall_forwarder(id) {
            self.legs.push_task(id.clone(), task);
        }
    }

    /// Observe caller input independently of bridge membership. The application
    /// decides whether digits are currently accepted; RTP is never consumed here.
    /// Started once per caller peer; exits when its DTMF sender is dropped.
    fn spawn_dtmf_forwarder(&self) {
        self.spawn_leg_dtmf_forwarder(&LegId::from("caller"));
    }

    /// Forward per-leg inbound-RTP stall edges to the CDR/RWI error path as
    /// `proxy.ingress_stalled` (once per leg; re-arming is a no-op). The
    /// watcher on the leg covers every phase of the leg's life — including
    /// the pre-bridge IVR/queue wait the bridge health monitor cannot
    /// observe — and the condition is disjoint from `proxy.media_stalled`
    /// (which requires lifetime RX == 0): this watcher only arms after the
    /// leg HAS received media, so a leg can never trigger both codes.
    pub(crate) fn spawn_leg_ingress_stall_forwarder(
        &self,
        id: &LegId,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let peer = self.media_leg(id)?;
        if !peer.arm_ingress_stall_forwarder() {
            return None;
        }
        let mut rx = peer.subscribe_ingress_stall();
        let leg_id = peer.id().to_string();
        let session_id = self.context.session_id.clone();
        let cmd_tx = self.cmd_tx.clone();
        Some(crate::utils::spawn(async move {
            let mut reported = false;
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        // Resume edges stay in the watcher's own log line;
                        // only the stall edge is a CDR/RWI-worthy condition.
                        if ev.kind != crate::media::ingress_stall::IngressStallKind::Stalled
                            || reported
                        {
                            continue;
                        }
                        reported = true;
                        let detail = serde_json::to_value(&ev).ok();
                        warn!(
                            session_id = %session_id,
                            leg_id = %leg_id,
                            "reporting proxy.ingress_stalled (once per leg)"
                        );
                        if let Some(tx) = &cmd_tx {
                            let _ = tx.try_send(CallCommand::ReportCallError {
                                stage: "proxy".to_string(),
                                app: "proxy".to_string(),
                                code: "proxy.ingress_stalled".to_string(),
                                severity: crate::call_errors::ErrSeverity::Warn,
                                message: format!(
                                    "Inbound media stalled on leg {} after {} received packets",
                                    leg_id, ev.lifetime_accepted
                                ),
                                sip_status: None,
                                detail,
                            });
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }))
    }

    fn accepts_application_input(binding: &RwLock<Option<LegId>>, leg_id: &str) -> bool {
        binding
            .read()
            .as_ref()
            .map_or(leg_id == "caller", |target| target.as_str() == leg_id)
    }

    pub(super) fn spawn_leg_dtmf_forwarder(
        &self,
        id: &LegId,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let peer = self.media_leg(id)?;
        let mut rx = peer.subscribe_dtmf();
        let leg_id = peer.id().to_string();
        let app_media_leg = self.app_media_leg.clone();
        let app_runtime = self.app_runtime.clone();
        let rwi_gateway = self.server.rwi_gateway.clone();
        let bridge_dtmf_tx = self.bridge_dtmf_tx.clone();
        let bridge_trace_context = self.bridge_trace_context.clone();
        let bridge_dtmf_digits = self.bridge_dtmf_digits.clone();
        let original_caller = self.context.original_caller.clone();
        let original_callee = self.context.original_callee.clone();
        let session_id = self.context.session_id.clone();
        // App flows start asynchronously AFTER the answer (the IVR/queue step
        // provider may involve external HTTP roundtrips). Buffer digits
        // pressed in that window (bounded, with a TTL) and replay in order
        // once the app is running. Sessions that never run an app keep the
        // drop-on-no-app behaviour.
        let app_expected = self.app_media_leg.read().is_some()
            || matches!(
                self.context.dialplan.flow,
                crate::call::DialplanFlow::Application { .. }
                    | crate::call::DialplanFlow::Queue { .. }
            );
        // Preserve the physical input leg's attribution after an application handoff.
        let caller_leg_role = self.leg_role_of(&leg_id);
        Some(crate::utils::spawn(async move {
            const MAX_PENDING: usize = 16;
            const PENDING_TTL: std::time::Duration = std::time::Duration::from_secs(5);
            let mut pending: std::collections::VecDeque<(char, String, std::time::Instant)> =
                Default::default();
            let mut retry = tokio::time::interval(std::time::Duration::from_millis(50));
            retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut app_seen = app_runtime.is_running();
            loop {
                tokio::select! {
                    biased;
                    ev = rx.recv() => match ev {
                        Ok(ev) => {
                            if ev.direction != crate::media::ingress_tap::PacketDirection::Ingress { continue; }
                            if !Self::accepts_application_input(&app_media_leg, &leg_id) { continue; }
                            app_seen |= app_runtime.is_running();
                            let leg_id = leg_id.clone();
                            // Same SIP-header source as the executor's own
                            // trace entries (invocation → call-info fallback);
                            // routing metadata is NOT the INVITE header map.
                            let sip_headers =
                                super::util::trace_sip_headers(&app_runtime).await;
                            let injected = forward_dtmf_event(
                                ev.digit,
                                &leg_id,
                                app_media_leg.read().as_ref().map_or("caller", |leg| leg.as_str()),
                                &session_id,
                                &app_runtime,
                                &rwi_gateway,
                                &bridge_dtmf_tx,
                                &bridge_trace_context,
                                &bridge_dtmf_digits,
                                &original_caller,
                                &original_callee,
                                sip_headers,
                                caller_leg_role.clone(),
                            );
                            if !injected && app_expected && !app_seen {
                                pending.push_back((ev.digit, leg_id, std::time::Instant::now()));
                                while pending.len() > MAX_PENDING {
                                    pending.pop_front();
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                    _ = retry.tick(), if !pending.is_empty() => {
                        // Drop entries that waited past the TTL (app never came
                        // up, e.g. a failed start) so the ticker stops.
                        let now = std::time::Instant::now();
                        while pending
                            .front()
                            .is_some_and(|(_, _, at)| now.duration_since(*at) > PENDING_TTL)
                        {
                            pending.pop_front();
                        }
                        app_seen |= app_runtime.is_running();
                        while app_runtime.is_running()
                            && let Some((digit, leg_id, _)) = pending.pop_front()
                        {
                            if !Self::accepts_application_input(&app_media_leg, &leg_id) { continue; }
                            inject_dtmf_into_app(
                                digit,
                                &leg_id,
                                &session_id,
                                &app_runtime,
                                &rwi_gateway,
                                caller_leg_role.clone(),
                            );
                        }
                    }
                }
            }
        }))
    }

    /// Ensure the proxy role has an independent media peer, using the codecs
    /// negotiated in `sdp` if needed. Idempotent.
    async fn ensure_media_leg(
        &mut self,
        side: LegSide,
        sdp: &str,
        transport: MediaTransport,
    ) -> Result<()> {
        let codecs = crate::media::negotiate::MediaNegotiator::extract_codec_params(sdp).audio;
        // Answerer legs need a video transceiver whenever the remote offer
        // carries video (rustrtc's answer builder requires a transceiver per
        // remote section), so the caps are always derived from `sdp`. The video
        // policy (strip) is enforced when the answer SDP is assembled.
        let video_codecs = self.video_caps_from_sdp(sdp);
        let cfg = self.build_leg_config(transport, codecs, video_codecs);
        let leg_name = match side {
            LegSide::A => "caller",
            LegSide::B => "callee",
        };
        if self.media_leg(&LegId::from(leg_name)).is_some() {
            return Ok(());
        }
        let recorder_sender = match side {
            LegSide::A => self.setup_recording_capture()?,
            LegSide::B => {
                // The callee leg feeds the SAME recording task so its ingress
                // (the agent mic) can become the recorder's B channel while
                // the call is held. The tap starts fully off -- the caller leg
                // owns both channels while bridged -- and is retargeted by
                // `apply_hold_recording_routes` on hold.
                self.media.recording.capture_sender()
            }
        };
        let leg = crate::media::leg::LegInner::new(leg_name, &cfg, recorder_sender)?;
        self.attach_media_leg(&LegId::from(leg_name), leg);
        if side == LegSide::B
            && let Some(leg) = self.media_leg(&LegId::from(leg_name))
        {
            // Starts fully OFF: while bridged the caller leg's egress owns the
            // B channel (relayed far-party audio). A second live source on the
            // same sequential channel would interleave into garbage. Hold
            // flips this on via `apply_hold_recording_routes`.
            leg.ingress_tap().set_capture_route(None, None);
        }
        if side == LegSide::A {
            self.spawn_dtmf_forwarder();
        }
        Ok(())
    }

    /// Create the one real media connection used by an RWI-originated call.
    /// Its offer is sent in the first outbound INVITE and the resulting answer
    /// must be applied back to this same A leg.
    pub async fn prepare_originate_caller_leg(
        &mut self,
        codecs: Vec<crate::media::CodecInfo>,
    ) -> Result<String> {
        if codecs.is_empty() {
            return Err(anyhow!("No codecs configured for originate caller leg"));
        }
        let has_a = self.media_leg(&LegId::from("caller")).is_some();
        if has_a {
            return Err(anyhow!("Originate caller MediaBridge A leg already exists"));
        }

        let cfg = self.build_leg_config(MediaTransport::Rtp, codecs, Vec::new());
        let recorder_sender = self.setup_recording_capture()?;
        let leg_label = "caller";
        let leg = crate::media::leg::LegInner::new(leg_label, &cfg, recorder_sender)?;
        let offer = leg.create_offer().await?;
        if offer.is_empty() {
            return Err(anyhow!("Originate caller SDP offer is empty"));
        }
        self.attach_media_leg(&LegId::from("caller"), leg);
        self.spawn_dtmf_forwarder();
        self.media.caller_offer = Some(offer.clone());
        Ok(offer)
    }

    /// Attach the primary caller (A leg) dialog to the session. Used in UAC
    /// mode (RWI originate) after the first outbound INVITE is answered.
    /// MediaBridge A must already exist and must be the source of that INVITE's
    /// offer; this method never creates a replacement or fallback media leg.
    pub async fn attach_caller_dialog(
        &mut self,
        dialog: InviteDialog,
        caller_sdp: Option<String>,
    ) -> Result<()> {
        let dialog_id = dialog.id();
        info!(session_id = %self.id, %dialog_id, "Attaching caller dialog to session");

        let Some(answer) = caller_sdp.as_deref() else {
            let _ = dialog.hangup().await;
            return Err(anyhow!("Answered originate INVITE has no SDP answer"));
        };
        let Some(leg) = self.media_leg(&LegId::from("caller")) else {
            let _ = dialog.hangup().await;
            return Err(anyhow!("Originate caller MediaBridge A leg is missing"));
        };
        // A provisional response may already have applied a `Pranswer` to
        // this leg. The final response must still apply its SDP
        // as `Answer` to promote the same peer connection; do not replace or
        // reject the leg merely because early media negotiated it first.
        if let Err(e) = leg.apply_sdp(answer, rustrtc::SdpType::Answer).await {
            // The SIP dialog is already confirmed. If media negotiation cannot
            // complete, terminate it here rather than relying on Drop (which
            // cannot await a BYE transaction).
            let _ = dialog.hangup().await;
            return Err(e);
        }
        leg.accept();

        self.caller_dialog = Some(dialog.clone());
        let caller_id = LegId::from("caller");
        let dialog_enum = rsipstack::dialog::dialog::Dialog::Invite(dialog);
        self.legs.set_dialog(caller_id.clone(), dialog_enum);

        self.set_auto_recorder_traced(None).await;
        self.maybe_autostart_live_quality(crate::call::quality::QualityStartWhen::Accepted)
            .await;
        // The caller dialog is already answered when it is attached. Its
        // Confirmed state may have been consumed by the originate setup loop
        // or may still be queued for process_uac, so mark it Connected here;
        // handling a queued Confirmed state again is idempotent. Subsequent
        // re-INVITE/BYE states are handled by the normal caller-state branch.
        self.update_leg_state(&LegId::from("caller"), LegState::Connected);
        // The originate processor owns this session's session-level
        // `call_answered` (emitted right after `process_uac` is spawned — see
        // `RwiCommandProcessor`'s originate task), so latch it here: the
        // cleanup safety net must not flag originate sessions, and any late
        // accept_call must not double-emit.
        self.answered_event_emitted
            .store(true, std::sync::atomic::Ordering::Relaxed);
        info!(session_id = %self.id, "UAC caller leg marked Connected after attaching caller dialog");
        Ok(())
    }

    fn next_timer_action(&mut self, scheduled: &DialogId) -> Option<TimerAction> {
        self.timer_keys.remove(scheduled);
        let timer = self.timers.get_mut(scheduled)?;

        if timer.is_expired() {
            return Some(TimerAction::Expired);
        }

        if timer.should_we_refresh() && timer.should_refresh() && timer.start_refresh() {
            return Some(TimerAction::Refresh);
        }

        None
    }

    /// Session-level pinned agent id — planted at target resolution (queue/
    /// skill-group resolve, RWI originate) and updated when the connected leg
    /// is a validated agent. Storage is the `resolved_agent_id` extension key,
    /// shared with the CC addon.
    pub(crate) fn pinned_agent_id(&self) -> Option<String> {
        self.extensions.agent_attribution()
    }

    /// Normalized terminal initiator shared by every consumer surface: the
    /// RWI `call_hangup` event, the CDR `metadata.hangup_by` and the CC
    /// `cc_calls.hangup_by` row. `hangup_by_side` carries the FIRST-BYE
    /// dialog's REMOTE role (agent vs customer), so business attribution no
    /// longer follows the SIP dialog position alone (a direct softphone
    /// outbound customer hangup is `"callee"`, not `"agent"`).
    pub(crate) fn session_hangup_by(&self) -> Option<String> {
        let reason = self.meta.hangup_reason.as_ref()?;
        Some(normalize_call_hangup_by(
            reason.initiator(),
            self.meta.queue_name.as_deref(),
            self.pinned_agent_id().is_some(),
            self.meta.hangup_by_side.as_deref(),
        ))
    }

    /// Plant/update the pinned agent id in an extensions bag.
    pub(crate) fn set_pinned_agent_id(
        extensions: &crate::proxy::proxy_call::session_hooks::SessionExtensions,
        agent_id: &str,
    ) {
        extensions.set_agent_attribution(agent_id);
    }

    /// Resolve the first REGISTERED agent among URI candidates (wire-form
    /// `registered_aor`, dial `aor`, …). Single decision point for the
    /// transfer paths' wire marker: a target that is a registered agent
    /// declares `leg=agent` on the INVITE (its home node then runs the child
    /// dialog with the agent attribution); anything else keeps the path's
    /// specific intent (`transfer`/`consult`).
    pub(crate) async fn resolve_registered_agent_user(
        &self,
        candidates: &[&str],
    ) -> Option<String> {
        let registry = self.server.agent_registry.as_ref()?;
        for candidate in candidates {
            if let Some(agent) = registry.find_agent_by_uri(candidate).await {
                return Some(agent.agent_id);
            }
        }
        // A registered AoR may be an endpoint alias that also names another
        // agent ID. Exhaust URI mappings before treating candidates as IDs.
        for candidate in candidates {
            if let Some(user) = Self::uri_user_part(candidate)
                && let Some(agent) = registry.get_agent(&user).await
            {
                return Some(agent.agent_id);
            }
        }
        None
    }

    /// Child-leg session: resolve and pin the DIALED agent before the first
    /// leg-scoped ringing is emitted.
    ///
    /// The queue node pins before dialing; a cluster child-leg session has no
    /// pin (nobody local dialed it), so its first `call_ringing` would lack
    /// `agent_id` — and the gateway's `client_ip` stamping needs `agent_id`
    /// in the payload. Resolving here makes the agent machine's `call_*`
    /// contract complete from the very first event. Idempotent.
    async fn ensure_child_agent_pinned(&mut self) {
        if self.meta.child_leg_role.is_none() || self.pinned_agent_id().is_some() {
            return;
        }
        // Initial-dial legs carry no `endpoint` (only dynamic LegAdd legs
        // do) — fall back to the dialplan's first target, then the original
        // callee (the child dialog's dialed DN).
        let target = self
            .legs
            .get(&LegId::from("callee"))
            .and_then(|leg| leg.endpoint.clone())
            .or_else(|| {
                self.context
                    .dialplan
                    .first_target()
                    .map(|t| t.aor.to_string())
            })
            .or_else(|| Some(self.context.original_callee.clone()));
        let Some(user) = target.as_deref().and_then(Self::uri_user_part) else {
            return;
        };
        let Some(registry) = self.server.agent_registry.as_ref() else {
            return;
        };
        if registry.get_agent(&user).await.is_some() {
            Self::set_pinned_agent_id(&self.extensions, &user);
            // Normalize the declared role: a consult/REFER transfer landing
            // on a REGISTERED agent makes this dialog an AGENT dialog — the
            // dial-time intent ("transfer"/"consult") must not survive into
            // the events. The registration machine is the single source of
            // the agent attribution (prd: 转接之后 leg_role=agent 没有了).
            if self.meta.child_leg_role.as_deref() != Some("agent") {
                self.meta.child_leg_role = Some("agent".to_string());
            }
            debug!(session_id = %self.id, agent = %user,
                "child-leg session pinned the dialed agent before ringing");
        }
    }

    /// Read a string from the session-extensions `HashMap` bag.
    pub(crate) fn session_ext_get(&self, key: &str) -> Option<String> {
        self.extensions
            .read()
            .get::<std::collections::HashMap<String, String>>()
            .and_then(|m| m.get(key).cloned())
            .filter(|s| !s.is_empty())
    }

    /// Write a string into the session-extensions `HashMap` bag (creates the
    /// map if missing). Empty values are ignored.
    pub(crate) fn session_ext_set(&self, key: &str, value: impl Into<String>) {
        let value = value.into();
        if value.is_empty() {
            return;
        }
        let mut ext = self.extensions.write();
        if let Some(existing) = ext.get_mut::<std::collections::HashMap<String, String>>() {
            existing.insert(key.to_string(), value);
        } else {
            let mut m = std::collections::HashMap::new();
            m.insert(key.to_string(), value);
            ext.insert(m);
        }
    }

    /// Resolve the leg that owns the given dialog (Display form). Checks the
    /// caller dialog first, then the leg registry, then the registered callee
    /// dialogs. Used by the inbound-REFER blind-transfer path to identify the
    /// transferor leg; the literal `callee` answer resolves to the connected
    /// agent leg via `resolve_transfer_leg` at transfer time.
    pub(crate) fn leg_id_for_dialog(&self, dialog_id: &str) -> Option<LegId> {
        if self
            .caller_dialog
            .as_ref()
            .is_some_and(|d| d.id().to_string() == dialog_id)
        {
            return Some(LegId::from("caller"));
        }
        for (leg_id, _) in self.legs.iter() {
            if self
                .legs
                .get_dialog(leg_id)
                .is_some_and(|d| d.id().to_string() == dialog_id)
            {
                return Some(leg_id.clone());
            }
        }
        if let Some(leg_id) = self
            .pending_dynamic_dialogs
            .iter()
            .find(|entry| entry.key().to_string() == dialog_id)
            .map(|entry| entry.value().clone())
        {
            return Some(leg_id);
        }
        if self
            .callee_dialogs
            .iter()
            .any(|entry| entry.key().to_string() == dialog_id)
        {
            return Some(LegId::from("callee"));
        }
        None
    }

    /// Resolve the peer selected by the existing logical bridge. The fallback
    /// preserves direct caller/callee calls that predate explicit bridge state.
    fn bridged_peer_leg_id(&self, leg_id: &LegId) -> Option<LegId> {
        if self.conference.is_some() {
            return None;
        }
        if self.bridge.legs.len() == 2 && self.bridge.contains_leg(leg_id) {
            return self.bridge.legs.iter().find(|id| *id != leg_id).cloned();
        }
        if leg_id.as_str() == "caller" {
            let peer = self.resolve_transfer_leg();
            return self.is_caller_peer(&peer).then_some(peer);
        }
        self.is_caller_peer(leg_id).then(|| LegId::from("caller"))
    }

    /// Publish CC agent attribution into the RWI `CallMetaStore` so every
    /// `call_*` event from this session is enriched with `agent_id` /
    /// `agent_name` / `queue_id`.
    ///
    /// `agent_id` / `agent_name` come from session extensions written by the
    /// CC session hook — call only AFTER hooks have fired. `queue_id` comes
    /// from the call meta. Existing meta fields are never cleared (a call
    /// that stops resolving an agent keeps its earlier attribution). If the
    /// meta entry was already removed (transfer released the gateway state
    /// before the final `call_hangup`), it is REBUILT from live context.
    pub(super) fn sync_agent_context_to_rwi_meta(&self) {
        let Some(ref gw) = self.server.rwi_gateway else {
            return;
        };
        let agent_id = self.session_ext_get("agent_id");
        let agent_name = self.session_ext_get("agent_name");
        let queue_id = crate::proxy::proxy_call::call_meta::effective_queue_name(&self.meta);
        if agent_id.is_none() && agent_name.is_none() && queue_id.is_none() {
            return;
        }
        let session_id = self.context.session_id.clone();
        let gw = gw.read();
        let mut meta = gw.meta_store.get_sync(&session_id).unwrap_or_else(|| {
            // Rebuild from the live session (mirror of the constructor's
            // initial CallMeta population).
            crate::rwi::proto::CallMeta {
                session_id: Some(
                    self.meta
                        .root_session_id
                        .clone()
                        .unwrap_or_else(|| session_id.clone()),
                ),
                routing_session_id: Self::routing_session_id(
                    &self.context,
                    self.extensions
                        .read()
                        .get::<crate::proxy::proxy_call::session_hooks::PeerDispatchSessionId>()
                        .map(|dispatch| dispatch.0.as_str()),
                    self.meta.root_session_id.as_deref(),
                ),
                consult_parent_session_id: self.meta.consult_parent_session_id.clone(),
                consult_session_id: self.meta.consult_session_id.clone(),
                caller: Some(self.context.original_caller.clone()),
                callee: Some(self.context.original_callee.clone()),
                caller_name: extract_sip_username(&self.context.original_caller),
                callee_name: extract_sip_username(&self.context.original_callee),
                direction: Some(self.context.dialplan.direction.to_string()),
                trunk: self
                    .context
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("trunk").cloned()),
                agent_id: agent_id.clone(),
                agent_name: agent_name.clone(),
                queue_id: queue_id.clone(),
                root: Some(crate::rwi::proto::RootCallInfo {
                    caller: Some(self.context.original_caller.clone()),
                    caller_name: extract_sip_username(&self.context.original_caller),
                    callee: Some(self.context.original_callee.clone()),
                    callee_name: extract_sip_username(&self.context.original_callee),
                    call_id: Some(
                        self.meta
                            .root_session_id
                            .clone()
                            .unwrap_or_else(|| session_id.clone()),
                    ),
                    start_time: Some(self.context.created_at.clone()),
                }),
                ..Default::default()
            }
        });
        // The hook publish is the authoritative, up-to-date attribution: it
        // resolves at ringing/connect from the leg that actually answered.
        // An early CallMeta seed (the RWI originate stamps the *originating*
        // agent so `call_created` carries it immediately) must not shadow the
        // A2A callee-agent attribution the hook publishes at connect —
        // otherwise every subsequent event (call_ringing / call_answered /
        // call_hangup) keeps attributing the call to the caller agent.
        if let Some(aid) = agent_id {
            meta.agent_id = Some(aid);
        }
        if let Some(aname) = agent_name {
            meta.agent_name = Some(aname);
        }
        if meta.queue_id.is_none() {
            meta.queue_id = queue_id;
        }
        gw.meta_store.insert(session_id, meta);
    }

    pub(super) fn session_hook_ctx(
        &self,
    ) -> crate::proxy::proxy_call::session_hooks::CallSessionContext {
        // Merge routing metadata (X-CRM-* / X-CC-*) into extensions.
        // Use entry() to avoid overwriting keys already set by addons (e.g.
        // CcCallSessionHook writes agent_id/agent_name here).
        for m in self.context.metadata.iter().chain(
            self.context
                .dialplan
                .extensions
                .get::<std::collections::HashMap<String, String>>(),
        ) {
            if !m.is_empty() {
                let mut ext = self.extensions.write();
                if let Some(existing) = ext.get_mut::<std::collections::HashMap<String, String>>() {
                    for (k, v) in m {
                        existing.entry(k.clone()).or_insert(v.clone());
                    }
                } else {
                    ext.insert(m.clone());
                }
            }
        }
        // REFER-Replaces chain: surface the replacement marker to session
        // hooks (the cc hook admits the auto-answered replacement leg — the
        // replaced dialog's release beat this connect into Wrapup).
        if self
            .context
            .dialplan
            .extensions
            .get::<crate::call::ReferReplacesContext>()
            .is_some()
        {
            self.extensions
                .write()
                .insert(crate::call::ReferReplacesMarker);
        }
        crate::proxy::proxy_call::session_hooks::CallSessionContext {
            session_id: self.context.session_id.clone(),
            leg_generation: None,
            root_session_id: self.meta.root_session_id.clone(),
            caller: self.context.original_caller.clone(),
            callee: self.context.original_callee.clone(),
            connected_callee: self.meta.connected_callee.clone(),
            queue_name: crate::proxy::proxy_call::call_meta::effective_queue_name(&self.meta),
            skill_group_id: crate::proxy::proxy_call::call_meta::effective_skill_group_id(
                &self.meta,
            ),
            transferred: self.meta.transferred,
            leg_role: self.meta.dial_leg_role.clone(),
            owns_statistics: self.owns_statistics,
            direction: self.context.dialplan.direction.to_string(),
            started_at: Some(self.context.created_at.clone()),
            leg_agent_id: None,
            extensions: self.extensions.clone(),
        }
    }

    fn session_hook_ctx_for_leg(
        &self,
        leg_id: &LegId,
    ) -> crate::proxy::proxy_call::session_hooks::CallSessionContext {
        let mut ctx = self.session_hook_ctx();
        if let Some(leg) = self.legs.get(leg_id) {
            ctx = ctx.with_leg(leg);
            // The leg's own agent outranks the session attribution for this
            // callback: a queue-dispatched leg stamps it at dial, a
            // transfer-target leg keeps it while the SESSION attribution
            // hands over to the target only at the answer edge, and the
            // transferor's departure (resolved from its own leg) must bind
            // to the departing agent — never to whoever owns the session
            // attribution by then. Legs without an agent keep `None` and the
            // session-level resolution applies.
            ctx.leg_agent_id = leg.agent_id.clone();
        }
        ctx
    }

    pub(super) fn bind_transfer_partner(
        &mut self,
        cmd_tx: crate::call::domain::CallCommandTx,
        partner_session: String,
        their_leg: LegId,
    ) {
        // Terminal room notifications can detach or remove this leg before cleanup.
        let retained_agent = self.conference_leg_agent();
        self.transfer_partner = Some(TransferPartnerBinding {
            cmd_tx,
            partner_session,
            their_leg,
            retained_agent,
        });
        if let Some(room) = self.conference.as_ref() {
            if self.legs.get(&room.leg_id).is_some_and(|leg| leg.state == LegState::Hold) {
                self.apply_hold_recording_routes();
            } else {
                self.restore_recording_routes();
            }
        }
    }

    fn conference_leg_agent(&self) -> Option<(String, uuid::Uuid)> {
        let room = self.conference.as_ref()?;
        let leg = self.legs.get(&room.leg_id)?;
        let agent_id = leg.agent_id.as_ref().filter(|id| !id.is_empty())?;
        Some((agent_id.clone(), leg.lifecycle_id))
    }

    pub(super) fn remember_ended_conference_agent(&self) {
        if self.transfer_partner.is_none()
            && self.conference.as_ref().is_some_and(|room| room.pre_transfer_state.is_some())
            && let Some(agent) = self.conference_leg_agent()
        {
            self.extensions.write().insert(EndedConferenceAgent(agent));
        }
    }

    /// Fire `on_call_ringing` for the leg that produced the provisional response.
    ///
    /// Used by paths that dial a leg outside the regular `dial_sequential`
    /// flow (notably the RWI originate setup loop in `rwi/processor.rs`),
    /// so a ringing provisional (180, or 183/180-with-SDP early media when
    /// `early_media` is set) reaches addons — the CC addon resolves and
    /// publishes the agent attribution and transitions the agent Idle →
    /// Ringing.
    pub(crate) async fn fire_on_call_ringing_hooks(&self, leg_id: &LegId, early_media: bool) {
        if self.server.session_hooks.is_empty() {
            return;
        }
        let Some(leg) = self.legs.get(leg_id) else {
            return;
        };
        let ctx = self.session_hook_ctx().with_leg(leg);
        for hook in self.server.session_hooks.iter() {
            hook.on_call_ringing(&ctx, early_media).await;
        }
        // Hooks may have resolved + published the agent attribution — make it
        // visible to event enrichment before the caller emits `call_ringing`.
        self.sync_agent_context_to_rwi_meta();
    }

    /// Attended-transfer departure: the session's agent leg is leaving
    /// (consult → complete transfer) — freeze THE LEG'S OWN agent identity as
    /// the session's attribution pin, so the final CDR/`call_hangup` stays
    /// with the agent who actually served this session. Without this,
    /// `agent_id_from_context` falls through to Priority 3
    /// (`connected_callee`), which the cross-session transfer bridge repoints
    /// at the OTHER party — the served agent's row vanished / was
    /// double-counted (PRD s25 S5: A 0 rows / B duplicate rows).
    ///
    /// Keyed to the leg's own `agent_id` (stamped at LegConnected for every
    /// agent call — queue and direct alike): the consult session's departing
    /// leg freezes ITS agent (B), the customer session's departing leg freezes
    /// ITS agent (A) — the stash-based fallback mis-attributed B's session to
    /// the transferor. Fires only when the leg has a confirmed agent identity.
    fn freeze_served_agent_attribution(&mut self, leg_id: &LegId) {
        let served_agent = self
            .legs
            .get(leg_id)
            .and_then(|leg| leg.agent_id.clone())
            .filter(|agent| !agent.is_empty());
        if let Some(agent) = served_agent {
            Self::set_pinned_agent_id(&self.extensions, &agent);
            info!(
                session_id = %self.id,
                agent = %agent,
                "served agent attribution frozen at transfer departure"
            );
        }
    }

    fn transferred_agent_context(
        &self,
        leg_id: &LegId,
    ) -> Option<crate::proxy::proxy_call::session_hooks::CallSessionContext> {
        if !self.meta.transferred || self.is_caller_peer(leg_id) {
            return None;
        }
        let agent_id = self
            .legs
            .get(leg_id)
            .and_then(|leg| leg.agent_id.clone())
            // A b2bua blind transfer resets the slot identity when the
            // replacement attaches — the DEPARTING agent's identity lives on
            // in the stashed transfer source, and the disconnect hooks
            // (wrapup / CSAT) must still attribute to it.
            .or_else(|| {
                self.stashed_transfer_source()
                    .filter(|source| source.source_type == "agent")
                    .and_then(|source| source.agent_id)
                    .filter(|id| !id.is_empty())
            })?;
        let mut ctx = self.session_hook_ctx_for_leg(leg_id);
        // Attribute this callback to the departing leg, without overwriting the
        // live session's current agent or retaining old contexts per dialog.
        let extensions = crate::proxy::proxy_call::session_hooks::SessionExtensions::new();
        *extensions.write() = ctx.extensions.read().clone();
        Self::set_pinned_agent_id(&extensions, &agent_id);
        ctx.extensions = extensions;
        Some(ctx)
    }

    async fn notify_transferred_agent_disconnected(&mut self, leg: &LegId, retained_room_leg: bool) {
        if let Some(ctx) = self.transferred_agent_context(leg) {
            // The retained agent's callback uses its own attribution.
            // The terminal CDR still belongs to the serving agent.
            if !retained_room_leg {
                self.freeze_served_agent_attribution(leg);
            }
            for hook in self.server.session_hooks.iter() {
                hook.on_agent_disconnected(&ctx, &*self.app_runtime).await;
            }
        }
    }

    /// A blind/REFER transfer handed the call to a NEW destination (IVR /
    /// extension / another agent): the departing agent's attribution must
    /// not ride the next stage's events. Snapshot-then-clear — the
    /// departing identity is already captured in the RWI `transfer_source`
    /// (stashed at transfer start, consumed by `call_transferred` and the
    /// disconnect hooks), so this only clears the LIVE surface:
    /// - the session-extensions pin behind `pinned_agent_id` and the
    ///   CallMeta sync (`resolved_agent_id` / `agent_id` / `agent_name`),
    /// - the leg-role surface (`meta.dial_leg_role` / `meta.child_leg_role`),
    /// - the RWI CallMeta `agent_id` / `agent_name` (event enrichment stops).
    pub(crate) fn clear_agent_attribution(&mut self) {
        // Capture the SERVED agent before wiping the live surface: the agent
        // who answered served the customer, so the end-of-call CDR must stay
        // attributed to her even though the live pin moves to the transfer
        // target. First writer wins for chained transfers. Fallback to the
        // stamped legs when the pin is empty (direct-inbound sessions that
        // answered before any pin was planted).
        let served = self.pinned_agent_id().or_else(|| {
            self.legs
                .iter()
                .filter_map(|(_, leg)| leg.agent_id.clone())
                .find(|agent| !agent.is_empty())
        });
        if let Some(served) = served {
            self.extensions
                .set_served_agent_attribution(&served);
        }
        {
            let mut ext = self.extensions.write();
            if let Some(existing) = ext.get_mut::<std::collections::HashMap<String, String>>() {
                existing.remove(crate::proxy::proxy_call::session_hooks::SessionExtensions::AGENT_ATTRIBUTION_KEY);
                existing.remove("agent_id");
                existing.remove("agent_name");
            }
        }
        self.meta.dial_leg_role = None;
        self.meta.child_leg_role = None;
        if let Some(ref gw) = self.server.rwi_gateway {
            let session_id = self.context.session_id.clone();
            let gw = gw.read();
            if let Some(mut meta) = gw.meta_store.get_sync(&session_id) {
                meta.agent_id = None;
                meta.agent_name = None;
                gw.meta_store.insert(session_id, meta);
            }
        }
    }

    /// A blind-transfer replacement is (re)attaching into the reusable
    /// `callee` slot: the slot's previous occupant identity (queue agent pin,
    /// dial purpose) must not leak onto the NEW party's events. Reset it,
    /// then re-resolve the NEW target against the agent registry — a
    /// registered agent target keeps `leg_role: "agent"`, anything else
    /// (IVR / extension / external number) carries no agent attribution.
    pub(super) async fn reset_callee_slot_identity(&mut self, callee_uri: &rsipstack::sip::Uri) {
        let target_agent = match (
            Self::uri_user_part(&callee_uri.to_string()),
            self.server.agent_registry.as_ref(),
        ) {
            (Some(user), Some(registry)) => registry.get_agent(&user).await.is_some().then(|| user),
            _ => None,
        };
        if let Some(leg) = self.legs.get_mut(&LegId::from("callee")) {
            leg.agent_id = target_agent.clone();
            leg.purpose = target_agent
                .is_some()
                .then_some(crate::call::domain::LegPurpose::Agent);
        }
    }

    /// Fire `on_call_connected` for the leg whose answer was accepted.
    ///
    /// Used by the RWI originate setup loop after the first outbound INVITE
    /// is confirmed (200 OK) and attached as the caller dialog, so addons
    /// learn the call connected — the CC addon transitions the agent
    /// Ringing/Idle → Busy.
    pub(crate) async fn fire_on_call_connected_hooks(&self, leg_id: &LegId) {
        if self.server.session_hooks.is_empty() {
            return;
        }
        let Some(leg) = self.legs.get(leg_id) else {
            return;
        };
        let ctx = self.session_hook_ctx().with_leg(leg);
        for hook in self.server.session_hooks.iter() {
            hook.on_call_connected(&ctx).await;
        }
        self.sync_agent_context_to_rwi_meta();
    }

    /// Fire the `on_call_ended` session hooks for this session.
    ///
    /// Used by the RWI originate setup loop when the first outbound INVITE
    /// FAILS (rejected / no-answer / timeout / media setup failure) — the
    /// UAC session loop never starts on those paths, so without this the
    /// CC addon would never learn the call ended (agent stuck in Ringing).
    pub(crate) async fn fire_on_call_ended_hooks(
        &self,
        reason: Option<&crate::callrecord::CallRecordHangupReason>,
        duration_secs: u64,
    ) {
        if self.server.session_hooks.is_empty() {
            return;
        }
        let ctx = self.session_hook_ctx();
        for hook in self.server.session_hooks.iter() {
            hook.on_call_ended(&ctx, reason, duration_secs).await;
        }
        self.sync_agent_context_to_rwi_meta();
    }

    fn ok_or_failure<T>(result: anyhow::Result<T>) -> CommandResult {
        match result {
            Ok(_) => CommandResult::success(),
            Err(e) => CommandResult::failure(e.to_string()),
        }
    }

    /// Extract the user-part of a SIP URI string (`sip:bob@host` → `bob`).
    /// Returns `None` when the URI has no usable user part.
    pub(super) fn uri_user_part(uri: &str) -> Option<String> {
        // A BARE name (`carol` — the CC API transfer target form) is the
        // user itself; strip the optional scheme before splitting on '@'.
        let stripped = uri
            .strip_prefix("sip:")
            .or_else(|| uri.strip_prefix("sips:"))
            .unwrap_or(uri);
        let user = stripped.split('@').next().unwrap_or_default();
        (!user.is_empty()).then(|| user.to_string())
    }

    /// The caller slot represents the originating seat on a direct endpoint
    /// dial. Root callers of app flows and peer delivery retain their role.
    fn owns_originating_seat(&self) -> bool {
        self.meta.child_leg_role.is_none()
            && self.context.dialplan.direction != DialDirection::Inbound
            && matches!(self.context.dialplan.flow, crate::call::DialplanFlow::Targets(_))
            && self.context.cookie.get_extension::<TrunkContext>().is_none()
            && !Self::from_cluster_peer(&self.server, &self.context.cookie)
    }

    fn set_caller_agent_identity(&mut self, agent_id: String) {
        let owns_seat = self.owns_originating_seat();
        if let Some(leg) = self.legs.get_mut(&LegId::from("caller")) {
            leg.agent_id = Some(agent_id);
            if owns_seat {
                leg.purpose = Some(crate::call::domain::LegPurpose::Agent);
            }
        }
    }

    /// Resolve the caller's registered agent identity for direct calls that
    /// did not already obtain an authenticated identity during setup.
    async fn stamp_caller_agent_identity(&mut self) {
        // On the target's home node the caller dialog is the dispatch hop.
        // Only the dialed target is a local agent participant.
        if self.meta.child_leg_role.is_some() {
            return;
        }
        let caller_id = LegId::from("caller");
        // An agent-initiated OUTBOUND dial puts the seat's own leg in the
        // caller slot: the dial-intent marker (`LegPurpose::Agent`) is what
        // lifts the raw role above the caller-slot rule. Inbound roots keep
        // purpose unset — their caller slot stays `caller` even when the
        // caller extension is a registered agent (prd S17 A10: dispatcher
        // root caller legs must not flip to agent).
        let agent_initiated_outbound =
            self.context.dialplan.direction == crate::call::DialDirection::Outbound;
        if let Some(leg) = self.legs.get(&caller_id) {
            // Idempotent: attribution present, and for the outbound shape the
            // dial-intent marker too (the seed path may have stamped the
            // identity without the marker).
            if leg.agent_id.is_some() && (!agent_initiated_outbound || leg.purpose.is_some()) {
                return;
            }
        } else {
            return;
        }
        let Some(user) = Self::uri_user_part(&self.context.original_caller) else {
            return;
        };
        let Some(registry) = self.server.agent_registry.as_ref() else {
            return;
        };
        if registry.get_agent(&user).await.is_some() {
            self.set_caller_agent_identity(user);
        }
    }

    /// True while a queue app is driving this session — used to gate
    /// queue-specific extension bookkeeping.
    fn in_queue_context(&self) -> bool {
        self.app_runtime
            .current_app()
            .as_deref()
            .is_some_and(|app| app == "queue")
            || crate::proxy::proxy_call::call_meta::has_queue_name(&self.meta)
    }

    /// A busy agent calling another agent starts a separate consultation.
    /// Capture the parent before lifecycle hooks update the target's presence.
    async fn initialize_agent_consultation(&mut self) {
        use crate::call::app::agent_registry::PresenceState;
        let marked_consult = self.meta.dial_leg_role.as_deref() == Some("consult")
            && self.context.dialplan.direction != DialDirection::Inbound;
        if marked_consult
            && (self
                .context
                .cookie
                .get_extension::<crate::call::cookie::AuthenticatedSipUser>()
                .is_none()
                || self.context.cookie.get_extension::<TrunkContext>().is_some()
                || Self::from_cluster_peer(&self.server, &self.context.cookie))
        {
            return;
        }
        let Some(user) = self.context.cookie.get_user() else {
            return;
        };
        let Some(registry) = self.server.agent_registry.as_ref() else {
            return;
        };
        let caller_uri = self
            .context
            .original_caller
            .parse::<rsipstack::sip::Uri>()
            .ok()
            .map(|uri| format!("sip:{}@{}", user.username, uri.host()));
        let caller = match caller_uri {
            Some(uri) => registry.find_agent_by_uri(&uri).await,
            None => None,
        };
        let caller = match caller {
            Some(agent) => Some(agent),
            None => registry.get_agent(&user.username).await,
        };
        let Some(caller) = caller else {
                return;
        };
        let PresenceState::Busy {
            call_id: Some(parent),
        } = caller.presence
        else {
                return;
        };
        if parent == self.context.session_id {
            return;
        }
        let calls = &self.server.active_call_registry;
        let Some(owner) = calls
            .get_handle(&parent)
            .or_else(|| calls.get_handle_by_call_id(&parent))
        else {
            return;
        };
        let callee_id = match self.context.original_callee.parse::<rsipstack::sip::Uri>() {
            Ok(uri) if self.server.is_same_realm(&uri.host().to_string()).await => {
                match registry
                    .find_agent_by_uri(&self.context.original_callee)
                    .await
                {
                    Some(agent) => Some(agent.agent_id),
                    None => match uri.user() {
                        Some(id) => registry.get_agent(id).await.map(|agent| agent.agent_id),
                        None => None,
                    },
                }
            }
            _ => None,
        };
        if callee_id.as_ref() == Some(&caller.agent_id)
            || (!marked_consult && callee_id.is_none())
        {
            return;
        }
        self.set_caller_agent_identity(caller.agent_id.clone());
        let registered_consult_target = callee_id.is_some();
        let originating_external_consult = !registered_consult_target
            && self.context.dialplan.direction == DialDirection::Outbound
            && matches!(&self.context.dialplan.flow, crate::call::DialplanFlow::Targets(_));
        if let Some(callee_id) = callee_id {
            Self::set_pinned_agent_id(&self.extensions, &callee_id);
        }
        let parent_meta = self
            .server
            .rwi_gateway
            .as_ref()
            .and_then(|gw| gw.read().meta_store.get_sync(owner.session_id()));
        let root = parent_meta
            .as_ref()
            .and_then(|meta| meta.session_id.clone())
            .unwrap_or_else(|| parent.clone());

        if registered_consult_target {
            // The existing direct agent-to-agent flow uses this root for
            // hold/switch events and the attended-transfer control path.
            self.set_root_session_id(root.clone());
        }
        if marked_consult {
            if originating_external_consult {
                self.extensions.write().insert(
                    crate::proxy::proxy_call::session_hooks::VerifiedConsultationParent {
                        binding_session_id: parent,
                        root_session_id: root.clone(),
                    },
                );
            }
                self.meta.consult_parent_session_id = Some(root.clone());
            // The consult dial enters a queue either as a dialplan application
            // (restsend dialplans: `app_name="queue"`) or through a queue
            // route action (`DialplanFlow::Queue`) — both are the same
            // business flow and must carry the same consultation face
            // (2026-12-02 vendor report acceptance #1-#3; the route-action
            // entry lost the whole origin face).
            if self.context.dialplan.direction == DialDirection::Outbound
                && matches!(&self.context.dialplan.flow,
                    crate::call::DialplanFlow::Application { app_name, .. }
                    if matches!(app_name.as_str(), "ivr" | "queue"))
                || matches!(&self.context.dialplan.flow, crate::call::DialplanFlow::Queue { .. })
            {
                let origin = RoutedConsultationOrigin {
                    agent_id: caller.agent_id,
                    root_session_id: root.clone(),
                    connected: false,
                };
                self.emit_consultation_origin(
                    &origin.agent_id,
                    &origin.root_session_id,
                    "dialing",
                    None,
                    None,
                );
                self.routed_consultation_origin = Some(origin);
            }
            if let Some(gw) = self.server.rwi_gateway.as_ref() {
                let gw = gw.read();
                if let Some(mut meta) = gw.meta_store.get_sync(&self.context.session_id) {
                    meta.consult_parent_session_id = Some(root);
                    gw.meta_store.insert(self.context.session_id.clone(), meta);
                }
            }
        }
    }

    fn routed_sip_headers(context: &CallContext, request: &rsipstack::sip::Request) -> HashMap<String, String> {
        let headers = crate::call::app::extract_sip_headers(request);
        match context.dialplan.routed_headers.as_ref() {
            Some(routed) => crate::call::app::merge_sip_headers(&headers, routed),
            None => headers,
        }
    }

    fn emit_consultation_origin(
        &self,
        agent_id: &str,
        root_session_id: &str,
        stage: &'static str,
        reason: Option<&str>,
        hangup_by: Option<&str>,
    ) {
        let sip_headers = (stage == "dialing").then(|| {
            let initial = self.caller_dialog.as_ref().map(|dialog| dialog.initial_request());
            Self::routed_sip_headers(
                &self.context,
                initial.as_ref().unwrap_or(&self.context.dialplan.original),
            )
        });
        let physical = &self.context.session_id;
        self.emit_typed_rwi_event(&crate::rwi::event::CallConsultationOrigin {
            call_id: physical,
            session_id: physical,
            consult_session_id: physical,
            consult_parent_session_id: root_session_id,
            leg_id: "caller",
            leg_role: "agent",
            direction: "outbound",
            agent_id,
            consultation_stage: stage,
            sip_headers,
            reason,
            hangup_by,
        });
    }

    fn release_consultation_origin(&mut self, reason: Option<&str>, hangup_by: Option<&str>) {
        if let Some(origin) = self.routed_consultation_origin.take() {
            self.emit_consultation_origin(
                &origin.agent_id,
                &origin.root_session_id,
                "released",
                reason,
                hangup_by,
            );
        }
    }

    fn emit_consultation_outcome(
        &self,
        join: &RoutedConsultationDataJoin,
        retained: Option<(&str, &crate::rwi::proto::RetainedTransfer, &crate::rwi::TransferSource)>,
    ) {
        let physical = &self.context.session_id;
        self.emit_typed_rwi_event(&crate::rwi::event::CallConsultationOutcome {
            call_id: physical,
            session_id: physical,
            consult_session_id: &join.session_id,
            consult_parent_session_id: &join.parent_session_id,
            consultation_outcome: if retained.is_some() { "retained" } else { "closed" },
            sip_headers: &join.sip_headers,
            consultation_peer_dialog_id: retained.map(|(dialog, _, _)| dialog),
            agent_id: retained.map(|(_, transfer, _)| transfer.agent_id.as_str()),
            retained_transfer: retained.map(|(_, transfer, _)| transfer),
            transfer_source: retained.map(|(_, _, source)| source),
        });
    }

    /// Report the retained consultation outcome for `leg`'s dialog. Returns
    /// whether an outcome was actually published — a refused commit only
    /// closes a promise that was made (see `close_rejected_retained_commit`).
    fn report_retained_consultation(
        &mut self,
        leg: &LegId,
        root: &str,
        direction: &str,
        transferor: Option<&str>,
        original_parties: Option<&crate::rwi::proto::RootCallInfo>,
    ) -> bool {
        let Some(dialog) = self.legs.get_dialog(leg).map(|dialog| dialog.id().call_id) else {
            return false;
        };
        let Some(join) = self.routed_consultation_data_join.take_if(
            |join| join.peer_dialog_ids.contains(&dialog),
        ) else {
            return false;
        };
        let transferor = transferor.unwrap_or(&join.originating_agent_id);
        if let Some((agent, _)) = self.conference_leg_agent()
            && transferor == join.originating_agent_id
            && transferor != agent
            && root == join.parent_session_id
        {
            let retained = crate::rwi::proto::RetainedTransfer {
                root_session_id: root.to_owned(),
                direction: direction.to_owned(),
                agent_id: agent,
                root: original_parties.cloned(),
            };
            let source = crate::rwi::TransferSource {
                source_type: "agent".into(),
                agent_id: Some(transferor.to_owned()),
                ..Default::default()
            };
            self.emit_consultation_outcome(&join, Some((&dialog, &retained, &source)));
            // Keep the join for the delivery task's verdict: a refusal has to
            // close this promise, and the report consumed the join above.
            self.reported_retained_commit = Some((leg.clone(), join));
            true
        } else {
            // The room retained this dialog. Missing or conflicting attribution
            // cannot be reported as an ordinary consultation at cleanup.
            warn!(session_id = %self.id, %dialog,
                  "Retained consultation attribution is missing or conflicts with the originating consultation");
            false
        }
    }

    /// The registration node answered the armed commit with a refusal (any
    /// failed `accept_attended_commit` gate → 409): it never armed the handoff
    /// fact, so the `retained` outcome already reported for this leg would
    /// leave its consumer waiting for that fact for the life of the call
    /// (production 2026-12-02, vendor G). Close the promise now with the
    /// join's terminal outcome — the same `closed` the cleanup path would
    /// emit when this session ends. Idempotent: the kept join is consumed. A
    /// commit that got no answer at all does not come here (the fact may
    /// exist; cleanup bounds that).
    fn close_rejected_retained_commit(&mut self, leg: &LegId) {
        // One commit is in flight per session, so whatever is kept belongs to
        // this refusal.
        let Some((_promised_leg, join)) = self.reported_retained_commit.take() else {
            return;
        };
        warn!(session_id = %self.id, %leg,
              "Retained transfer commit refused by the retained participant — closing the retained consultation outcome");
        self.emit_consultation_outcome(&join, None);
    }

    /// Execute the retained-transfer commit duty on this session's room leg
    /// (consult side: `run_transfer_room_fallback` calls this directly when
    /// the REFER rode the consult dialog). Report the retained consultation
    /// outcome — only when the commit can actually be armed — and deliver the
    /// commit UPDATE toward the retained leg's registration node. The handset
    /// presentation marker rides the same UPDATE regardless of arming.
    pub(super) fn run_retained_commit(
        &mut self,
        leg: &LegId,
        root_session_id: String,
        direction: crate::call::DialDirection,
        transferor_agent: Option<String>,
        original_parties: Option<crate::rwi::RootCallInfo>,
    ) {
        use crate::call::session_id::{ATTENDED_COMMIT_HEADER, normalize_custom};
        use rsipstack::sip::Header;

        let direction = direction.to_string();
        let mut headers = vec![Header::UserToUser("consult-state=talk".into())];
        // Whether the retained outcome was actually reported for this leg —
        // only then does a refused commit have a promise to close.
        let mut promised = false;
        if self.legs.get(leg).is_some_and(|leg| leg.remote_registered) {
            // Arm the cross-node commit FIRST: the retained outcome is a
            // promise that the handoff fact (`call_transfer_retained`) will
            // follow, so it must only be reported for a commit that actually
            // went out armed (production 2026-11-26: the outcome fired while
            // the commit header was silently omitted and CCF waited forever
            // for the handoff fact). The dispatcher owns the room, but the
            // registration node owns the agent leg and its lifecycle events.
            if let (Some(root), Some(consult), Some(transferor)) = (
                normalize_custom(&root_session_id),
                normalize_custom(self.meta.consult_session_id.as_deref()
                    .unwrap_or(&self.context.session_id)),
                transferor_agent.as_deref().and_then(normalize_custom),
            ) {
                let mut commit = format!("{root};{consult};{direction};{transferor}");
                if let Some(parties) = original_parties.as_ref() {
                    commit.push(';');
                    commit.push_str(&serde_json::json!(parties).to_string());
                }
                headers.push(Header::Other(ATTENDED_COMMIT_HEADER.into(), commit));
                promised = self.report_retained_consultation(
                    leg, &root_session_id, &direction, transferor_agent.as_deref(),
                    original_parties.as_ref(),
                );
            } else {
                warn!(
                    session_id = %self.id, %leg,
                    "Retained transfer commit cannot be armed (root/consult/transferor normalization failed) — outcome suppressed, presentation marker only"
                );
            }
        } else if let Some((agent, _)) = self.conference_leg_agent() {
            self.commit_retained_transfer(leg.clone(), crate::rwi::proto::RetainedTransfer {
                root_session_id,
                direction,
                agent_id: agent,
                root: original_parties,
            }, transferor_agent);
        }
        let update = self.send_mid_dialog_request_to_leg(
            leg, rsipstack::sip::Method::Update, headers, None,
        );
        let session_id = self.id.clone();
        let context_session_id = self.context.session_id.clone();
        let leg_id = leg.clone();
        let cmd_tx = self.cmd_tx.clone();
        // The transaction owns its dialog and must leave this
        // session free to handle hold and hangup commands.
        crate::utils::spawn(async move {
            match update.await {
                Ok(Some(response)) if (200..300).contains(&response.status_code.code()) => {}
                Ok(Some(response)) if promised => {
                    // The registration node refused the commit: it never armed
                    // the handoff fact, so the retained outcome reported for
                    // this leg would leave its consumer waiting for that fact
                    // for the life of the call. Close the promise inside the
                    // actor, which kept the data join. An unanswered commit
                    // does not come here (the fact may exist).
                    warn!(
                        %session_id,
                        leg_id = %leg_id,
                        status = response.status_code.code(),
                        "Attended transfer commit refused by the retained participant — closing the retained outcome"
                    );
                    Self::send_or_log_cmd(
                        &cmd_tx,
                        CallCommand::RetainedCommitRejected { leg: leg_id },
                        "retained commit rejected",
                        &context_session_id,
                    );
                }
                result => {
                    warn!(
                        %session_id,
                        leg_id = %leg_id,
                        direction = "pbx_to_peer",
                        status = ?result.as_ref().ok().and_then(|r| r.as_ref()).map(|r| r.status_code.code()),
                        error = ?result.err(),
                        "Failed to deliver attended transfer commit to the retained participant"
                    );
                }
            }
        });
    }

    fn set_root_session_id(&mut self, root: String) {
        self.meta.root_session_id = Some(root.clone());
        // Keep the correlation facts on the call span in sync with the new
        // root (no-op when the span was never tracked).
        if let Some(field) = self
            .call_span
            .metadata()
            .and_then(|meta| meta.fields().field("traceid"))
        {
            self.call_span.record(&field, root.clone());
        }
        if let Some(gw) = &self.server.rwi_gateway {
            let gw = gw.read();
            let mut meta = gw
                .meta_store
                .get_sync(&self.context.session_id)
                .unwrap_or_default();
            meta.session_id = Some(root);
            gw.meta_store.insert(self.context.session_id.clone(), meta);
        }
    }

    /// Resolve the agent id for a queue agent-leg event.
    ///
    /// Prefers the user-part of the leg's endpoint URI **when the agent
    /// registry confirms it is a registered agent** — sequential fallback
    /// dials a different agent than the session-level `resolved_agent_id`,
    /// which stays pinned to the first resolved agent. Legs dialed through
    /// WebRTC contacts carry temp user parts that are NOT agent ids, so an
    /// unvalidated user-part (or a missing registry) falls back to the
    /// session-level value.
    async fn leg_agent_id(&self, agent_uri: Option<&str>) -> Option<String> {
        self.resolve_leg_agent_id(agent_uri, self.pinned_agent_id())
            .await
    }

    async fn resolve_leg_agent_id(
        &self,
        agent_uri: Option<&str>,
        fallback: Option<String>,
    ) -> Option<String> {
        let user = agent_uri
            .and_then(Self::uri_user_part)
            .filter(|u| Some(u.as_str()) != fallback.as_deref());
        match (user, &self.server.agent_registry) {
            (Some(user), Some(registry)) => {
                if registry.get_agent(&user).await.is_some() {
                    Some(user)
                } else {
                    fallback
                }
            }
            _ => fallback,
        }
    }
    fn extract_sdp(body: &[u8]) -> Option<String> {
        if body.is_empty() {
            None
        } else {
            Some(String::from_utf8_lossy(body).to_string())
        }
    }

    fn sdp_headers() -> Vec<rsipstack::sip::Header> {
        vec![rsipstack::sip::Header::ContentType(
            "application/sdp".into(),
        )]
    }

    async fn send_mid_dialog_request_to_side(
        &mut self,
        side: DialogSide,
        method: rsipstack::sip::Method,
        headers: Vec<rsipstack::sip::Header>,
        body: Option<Vec<u8>>,
    ) -> Result<Option<rsipstack::sip::Response>> {
        let leg_id = match side {
            DialogSide::Caller => LegId::from("caller"),
            DialogSide::Callee => LegId::from("callee"),
        };
        self.send_mid_dialog_request_to_leg(&leg_id, method, headers, body)
            .await
    }

    fn send_mid_dialog_request_to_leg(
        &self,
        leg_id: &LegId,
        method: rsipstack::sip::Method,
        headers: Vec<rsipstack::sip::Header>,
        body: Option<Vec<u8>>,
    ) -> impl Future<Output = Result<Option<rsipstack::sip::Response>>> + Send + 'static + use<> {
        let dialog = if leg_id.as_str() == "caller" {
            self.caller_dialog.clone().map(Dialog::Invite)
        } else {
            self.legs.get_dialog(leg_id).cloned()
        }
        .or_else(|| {
            (leg_id.as_str() == "callee")
                .then(|| {
                    self.callee_dialogs
                        .iter()
                        .find_map(|entry| self.server.dialog_layer.get_dialog(entry.key()))
                })
                .flatten()
        })
        .ok_or_else(|| anyhow!("No dialog found for leg {}", leg_id));

        async move {
            let mut dialog = dialog?;
            tokio::time::timeout(Self::MID_DIALOG_TIMEOUT, async {
                match (method, &mut dialog) {
                    (rsipstack::sip::Method::Invite, Dialog::Invite(d)) => d
                        .reinvite(Some(headers), body)
                        .await
                        .map_err(|e| anyhow!("re-INVITE failed: {}", e)),
                    (rsipstack::sip::Method::Update, Dialog::Invite(d)) => d
                        .update(Some(headers), body)
                        .await
                        .map_err(|e| anyhow!("UPDATE failed: {}", e)),
                    (other, _) => Err(anyhow!("Dialog does not support {} request", other)),
                }
            })
            .await
            .map_err(|_| {
                anyhow!(
                    "mid-dialog request timed out after {}s",
                    Self::MID_DIALOG_TIMEOUT.as_secs()
                )
            })?
        }
    }

    async fn relay_signaling_only_offer(
        &mut self,
        side: DialogSide,
        method: rsipstack::sip::Method,
        offer_sdp: &str,
    ) -> Result<(StatusCode, Option<String>)> {
        let target_side = match side {
            DialogSide::Caller => DialogSide::Callee,
            DialogSide::Callee => DialogSide::Caller,
        };
        let headers = Self::sdp_headers();

        // Bypass relay assumes both legs negotiated the same transport style.
        // That does not hold when the legs were negotiated differently (e.g.
        // the initial INVITE was regenerated as WebRTC for a WS callee while
        // the caller's session is RTP): forwarding the offer verbatim sends
        // the peer a style it must reject with 488. Regenerate the offer in
        // the target leg's own style, translating the requested direction.
        let target_leg = match target_side {
            DialogSide::Callee => LegId::from("callee"),
            DialogSide::Caller => LegId::from("caller"),
        };
        let offer_body = if method == rsipstack::sip::Method::Invite
            && Self::offer_is_webrtc(offer_sdp)
                != self
                    .sdp_for_side_with_direction(&target_leg, "sendrecv")
                    .map(|ref sdp| Self::offer_is_webrtc(sdp))
                    .unwrap_or(Self::offer_is_webrtc(offer_sdp))
        {
            let direction = Self::cross_leg_direction(offer_sdp);
            info!(
                session_id = %self.id,
                offer_webrtc = Self::offer_is_webrtc(offer_sdp),
                %direction,
                "re-INVITE offer style mismatch across legs; regenerating in target leg style"
            );
            self.sdp_for_side_with_direction(&target_leg, direction)?
        } else {
            offer_sdp.to_string()
        };

        let response = self
            .send_mid_dialog_request_to_side(
                target_side,
                method.to_owned(),
                headers,
                Some(offer_body.as_bytes().to_vec()),
            )
            .await?
            .ok_or_else(|| anyhow!("{} timed out", method))?;

        let status = response.status_code.clone();
        let answer_sdp = Self::extract_sdp(response.body());

        // Persist the relayed negotiation on success, mirroring what the
        // initial INVITE flow stores. Without this, session-timer refreshes
        // re-INVITE each leg with the ORIGINAL offer/answer — silently
        // un-holding a leg whose direction was rewritten by a relayed hold.
        if status.kind() == rsipstack::sip::status_code::StatusCodeKind::Successful {
            match target_side {
                DialogSide::Callee => {
                    self.media.callee_offer = Some(offer_body);
                    if let Some(ref answer) = answer_sdp {
                        self.media.callee_answer_sdp = Some(answer.clone());
                    }
                }
                DialogSide::Caller => {
                    self.media.caller_offer = Some(offer_body);
                    if let Some(ref answer) = answer_sdp {
                        self.media.answer = Some(answer.clone());
                    }
                }
            }
        }

        Ok((status, answer_sdp))
    }

    /// Negotiate a video m-line with the opposite anchored leg before
    /// answering a re-INVITE that adds video. The outgoing SDP is generated by
    /// that leg's own PeerConnection, so it advertises RustPBX's transport
    /// addresses rather than leaking the source endpoint's addresses through
    /// the B2BUA.
    async fn negotiate_added_video_with_peer(
        &mut self,
        source_leg_id: &LegId,
        target_leg_id: &LegId,
        method: rsipstack::sip::Method,
        offered_caps: &[rustrtc::VideoCapability],
    ) -> Result<Vec<rustrtc::VideoCapability>> {
        if offered_caps.is_empty() {
            return Ok(Vec::new());
        }
        let target_leg = self
            .media_leg(target_leg_id)
            .ok_or_else(|| anyhow!("opposite media leg is unavailable for video re-INVITE"))?;

        // Only a BUNDLE destination needs globally unique audio/video payload
        // types. Plain RTP has separate audio and video sockets, so preserving
        // an offered PT such as 96 on both m-lines is valid and avoids a
        // needless PT change during a SIP re-INVITE.
        let mut target_video_caps = offered_caps.to_vec();
        if MediaTransport::from_rtc_config(&target_leg.pc().config()) == MediaTransport::WebRtc {
            let occupied_audio_payload_types = target_leg
                .pc()
                .config()
                .media_capabilities
                .as_ref()
                .into_iter()
                .flat_map(|capabilities| capabilities.audio.iter())
                .map(|capability| capability.payload_type);
            MediaNegotiator::remap_bundle_video_payload_types(
                &mut target_video_caps,
                occupied_audio_payload_types,
            )?;
        }
        let source_target_video_caps: Vec<_> = offered_caps
            .iter()
            .cloned()
            .zip(target_video_caps.iter().cloned())
            .collect();

        crate::media::leg::ensure_video_sender_for_pc(target_leg.pc(), &target_video_caps[0])?;
        if let Some(transceiver) = target_leg
            .pc()
            .get_transceivers()
            .into_iter()
            .find(|transceiver| transceiver.kind() == rustrtc::MediaKind::Video)
        {
            transceiver.set_direction(rustrtc::TransceiverDirection::SendRecv);
        }
        let generated_offer = target_leg.prepare_offer().await?;
        let mut target_offer_sdp = MediaNegotiator::rewrite_video_capabilities(
            rustrtc::SdpType::Offer,
            &generated_offer.to_sdp_string(),
            &target_video_caps,
        )
        .map_err(|error| anyhow!("failed to build opposite-leg video offer: {error}"))?;

        // A video-only change must not reorder or expand the already selected
        // audio codec. Keep the target leg's current audio and DTMF entries.
        if let Some(profile) = target_leg.negotiated() {
            let mut selected_audio = Vec::new();
            if let Some(audio) = profile.audio {
                selected_audio.push(audio.to_codec_info());
            }
            if let Some(dtmf) = profile.dtmf {
                selected_audio.push(dtmf.to_codec_info());
            }
            if !selected_audio.is_empty()
                && let Some(rewritten) =
                    crate::media::negotiate::MediaNegotiator::rewrite_sdp_codec_list(
                        &target_offer_sdp,
                        &selected_audio,
                    )
            {
                target_offer_sdp = rewritten;
            }
        }

        let target_offer = Self::parse_sdp(
            rustrtc::SdpType::Offer,
            &target_offer_sdp,
            "opposite-leg video re-INVITE offer",
        )?;
        let offered_codec_names: Vec<_> = offered_caps
            .iter()
            .map(|cap| cap.codec_name.as_str())
            .collect();
        info!(
            session_id = %self.id,
            %source_leg_id,
            %target_leg_id,
            codecs = ?offered_codec_names,
            "propagating added video to opposite anchored leg"
        );
        let response = self
            .send_mid_dialog_request_to_leg(
                target_leg_id,
                method,
                Self::sdp_headers(),
                Some(target_offer_sdp.as_bytes().to_vec()),
            )
            .await?
            .ok_or_else(|| anyhow!("opposite-leg video re-INVITE timed out"))?;

        if response.status_code.kind() != rsipstack::sip::status_code::StatusCodeKind::Successful {
            warn!(
                session_id = %self.id,
                %target_leg_id,
                status = %response.status_code,
                "opposite leg rejected video re-INVITE"
            );
            return Ok(Vec::new());
        }
        let peer_answer_sdp = Self::extract_sdp(response.body())
            .ok_or_else(|| anyhow!("opposite-leg video re-INVITE returned no SDP"))?;
        // The peer answers the target-leg offer and therefore echoes the
        // target-leg PT. Return the paired source capability when building the
        // source-leg answer, so a non-BUNDLE PT such as 96 remains 96 even when
        // the WebRTC target had to advertise it as 97.
        let peer_accepted_video = MediaNegotiator::extract_video_codecs(&peer_answer_sdp);
        let accepted_caps: Vec<_> = source_target_video_caps
            .iter()
            .filter(|(_, target_cap)| {
                peer_accepted_video.iter().any(|accepted_cap| {
                    accepted_cap.payload_type == target_cap.payload_type
                        && accepted_cap
                            .name
                            .eq_ignore_ascii_case(&target_cap.codec_name)
                        && accepted_cap.clock_rate == target_cap.clock_rate
                })
            })
            .map(|(source_cap, _)| source_cap.clone())
            .collect();
        let accepted_codec_names: Vec<_> = accepted_caps
            .iter()
            .map(|cap| cap.codec_name.as_str())
            .collect();
        info!(
            session_id = %self.id,
            %target_leg_id,
            codecs = ?accepted_codec_names,
            "opposite anchored leg answered added-video negotiation"
        );

        // Commit the prepared local offer only after the peer accepted it. A
        // rejection therefore leaves rustrtc in Stable instead of requiring a
        // rollback (which it does not support).
        target_leg
            .pc()
            .set_local_description(target_offer)
            .map_err(|error| anyhow!("failed to commit opposite-leg video offer: {error}"))?;
        target_leg
            .apply_sdp(&peer_answer_sdp, rustrtc::SdpType::Answer)
            .await?;
        target_leg.refresh_observer();

        self.legs
            .set_video_state(target_leg_id, !accepted_caps.is_empty());
        self.legs
            .set_answer(target_leg_id.clone(), peer_answer_sdp.clone());
        match target_leg_id.as_str() {
            "caller" => {
                self.media.caller_offer = Some(peer_answer_sdp);
                self.media.answer = Some(target_offer_sdp);
            }
            "callee" => {
                self.media.callee_offer = Some(target_offer_sdp);
                self.media.callee_answer_sdp = Some(peer_answer_sdp);
            }
            _ => {}
        }

        Ok(accepted_caps)
    }

    fn parse_sdp(
        sdp_type: rustrtc::SdpType,
        sdp: &str,
        context: &str,
    ) -> anyhow::Result<rustrtc::SessionDescription> {
        rustrtc::SessionDescription::parse(sdp_type, sdp)
            .map_err(|e| anyhow::anyhow!("Failed to parse {} SDP: {}", context, e))
    }

    /// RFC 7989 Session-ID local-uuid to stamp on outgoing legs.
    ///
    /// Prefers the inherited root and falls back to the local session ID.
    /// Consultations carry any additional IDs in separate peer headers.
    /// `None` for
    /// P2P flows (`session_id_enabled == false`) or non-UUID-shaped legacy
    /// ids, which keep relying on the UUI (RFC 7433) correlation channel.
    fn session_id_for_outgoing_leg(&self) -> Option<String> {
        self.session_id_raw_candidate()
            .as_deref()
            .and_then(crate::call::session_id::normalize_inherited)
    }

    /// Raw (non-hex-gated) session id candidate for OUTGOING custom
    /// correlation headers — same precedence as
    /// [`session_id_for_outgoing_leg`], but the value may be any safe
    /// string (the trunk header channel carries `normalize_custom` values
    /// verbatim).
    fn session_id_raw_candidate(&self) -> Option<String> {
        if !self.context.dialplan.session_id_enabled {
            return None;
        }
        // External consultation remains a separate local call until REFER.
        // Its first trunk INVITE already needs the verified parent's root.
        if let Some(parent) = self
            .extensions
            .read()
            .get::<crate::proxy::proxy_call::session_hooks::VerifiedConsultationParent>()
        {
            return Some(parent.root_session_id.clone());
        }
        Some(
            self.meta
                .root_session_id
                .clone()
                .or_else(|| self.context.dialplan.session_id.clone())
                .unwrap_or_else(|| self.context.session_id.clone()),
        )
    }

    /// Stamp the outbound trunk's session-id correlation header
    /// (`session_id_header`, falling back to the global default) with the
    /// logical-call ROOT id.
    ///
    /// `trunk` is the route-table-selected target trunk when known. Without
    /// one, the destination host:port is matched against configured trunk
    /// destinations (route-disabled / legacy direct dials). Internal targets
    /// never match a trunk destination, so agent/registration legs stay
    /// header-free. A header already forwarded from the original INVITE is
    /// replaced when it differs — the peer must see the retained root, not a
    /// stale value.
    async fn stamp_outbound_correlation_header(
        &self,
        headers: &mut Vec<rsipstack::sip::Header>,
        trunk: Option<&str>,
        target: &crate::call::Location,
        callee_uri: &rsipstack::sip::Uri,
    ) {
        let Some(root) = self.session_id_raw_candidate() else {
            return;
        };
        let Some(root) = crate::call::session_id::normalize_custom(&root) else {
            tracing::warn!(
                session_id = %self.id,
                value = %root,
                "outbound session-id correlation value is not wire-safe; skipping header"
            );
            return;
        };
        let header_name = self
            .server
            .outbound_session_id_header(trunk, target, callee_uri)
            .await;
        if let Some(name) = header_name {
            crate::call::session_id::set_correlation_header(headers, &name, &root);
        }
    }

    /// True when the inbound request arrived from a configured cluster peer.
    ///
    /// Gate for the UUI `leg=` dial-intent marker: the marker changes this
    /// node's event lifecycle (suppresses the duplicate `call_created` /
    /// `call_answered` of a child-leg session), so only peers may set it —
    /// an external INVITE carrying a planted header must keep the regular
    /// lifecycle. Mirrors the `X-CC-Recording-Delivery` trust model
    /// (`screen_pop_context`).
    pub(crate) fn from_cluster_peer(
        server: &SipServerRef,
        cookie: &crate::call::TransactionCookie,
    ) -> bool {
        cookie
            .get_extension::<crate::call::CallerPeerContext>()
            .and_then(|peer| peer.0.parse::<std::net::SocketAddr>().ok())
            .is_some_and(|peer| server.cluster_peer_ips.contains(&peer.ip()))
    }

    fn remote_seat_release(&self) -> Option<crate::rwi::event::SeatTransferRelease> {
        use base64::Engine as _;

        if self.meta.child_leg_role.as_deref() != Some("agent") {
            return None;
        }
        let (request, source) = self.caller_dialog.as_ref()?.remote_termination_request()?;
        let source: std::net::IpAddr = source?.addr.host.try_into().ok()?;
        if !self.server.cluster_peer_ips.contains(&source) {
            return None;
        }
        let mut facts = request.headers.iter().filter_map(|header| match header {
            rsipstack::sip::Header::Other(name, value) if name.eq_ignore_ascii_case(SEAT_RELEASE_HEADER) => {
                Some(value.trim())
            }
            _ => None,
        });
        let encoded = facts.next()?;
        if facts.next().is_some() {
            return None;
        }
        let data = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encoded).ok()?;
        let release: crate::rwi::event::SeatTransferRelease = serde_json::from_slice(&data).ok()?;
        // The dispatch node built the release from ITS transferor leg; accept
        // it only for this logical call and this agent. Anything else keeps
        // the plain hangup (the real reason is never replaced by a guess).
        if self.meta.root_session_id.as_deref() != Some(release.root_session_id.as_str())
            || self.pinned_agent_id().as_deref() != Some(release.source_agent_id.as_str())
        {
            return None;
        }
        Some(release)
    }

    /// Commit the seat-transfer release at the transfer-success edge: build
    /// the object from already-obtained session facts, stash it for the
    /// transferor leg's own hangup, and return it for the transfer callback.
    /// Only an agent-attributed transferor leg is a seat transfer — IVR /
    /// queue-initiated hand-offs have no seat to release.
    pub(super) fn commit_seat_transfer(
        &self,
        transferor_leg: &LegId,
        transfer: &crate::rwi::CallTransferred,
    ) -> Option<crate::rwi::event::SeatTransferRelease> {
        let leg = self.legs.get(transferor_leg)?;
        let agent_id = leg.agent_id.clone().filter(|id| !id.is_empty())?;
        let target = transfer.transfer_target.clone()?;
        let target_type = transfer.transfer_target_type.clone()?;
        let release = crate::rwi::event::SeatTransferRelease {
            operation_id: uuid::Uuid::new_v4(),
            root_session_id: self.root_session_id_str(),
            source_leg_uid: leg.lifecycle_id,
            source_leg_id: transferor_leg.to_string(),
            source_agent_id: agent_id,
            target_type,
            target,
            committed_at: chrono::Utc::now(),
        };
        self.extensions.write().insert(PendingSeatTransferRelease {
            leg_id: transferor_leg.clone(),
            lifecycle_id: leg.lifecycle_id,
            release: release.clone(),
        });
        Some(release)
    }

    /// Consume the stashed seat release when the named leg reports its
    /// leg-scoped hangup. The lifecycle guard keeps a re-dialed leg in the
    /// same slot from inheriting a previous instance's release; a session
    /// -scoped event (no leg id) or another leg's teardown never matches.
    fn take_pending_seat_release(
        &self,
        leg_id: Option<&str>,
    ) -> Option<crate::rwi::event::SeatTransferRelease> {
        let mut extensions = self.extensions.write();
        let pending = extensions.get::<PendingSeatTransferRelease>()?;
        if pending.leg_id.as_str() != leg_id? {
            return None;
        }
        if let Some(leg) = self.legs.get(&pending.leg_id)
            && leg.lifecycle_id != pending.lifecycle_id
        {
            return None;
        }
        let release = pending.release.clone();
        extensions.remove::<PendingSeatTransferRelease>();
        Some(release)
    }

    fn remote_blind_release(&self) -> Option<crate::rwi::event::BlindTransferRelease> {
        use base64::Engine as _;

        if self.meta.child_leg_role.as_deref() != Some("agent") {
            return None;
        }
        let (request, source) = self.caller_dialog.as_ref()?.remote_termination_request()?;
        let source: std::net::IpAddr = source?.addr.host.try_into().ok()?;
        if !self.server.cluster_peer_ips.contains(&source) {
            return None;
        }
        let mut facts = request.headers.iter().filter_map(|header| match header {
            rsipstack::sip::Header::Other(name, value) if name.eq_ignore_ascii_case(BLIND_RELEASE_HEADER) => {
                Some(value.trim())
            }
            _ => None,
        });
        let encoded = facts.next()?;
        if facts.next().is_some() {
            return None;
        }
        let data = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encoded).ok()?;
        let release: crate::rwi::event::BlindTransferRelease = serde_json::from_slice(&data).ok()?;
        let root = release.root.as_str();
        let agent = self.pinned_agent_id()?;
        if self.meta.root_session_id.as_deref() != Some(root)
            || release.event["call_id"] != root || release.event["session_id"] != root
            || release.event["agent_id"] != agent || release.event["transfer_source"]["agent_id"] != agent
        {
            return None;
        }
        Some(release)
    }

    fn stamp_peer_consultation_ids(
        &self,
        headers: &mut Vec<rsipstack::sip::Header>,
        route_via_home_proxy: bool,
    ) -> Option<(String, String)> {
        use crate::call::session_id::{
            CONSULT_PARENT_HEADER, CONSULT_SESSION_HEADER, normalize_custom, set_correlation_header,
        };

        // Keep existing Session-ID and UUI for older receivers and transfer
        // queries. Only another configured PBX receives the additional IDs.
        headers.retain(|header| {
            !header.name().eq_ignore_ascii_case(CONSULT_PARENT_HEADER)
                && !header.name().eq_ignore_ascii_case(CONSULT_SESSION_HEADER)
        });
        if route_via_home_proxy
            && let Some(parent) = self.meta.consult_parent_session_id.as_deref().and_then(normalize_custom)
            && let Some(child) = normalize_custom(
                self.meta.consult_session_id.as_deref().unwrap_or(&self.context.session_id),
            )
            && parent != child
        {
            set_correlation_header(headers, CONSULT_PARENT_HEADER, &parent);
            set_correlation_header(headers, CONSULT_SESSION_HEADER, &child);
            return Some((parent, child));
        }
        None
    }

    fn stamp_agent_consultation_data_join(
        &mut self,
        headers: &mut Vec<rsipstack::sip::Header>,
        route_via_home_proxy: bool,
        purpose: Option<crate::call::domain::LegPurpose>,
        call_id: &str,
    ) -> Option<rsipstack::sip::Param> {
        let consultation_ids = self.stamp_peer_consultation_ids(headers, route_via_home_proxy);
        if matches!(purpose, Some(crate::call::domain::LegPurpose::Agent))
            && let Some(origin) = self.routed_consultation_origin.as_ref()
            && let Some((parent, child)) = consultation_ids
        {
            let join = self.routed_consultation_data_join.get_or_insert_with(|| {
                let initial = self.caller_dialog.as_ref().map(|dialog| dialog.initial_request());
                RoutedConsultationDataJoin {
                    parent_session_id: parent,
                    session_id: child,
                    originating_agent_id: origin.agent_id.clone(),
                    peer_dialog_ids: HashSet::new(),
                    sip_headers: Self::routed_sip_headers(
                        &self.context,
                        initial.as_ref().unwrap_or(&self.context.dialplan.original),
                    ),
                }
            });
            join.peer_dialog_ids.insert(call_id.to_owned());
            return Some(rsipstack::sip::Param::Other(
                crate::call::session_id::CONSULT_DATA_JOIN_PARAM.into(), None,
            ));
        }
        None
    }

    async fn build_target_invite_option(
        &mut self,
        target: &crate::call::Location,
        leg_id_override: Option<&str>,
        transfer_headers: Option<&HashMap<String, String>>,
    ) -> Result<
        // Returns (invite_option, callee_uri, call_id, routed_via_home_proxy).
        // The flag is true when the INVITE is routed to the target's remote
        // `home_proxy` — the registration lives on another cluster node, so
        // this node must not stamp `leg_role` on this leg's events.
        (
            rsipstack::dialog::invitation::InviteOption,
            rsipstack::sip::Uri,
            String,
            bool,
        ),
        CalleeError,
    > {
        let caller = self.context.dialplan.caller.clone().ok_or_else(|| {
            into_callee_err(
                &rsipstack::sip::StatusCode::ServerInternalError,
                Some("No caller in dialplan".to_string()),
            )
        })?;
        let validated_transfer_headers = transfer_headers
            .map(Self::validate_transfer_headers)
            .transpose()
            .map_err(|reason| {
                warn!(
                    session_id = %self.context.session_id,
                    header_count = transfer_headers.map_or(0, HashMap::len),
                    reason = %reason,
                    "Rejected transfer headers"
                );
                into_callee_err(&rsipstack::sip::StatusCode::BadRequest, Some(reason))
            })?
            .unwrap_or_default();

        let cluster_enabled = !self.server.cluster_peer_ips.is_empty();
        let self_ident = self.self_ident_addr();
        // REFER-Replaces replacement leg: NEVER route via the target's home
        // proxy. The home-proxy hop terminates the INVITE on the peer node,
        // whose Replaces gate keys sessions on ITS registry — the replaced
        // session is homed HERE (the takeover node), so the peer gate 481s
        // the replacement before the target UA ever sees it (that 481 is
        // what forced the replacement into the conference-room fallback).
        // Direct-to-registration routing carries the Replaces header to the
        // target UA itself, whose own dialog matches (RFC 3891 auto-answer).
        let refer_replaces_ctx = self
            .context
            .dialplan
            .extensions
            .get::<crate::call::ReferReplacesContext>()
            .cloned()
            // Delegated takeover: the gate rides the context on the
            // transaction cookie before the dialplan exists.
            .or_else(|| {
                self.context
                    .cookie
                    .with_extensions(|ext| ext.get::<crate::call::ReferReplacesContext>().cloned())
                    .flatten()
            });
        let consult_owner = refer_replaces_ctx
            .as_ref()
            .and_then(|context| context.consult_owner.as_ref());
        let route_via_home_proxy = consult_owner.is_some()
            || (refer_replaces_ctx.as_ref().is_none_or(|context| context.target_via_registration_home)
                && Self::route_via_home_proxy(target, cluster_enabled, self_ident.as_ref()));
        let mut callee_uri = Self::resolve_outbound_callee_uri(target, route_via_home_proxy);
        if let Some(owner) = consult_owner {
            callee_uri.host_with_port = owner.clone();
            callee_uri.scheme = Some(rsipstack::sip::Scheme::Sip);
            callee_uri.params.retain(|param| !matches!(param, rsipstack::sip::Param::Transport(_)));
        }

        let mut headers: Vec<rsipstack::sip::Header> =
            vec![rsipstack::sip::headers::MaxForwards::from(self.context.max_forwards).into()];

        if let Some(replaces) = &refer_replaces_ctx {
            headers.push(rsipstack::sip::Header::Other(
                "Replaces".into(),
                replaces.header.clone(),
            ));
        }

        if route_via_home_proxy {
            debug!(session_id = %self.id,
                session_id = %self.context.session_id,
                %callee_uri,
                "Routing via home_proxy request URI without self-referencing Record-Route"
            );
        }

        let default_expires = self
            .server
            .proxy_config
            .load()
            .session_expires
            .unwrap_or(crate::proxy::proxy_call::session_timer::DEFAULT_SESSION_EXPIRES);
        if self
            .server
            .proxy_config
            .load()
            .session_timer_mode()
            .is_enabled()
        {
            headers.extend(
                crate::proxy::proxy_call::session_timer::build_default_session_timer_headers(
                    default_expires,
                    crate::proxy::proxy_call::session_timer::MIN_MIN_SE,
                ),
            );
        }

        if let Some(target_headers) = &target.headers {
            headers.extend(
                target_headers
                    .iter()
                    .filter(|header| {
                        if target.registered_aor.is_none() {
                            return true;
                        }

                        let name = header.name();
                        // Cross-node hop: the peer node keys the Replaces
                        // dialog's session handle on THIS node and 481s a
                        // Replaces-bearing INVITE before it reaches the UA.
                        if route_via_home_proxy
                            && name.eq_ignore_ascii_case("Replaces")
                        {
                            return false;
                        }
                        let is_content_header = name
                            .get(..8)
                            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("Content-"));

                        !is_content_header
                            && ![
                                "Via",
                                "From",
                                "To",
                                "Call-ID",
                                "CSeq",
                                "Contact",
                                "Route",
                                "Record-Route",
                                "Authorization",
                                "Proxy-Authorization",
                                "User-Agent",
                                "Expires",
                                "Min-Expires",
                                "Path",
                                "Service-Route",
                                "Max-Forwards",
                            ]
                            .iter()
                            .any(|excluded| name.eq_ignore_ascii_case(excluded))
                    })
                    .cloned(),
            );
        }

        // The offer capability must survive a trusted home-proxy hop even
        // when ordinary trunk headers are not passed through.
        if Self::from_cluster_peer(&self.server, &self.context.cookie) {
            if let Some(token) =
                crate::call::sip::ring_timeout_offer(&self.context.dialplan.original.headers.0)
            {
                if crate::call::sip::ring_timeout_offer(&headers).is_none() {
                    headers.push(rsipstack::sip::Header::Other(
                        "Call-Info".into(),
                        format!("<{token}>;purpose=ring-timeout"),
                    ));
                }
            }
        }
        let passthrough_rule = match self.context.dialplan.header_passthrough.clone() {
            Some(rule) => Some(rule),
            None => {
                self.server
                    .header_passthrough_for(target, false, &callee_uri, None)
                    .await
            }
        };
        if passthrough_rule.is_none() {
            // No trunk rule resolved: any custom header on the original
            // request is dropped from this leg — surface that, field loss on
            // dial-out metadata is exactly the class of bug that is brutal
            // to debug from CDRs alone.
            let dropped: Vec<String> = self
                .context
                .dialplan
                .original
                .headers
                .0
                .iter()
                .filter(|h| crate::call::Dialplan::should_forward_header(h))
                .map(|h| h.name().to_string())
                .collect();
            if !dropped.is_empty() {
                warn!(
                    session_id = %self.id,
                    session_id = %self.context.session_id,
                    header_count = dropped.len(),
                    headers = ?dropped,
                    "outbound leg drops original custom headers (destination trunk has no header_passthrough rule)"
                );
            }
        }
        if let Some(rule) = &passthrough_rule {
            let selected = crate::call::Dialplan::select_passthrough_headers(
                &self.context.dialplan.original.headers.0,
                &headers,
                rule,
            );
            headers.extend(selected);
            // Only an explicit takeover context can carry Replaces onward.
            if route_via_home_proxy && refer_replaces_ctx.is_none() {
                headers.retain(|header| !header.name().eq_ignore_ascii_case("Replaces"));
            }
        }
        if !validated_transfer_headers.is_empty() {
            info!(
                session_id = %self.context.session_id,
                header_count = validated_transfer_headers.len(),
                "Applying transfer headers to outbound INVITE"
            );
            for (name, value) in validated_transfer_headers {
                headers.retain(|header| !header.name().eq_ignore_ascii_case(&name));
                headers.push(rsipstack::sip::Header::Other(name, value));
            }
        }

        let callee_is_webrtc = Self::callee_supports_webrtc(target);
        let leg_id = leg_id_override.unwrap_or("callee");
        let id = LegId::from(leg_id);
        if !self.legs.contains_key(&id) {
            self.legs.insert(id.clone(), Leg::new(id.clone()));
        }
        // The dialed target URI is the leg's endpoint identity — the RFC 3891
        // cross-node takeover resolves the transfer target's dialog by
        // matching this user part (`QueryTransferTargetDialog`), and the peer
        // acceptance rule refuses endpoint-less answers (a fallback answer
        // from an unrelated session on the same logical root poisons the
        // stamp).
        if let Some(leg) = self.legs.get_mut(&id) {
            if leg.endpoint.is_none() {
                leg.endpoint = Some(target.aor.to_string());
            }
        }
        // Record that this dial left for another node's registration — the
        // registration node owns the leg_role attribution for this dialog
        // (same rule as the dynamic-leg path in
        // `initiate_sip_leg_with_deadline`). The leg entry now exists (created
        // just above for fork legs), so the stamp always lands.
        if let Some(leg) = self.legs.get_mut(&id) {
            leg.remote_registered = route_via_home_proxy;
        }
        if route_via_home_proxy {
            debug!(session_id = %self.id,
                session_id = %self.context.session_id,
                %leg_id,
                home_proxy = ?target.home_proxy,
                self_ident = ?self_ident,
                "target leg routed via remote home_proxy: leg_role suppressed on this node"
            );
        }
        // Declare the dial intent on the wire when the leg is agent-facing
        // (pre-stamped purpose, e.g. a blind transfer to a registered agent):
        // the terminator — in a cluster the registration's home node — then
        // treats the dialog as a CHILD LEG of this logical call (lifecycle
        // suppression + `leg_role: "agent"` + `client_ip`), not a new root
        // call. Mirrors `initiate_sip_leg_with_deadline`; an existing CC UUI
        // (queue enricher screen-pop context) is MERGED with the leg param
        // instead of duplicated. Old peers ignore the unknown UUI param.
        if self
            .legs
            .get(&id)
            .is_some_and(|leg| leg.purpose == Some(crate::call::domain::LegPurpose::Agent))
        {
            let mut uui_bag = rsipstack::sip::Headers::default();
            let uui_existing: Vec<_> = headers
                .iter()
                .filter(|h| h.name().eq_ignore_ascii_case(crate::call::uui::UUI_HEADER_NAME))
                .cloned()
                .collect();
            uui_bag.extend(uui_existing);
            let existing = crate::call::uui::extract_cc_uui(&uui_bag);
            let needs_marker = !matches!(existing.as_ref(), Some(uui) if uui.leg.is_some());
            if needs_marker {
                let (base, queue_id, queue_name, skill) = match existing {
                    Some(uui) => (
                        uui.session_id,
                        uui.queue_id,
                        uui.queue_name,
                        uui.skill_group,
                    ),
                    None => (
                        self.session_id_for_outgoing_leg()
                            .unwrap_or_else(|| self.id.0.clone()),
                        None,
                        None,
                        None,
                    ),
                };
                headers.retain(|h| {
                    !h.name().eq_ignore_ascii_case(crate::call::uui::UUI_HEADER_NAME)
                });
                headers.push(crate::call::uui::build_uui_header(
                    &base,
                    queue_id.as_deref(),
                    queue_name.as_deref(),
                    skill.as_deref(),
                    Some("agent"),
                ));
            }
        }
        self.legs.set_transport(
            crate::call::domain::LegId::from(leg_id),
            self.callee_transport_mode(callee_is_webrtc),
        );

        // Parallel-fork legs need their OWN media peer in ANCHORED mode only.
        // In Bypass mode RTP flows endpoint-to-endpoint (no PBX media), so the
        // shared bypass offer is correct — there's no PBX-side latch to race.
        // Creating per-fork peers in Bypass mode would spuriously anchor media
        // and break the bypass path's SDP flow.
        let offer = if leg_id_override.is_some_and(|id| id.starts_with("fork-"))
            && self.media_profile.path == MediaPathMode::Anchored
        {
            self.create_fork_media_offer(target, leg_id)
                .await
                .map_err(|e| {
                    warn!(session_id = %self.id,
                        session_id = %self.context.session_id,
                        leg = leg_id,
                        error = %e,
                        "Failed to create per-fork media offer"
                    );
                    into_callee_err(
                        &StatusCode::ServerInternalError,
                        Some(
                            r#"SIP;cause=500;text="Media resource allocation failed""#.to_string(),
                        ),
                    )
                })?
        } else {
            self.prepare_callee_media_offer(target).await.map_err(|e| {
                warn!(session_id = %self.id,
                    session_id = %self.context.session_id,
                    error = %e,
                    "Failed to prepare callee media offer"
                );
                into_callee_err(
                    &StatusCode::ServerInternalError,
                    Some(r#"SIP;cause=500;text="Media resource allocation failed""#.to_string()),
                )
            })?
        };
        let content_type = offer.as_ref().map(|_| "application/sdp".to_string());

        let contact_uri = self
            .server
            .contact_uri_for_location_with_sip_contact(
                target,
                self.context.dialplan.media.sip_contact.as_ref(),
            )
            .unwrap_or_else(|| caller.clone());

        let callee_call_id = self.context.dialplan.call_id.clone().unwrap_or_else(|| {
            rsipstack::transaction::make_call_id(
                self.server.endpoint.inner.option.callid_suffix.as_deref(),
                self.server.endpoint.inner.option.callid_format,
            )
            .value()
            .to_string()
        });
        self.meta.callee_call_ids.insert(callee_call_id.clone());
        // Resolve the wire form of the session id up front: a native short id
        // is appended to `headers` as a raw Session-ID header (rsipstack's
        // InviteOption.session_id validation only accepts 32 hex chars).
        let peer_reentry = self.extensions.read()
            .get::<crate::proxy::proxy_call::session_hooks::PeerDispatchSessionId>()
            .is_some();
        let outgoing_session_id = if peer_reentry {
            self.meta.root_session_id.as_deref()
                .and_then(crate::call::session_id::normalize_inherited)
        } else {
            self.session_id_for_outgoing_leg()
        };
        if peer_reentry || outgoing_session_id.is_some() {
            // The peer's Session-ID can be a dispatch ID. Emit only the
            // resolved session ID on the new dialog.
            headers.retain(|header| !header.name().eq_ignore_ascii_case("Session-ID"));
        }
        let dial_session_id =
            crate::call::session_id::build_wire_header(outgoing_session_id.as_deref());
        if let Some(header) = dial_session_id.1.clone() {
            headers.push(header);
        }
        if let (Some(root), Some(wire)) =
            (outgoing_session_id.as_deref(), dial_session_id.0.as_deref())
        {
            // RFC padding loses the original length. Carry the root through
            // the existing UUI channel, preserving any supplied CC metadata
            // and leaving unrelated UUI purposes untouched.
            if root != wire
                && !headers.iter().any(|header| {
                    header
                        .name()
                        .eq_ignore_ascii_case(crate::call::uui::UUI_HEADER_NAME)
                        && crate::call::uui::parse_uui(&header.value()).is_some()
                })
            {
                headers.push(crate::call::uui::build_uui_header(
                    root, None, None, None, None,
                ));
            }
        }

        // Trunk-bound legs stamp the configured correlation header with the
        // logical-call ROOT id (verbatim string channel) — closing the round
        // trip for trunk-level `session_id_header` adopters: the value a
        // trunk sent on ingress comes back on egress. The per-target trunk
        // context wins over the session dialplan context (a transfer target
        // may route out a different trunk than the one this session entered
        // on). Without either, a destination matching a configured trunk's
        // next-hop is used (route-disabled / legacy direct dials); internal
        // and agent-bound legs carry no correlation header.
        let target_trunk = target
            .outbound_trunk
            .as_ref()
            .map(|trunk| trunk.name.clone());
        let dialplan_trunk = self
            .context
            .dialplan
            .extensions
            .get::<OutboundTrunkContext>()
            .map(|trunk| trunk.name.clone());
        let _ = self.stamp_peer_consultation_ids(
            &mut headers,
            route_via_home_proxy && refer_replaces_ctx.is_none(),
        );
        self.stamp_outbound_correlation_header(
            &mut headers,
            target_trunk.as_deref().or(dialplan_trunk.as_deref()),
            target,
            &callee_uri,
        ).await;

        // CTI uses the agent leg's SIP Call-ID, including while it is ringing.
        // Register it before either sequential or parallel dialing sends INVITE.
        let registry = &self.server.active_call_registry;
        if let Some(handle) = registry.get_handle(&self.context.session_id) {
            registry.register_call_id(callee_call_id.clone(), handle);
        }
        self.register_dialog_owner(&callee_call_id).await;

        let option = rsipstack::dialog::invitation::InviteOption {
            caller_display_name: self.context.dialplan.caller_display_name.clone(),
            callee: callee_uri.clone(),
            caller: caller.clone(),
            content_type,
            offer,
            destination: if let Some(owner) = consult_owner {
                Some(SipAddr::new(rsipstack::sip::Transport::Udp, owner.clone()))
            } else if route_via_home_proxy {
                None
            } else {
                target.destination.clone()
            },
            credential: target.credential.clone(),
            headers: Some(headers),
            call_id: Some(callee_call_id.clone()),
            // RFC 7989: carry the global session id as the local-uuid so the
            // downstream endpoint/cluster peer can correlate the logical call.
            // P2P flows (session_id_enabled == false) stay header-free.
            // Short native ids ride the raw-header channel instead (see
            // `build_wire_header`).
            session_id: dial_session_id.0,
            contact: contact_uri,
            ..Default::default()
        };

        // B-leg SIP destination for the CDR `calleePeer` field. Stashed here
        // at dial time because cleanup() clears the leg dialogs before
        // reporting. Last dial wins. Bare `ip:port` (SipAddr's Display would
        // add a transport prefix). When the target carries no explicit
        // destination (URI-routed leg), the INVITE goes to the request-URI
        // host — use it (exact for IP-literal hosts like trunks).
        self.meta.callee_peer = option
            .destination
            .as_ref()
            .map(|d| d.addr.to_string())
            .or_else(|| Some(callee_uri.host_with_port.to_string()));

        Ok((option, callee_uri, callee_call_id, route_via_home_proxy))
    }

    fn update_snapshot_cache(&self) {
        let callee_dialogs: Vec<DialogId> = self
            .callee_dialogs
            .iter()
            .map(|entry| entry.key().clone())
            .collect();

        let snapshot = SessionSnapshot {
            id: self.id.clone(),
            state: self.state,
            leg_count: self.legs.len(),
            bridge_active: self.bridge.active,
            media_path: self.media_profile.path,
            answer_sdp: self.media.answer.clone(),
            callee_dialogs,
        };

        *self.snapshot_cache.write() = Some(snapshot);
    }

    /// restsend private marker: `User-to-User: consult-state=merged|talk`.
    /// A local 3-way merge is a pure client-side conference (the server does
    /// not know about it) — the transferor UA announces merge edges to the
    /// consulted party via a body-less in-dialog UPDATE carrying this header.
    /// An explicit scope on the same header identifies a client-local merge.
    fn consult_state_marker_from_headers(
        headers: &rsipstack::sip::Headers,
    ) -> Option<(&'static str, bool)> {
        for header in headers.iter() {
            let value = match header {
                rsipstack::sip::Header::UserToUser(value) => {
                    // A typed header's to_string() renders the full header
                    // line (name included) — take the bare value via value(),
                    // otherwise the marker parse never matches.
                    value.value().to_string()
                }
                rsipstack::sip::Header::Other(name, value)
                    if name.eq_ignore_ascii_case("User-to-User") =>
                {
                    value.clone()
                }
                _ => continue,
            };
            let mut parts = value.split(';').map(str::trim);
            if let Some(phase) = parts.find_map(|part| match part {
                "consult-state=merged" => Some("merged"),
                "consult-state=talk" => Some("talk"),
                _ => None,
            }) {
                let local = value.split(';').any(|part| part.trim() == "conference-scope=local");
                return Some((phase, local));
            }
        }
        None
    }

    /// Resolved local-3-way identity at the merge edge: the chairman (the
    /// consultation originator), the main call id and its direction, and
    /// the chairman's display name. Sourced from the caller leg's agent
    /// identity plus the parent main call's RWI meta (both live on the
    /// agent's registered node, same as this session). `None` when the
    /// chairman or the main call cannot be resolved — the merge is then not
    /// representable in the room contract and stays unreported (fail
    /// closed, warn).
    fn local_three_way_identity(&self) -> Option<LocalThreeWayIdentity> {
        let parent = self.meta.consult_parent_session_id.clone()?;
        let parent_meta = self
            .server
            .rwi_gateway
            .as_ref()
            .and_then(|gw| gw.read().meta_store.get_sync(&parent));
        let direction = parent_meta.as_ref().and_then(|meta| meta.direction.clone());
        let chair_name = parent_meta.as_ref().and_then(|meta| meta.agent_name.clone());
        let chairman = self
            .legs
            .get(&LegId::from("caller"))
            .and_then(|leg| leg.agent_id.clone())
            .or_else(|| {
                self.routed_consultation_origin.as_ref().map(|origin| origin.agent_id.clone())
            });
        Some(LocalThreeWayIdentity {
            main_call_id: parent,
            direction,
            chairman,
            chair_name,
        })
    }

    /// One consulted seat's consultation ended because it joined the
    /// chairman's client-side local conference (2026-12-08 vendor feedback
    /// acceptance #1). Emitted per released seat BEFORE the conference room
    /// events, so the consumer records the `callType=4` release for each
    /// agent at the join instant; the later real BYE keeps its own facts
    /// (marked `consult_released_at_merge` on the A side).
    fn emit_local_three_way_release(
        &self,
        identity: &LocalThreeWayIdentity,
        agent_id: &str,
        agent_name: Option<&str>,
        leg_id: &str,
        leg_role: &str,
    ) {
        let physical = self.context.session_id.to_string();
        self.emit_typed_rwi_event(&crate::rwi::event::CallConsultationReleased {
            call_id: physical.clone(),
            session_id: physical.clone(),
            consult_session_id: physical.clone(),
            consult_parent_session_id: identity.main_call_id.clone(),
            agent_id: agent_id.to_string(),
            agent_name: agent_name.map(str::to_string),
            leg_id: leg_id.to_string(),
            leg_role: leg_role.to_string(),
            direction: Some("outbound".into()),
            // Mode-independent on purpose (see `CallConsultationReleased`).
            release_reason: "conference_merge".into(),
        });
    }

    /// Set or clear the merge retrieve mark on the RWI meta of `call_id`
    /// (read-modify-write, the discipline of the agent context sync). A no-op
    /// without a meta, or when the mark already holds that value.
    fn set_merge_resume_mark(
        &self,
        call_id: &str,
        mark: Option<crate::rwi::proto::MergeResumeMark>,
    ) {
        let Some(gateway) = self.server.rwi_gateway.as_ref() else {
            return;
        };
        let gateway = gateway.read();
        let Some(mut meta) = gateway.meta_store.get_sync(call_id) else {
            return;
        };
        if meta.merge_resume_mark == mark {
            return;
        }
        meta.merge_resume_mark = mark;
        gateway.meta_store.insert(call_id.to_string(), meta);
    }

    /// Spend the merge retrieve mark of `call_id`: `Some` only while it is
    /// live. An expired mark is dropped here and reports nothing.
    fn take_merge_resume_mark(
        &self,
        call_id: &str,
    ) -> Option<crate::rwi::proto::MergeResumeMark> {
        let gateway = self.server.rwi_gateway.as_ref()?.read();
        let mut meta = gateway.meta_store.get_sync(call_id)?;
        let mark = meta.merge_resume_mark.take()?;
        gateway.meta_store.insert(call_id.to_string(), meta);
        (mark.expires_at > tokio::time::Instant::now()).then_some(mark)
    }

    /// Client-side local 3-way merge (explicit local marker at device ingress).
    ///
    /// The room hangs on the MAIN call: `conference_created` plus exactly
    /// one `conference_member_joined` (the third party) are emitted under
    /// the main call id with `conference_mode=client_local`, attributed to
    /// the chairman with the main call's direction — the consumer's
    /// existing protocol for a device-side mix (2026-12-08 vendor
    /// feedback). The consultation release facts (one per released seat)
    /// go out first, so the consumer records the `callType=4` release at
    /// the join instant.
    ///
    /// Fail closed: without a resolvable chairman, main call or connected
    /// third party the room is not reported at all — a misattributed face
    /// is worse than none (P1-4.4).
    fn note_local_three_way_merged(&mut self) {
        {
            // Already attached to a real PBX conference room — its own
            // conference events fire; a synthesized client-side room here
            // would double-report the same membership.
            if self.conference.is_some() {
                debug!(session_id = %self.id,
                    "consult-state=merged ignored — session already attached to a PBX conference");
                return;
            }
            let mut room = self.local_three_way.lock();
            if room.is_some() {
                debug!(session_id = %self.id, "consult-state=merged — local 3-way room already latched");
                return;
            }
            let consult_call_id = self.context.session_id.to_string();
            let conf_id = format!("consult-{consult_call_id}");
            // The third party: the consult connection's non-caller leg.
            let third_party = self
                .legs
                .iter()
                .filter(|(_, leg)| {
                    matches!(leg.state, crate::call::domain::LegState::Connected | crate::call::domain::LegState::Hold)
                })
                .filter(|(id, _)| id.as_str() != "caller")
                .map(|(id, leg)| {
                    let agent_id = leg.agent_id.clone();
                    let agent_name = agent_id.as_ref().and_then(|_| self.session_ext_get("agent_name"));
                    LocalThreeWayThirdParty {
                        leg_id: id.clone(),
                        role: leg.leg_role().to_string(),
                        agent_id,
                        agent_name,
                    }
                })
                .next();
            let Some(third_party) = third_party else {
                info!(session_id = %self.id,
                    "consult-state=merged without a connected third party — room not reported (fail closed)");
                return;
            };
            let identity = self.local_three_way_identity();
            let Some(identity) = identity.filter(|i| i.chairman.is_some()) else {
                warn!(session_id = %self.id,
                    "consult-state=merged without a resolvable chairman/main call — room not reported (fail closed)");
                return;
            };
            self.local_three_way_merged
                .store(true, std::sync::atomic::Ordering::SeqCst);
            info!(session_id = %self.id, chairman = ?identity.chairman, main_call = %identity.main_call_id,
                "Synthesizing client-side local 3-way conference events on the main call");
            let context_meta = self
                .server
                .rwi_gateway
                .as_ref()
                .and_then(|gw| gw.read().meta_store.get_sync(&identity.main_call_id));
            let room_val = LocalThreeWayRoom {
                conf_id: conf_id.clone(),
                main_call_id: identity.main_call_id.clone(),
                consult_call_id: consult_call_id.clone(),
                chair_agent_id: identity.chairman.clone(),
                chair_agent_name: identity.chair_name.clone(),
                direction: identity.direction.clone(),
                context_meta,
                third_party: Some(third_party.clone()),
            };
            *room = Some(room_val);
            drop(room);
            // 1) consultation release facts BEFORE the room events: one per
            // released seat (the chairman's dialog + the consulted agent's
            // dispatched leg; an external third party has no seat release).
            let chairman_id = identity.chairman.clone().unwrap_or_default();
            self.emit_local_three_way_release(
                &identity,
                &chairman_id,
                identity.chair_name.as_deref(),
                "caller",
                "agent",
            );
            if third_party.agent_id.is_some() {
                self.emit_local_three_way_release(
                    &identity,
                    third_party.agent_id.as_deref().unwrap_or_default(),
                    third_party.agent_name.as_deref(),
                    third_party.leg_id.as_str(),
                    &third_party.role,
                );
            }
            // 2) room created + the third party joined — ONE event each, on
            // the main call; agent_id / agent_name / direction come from the
            // main call's meta enrichment (the chairman, the main
            // direction) consistently.
            self.emit_typed_rwi_event(&crate::rwi::ConferenceCreated {
                conf_id: conf_id.clone(),
                call_id: Some(identity.main_call_id.clone()),
                consult_session_id: Some(consult_call_id.clone()),
                consult_parent_session_id: Some(identity.main_call_id.clone()),
                conference_mode: Some("client_local".into()),
            });
            self.emit_typed_rwi_event(&crate::rwi::ConferenceMemberJoined {
                conf_id: conf_id.clone(),
                call_id: identity.main_call_id.clone(),
                consult_session_id: Some(consult_call_id.clone()),
                consult_parent_session_id: Some(identity.main_call_id.clone()),
                leg_id: Some(third_party.leg_id.to_string()),
                leg_role: Some(third_party.role.clone()),
                member_role: Some("third_party".into()),
                member_agent_id: third_party.agent_id.clone(),
                conference_mode: Some("client_local".into()),
            });
            // 3) arm the parent-end safety net.
            self.arm_local_three_way_parent_watch(&identity.main_call_id);
            // 4) The announcing device resumes its held main leg AFTER this
            //    marker (restsend-call announces first): that resume's
            //    `call_unheld` is the merge's retrieve and reports the reason.
            //    A device announcing after its resume arms nothing a later
            //    retrieve could wear — the `call_held` ahead of any later
            //    retrieve clears the mark.
            self.set_merge_resume_mark(
                &identity.main_call_id,
                Some(crate::rwi::proto::MergeResumeMark {
                    consult_session_id: consult_call_id,
                    expires_at: tokio::time::Instant::now() + Self::MERGE_RESUME_MARK_TTL,
                }),
            );
        }
    }

    /// Safety net (2026-12-08 vendor feedback P0-4): while a local-3-way
    /// room is latched, watch the parent main call; when it ends and the
    /// consult dialog is still alive after a short grace, the server hangs
    /// the consult legs up itself so the consulted party cannot stay on the
    /// phone (or keep the line billed) after the main call is gone. Armed
    /// only when the parent main call is locally visible (the standard
    /// topology — the consult dialog and the main call's agent leg share
    /// the agent's registered node); fail-open otherwise.
    fn arm_local_three_way_parent_watch(&mut self, main_call_id: &str) {
        let Some(handle) = self.server.active_call_registry.get_handle(main_call_id) else {
            debug!(session_id = %self.id, main_call = %main_call_id,
                "parent main call not locally visible — local-3-way safety net not armed");
            return;
        };
        // The parent handle is only the arm-time visibility gate (fail-open
        // on cross-node topologies). The teardown command must reach THIS
        // consult session's own command queue — sending it to the parent's
        // handle would re-tear the already-ended main call down and leave
        // the consulted party on the line (vendor feedback P0-4).
        drop(handle);
        let Some(cmd_tx) = self.cmd_tx.clone() else {
            debug!(session_id = %self.id,
                "no command channel — local-3-way safety net not armed");
            return;
        };
        let registry = self.server.active_call_registry.clone();
        let parent = main_call_id.to_string();
        let parent_ended_flag =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.local_three_way_parent_ended_by_watch = Some(parent_ended_flag.clone());
        let cancel = tokio_util::sync::CancellationToken::new();
        self.local_three_way_parent_watch = Some(cancel.clone());
        tokio::spawn(async move {
            loop {
                // This session is gone (command channel closed): nothing left to guard.
                if cmd_tx.is_closed() {
                    return;
                }
                tokio::select! {
                    _ = cancel.cancelled() => return, // the room genuinely ended
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                }
                let parent_alive = registry.get_handle(parent.as_str()).is_some()
                    || registry.get_handle_by_call_id(&parent).is_some();
                if !parent_alive {
                    // The main call ended; give the chairman's device a
                    // short window to BYE the consult leg itself, then tear
                    // the consult legs down server-side. Marking the room
                    // first is what names the deletion `parent_call_ended`.
                    //
                    // A `talk` edge that rides this parent death (the device
                    // dropping back to the consult-only state) must NOT
                    // retire the net: it is the user hangup, and the consult
                    // dialog is still up. Only a confirmed real split (parent
                    // alive) cancels the token.
                    tokio::select! {
                        _ = cancel.cancelled() => return,
                        _ = tokio::time::sleep(Duration::from_millis(1500)) => {}
                    }
                    parent_ended_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = cmd_tx
                        .send(CallCommand::Hangup(
                            crate::call::domain::HangupCommand::local("parent_call_ended", None, None),
                        ))
                        .await;
                    return;
                }
            }
        });
    }

    /// One `conference_member_left` for the ended membership, attributed
    /// per the business action (2026-12-08 vendor feedback acceptance #3):
    /// the removed third party's agent when it is an agent, else the
    /// chairman — always paired with `agent_name`.
    fn emit_local_three_way_left(&self, room: &LocalThreeWayRoom, member: Option<&LocalThreeWayThirdParty>, member_role: &str, left_reason: &str) {
        let (agent_id, agent_name) = match member.and_then(|m| m.agent_id.clone()) {
            Some(agent_id) => (Some(agent_id.clone()), member.and_then(|m| m.agent_name.clone())),
            None => (room.chair_agent_id.clone(), room.chair_agent_name.clone()),
        };
        self.emit_typed_rwi_event(&crate::rwi::ConferenceMemberLeft {
            conf_id: room.conf_id.clone(),
            call_id: room.main_call_id.clone(),
            consult_session_id: Some(room.consult_call_id.clone()),
            consult_parent_session_id: Some(room.main_call_id.clone()),
            direction: room.direction.clone(),
            session_id: Some(room.main_call_id.clone()),
            leg_id: member.map(|m| m.leg_id.to_string()),
            leg_role: member.map(|m| m.role.clone()),
            member_role: Some(member_role.to_string()),
            left_reason: Some(left_reason.to_string()),
            agent_id,
            agent_name,
            conference_mode: Some("client_local".into()),
        });
    }

    /// The third party hung its leg up on its own (mid-session exit, the
    /// main call stays up): one left attributed to its agent, or to the
    /// chairman for an external third party.
    fn remove_local_three_way_member(&self, id: &LegId, reason: &str) {
        let Some(room) = self.local_three_way.lock().clone() else { return; };
        let Some(third) = room.third_party.as_ref().filter(|t| &t.leg_id == id) else {
            return;
        };
        self.emit_local_three_way_left(&room, Some(third), "third_party", reason);
        // Emit exactly once per membership action (2026-12-08 vendor
        // timing spec rule 6): both the command-driven removal and the
        // subsequent dialog BYE land here — clear the member so the second
        // arrival is a no-op. The room stays latched for the end-of-room
        // classification.
        if let Some(room) = self.local_three_way.lock().as_mut() {
            room.third_party = None;
        }
    }

    /// The room ended. `split` (the `talk` edge: back to a two-party
    /// consult) reports the third party leaving and disarms the merge face;
    /// a session teardown classifies by parent liveness with a short grace
    /// window, because a near-simultaneous chairman hangup BYEs the main
    /// dialog too (then the whole room ends and the deletion is the
    /// chairman's).
    fn end_local_three_way(&mut self, split: bool) {
        let Some(room) = self.local_three_way.lock().take() else { return; };
        // The announced room is over (split or consult end): no retrieve of
        // the main call belongs to it any more.
        self.set_merge_resume_mark(&room.main_call_id, None);
        // A non-split end IS this consult session ending: the net has
        // nothing left to guard. A `talk` edge keeps the net until the
        // classification decides (parent alive = a real split, retired in
        // the deferred task; parent gone = the user hangup, stays armed).
        if !split {
            if let Some(cancel) = self.local_three_way_parent_watch.take() {
                cancel.cancel();
            }
        }
        let third = room.third_party.clone();
        // The room-end deletion can fire after the main call's session (and
        // its RWI meta) is gone: re-pin the merge-time meta snapshot for the
        // enrichment of that one emission and drop it again. Only entries
        // that are actually missing are pinned — a live main call keeps its
        // own meta.
        let pin_context = |gateway: &Option<crate::rwi::RwiGatewayRef>,
                           main_call_id: &str|
         -> bool {
            gateway
                .as_ref()
                .and_then(|gw| {
                    let g = gw.read();
                    if g.meta_store.contains_key(main_call_id) {
                        return None;
                    }
                    room.context_meta.as_ref().map(|meta| {
                        g.meta_store.insert(main_call_id.to_string(), meta.clone());
                    })?;
                    Some(())
                })
                .is_some()
        };
        let unpin_context =
            |gateway: &Option<crate::rwi::RwiGatewayRef>, main_call_id: &str| {
                if let Some(gw) = gateway {
                    gw.read().meta_store.remove(main_call_id);
                }
            };
        if split {
            // A `talk` edge can be a genuine fallback to a two-party
            // consult (device retrieve/switch) — or the device's reaction to
            // the MAIN call dying (branch ③-4: the user hung up, the client
            // drops back to the consult-only state). Those are not
            // distinguishable at the marker, so classify like a teardown:
            // a parent still alive after the grace window is a real split;
            // a parent gone within it is the user hangup
            // (`parent_call_ended`, chairman attribution).
            let registry = self.server.active_call_registry.clone();
            let gw = self.server.rwi_gateway.clone();
            let main_call_id = room.main_call_id.clone();
            let parent_alive_now = registry.get_handle(main_call_id.as_str()).is_some()
                || registry.get_handle_by_call_id(&main_call_id).is_some();
            if !parent_alive_now {
                // Keep the merge suppression armed: the consult teardown
                // that follows still produces chairman-side release facts
                // (origin `released`, `call_hangup`) and they must stay
                // marked as merge duplicates — the room did not really
                // split, the main call ended. The context meta is re-pinned
                // around the emission so the payload still enriches with
                // the main-call face after the main call ended.
                let pinned = pin_context(&gw, &main_call_id);
                self.emit_local_three_way_left(&room, None, "chairman", "parent_call_ended");
                unpin_context(&gw, &main_call_id);
                drop(third);
                return;
            }
            let merged_flag = self.local_three_way_merged.clone();
            let watch_cancel = self.local_three_way_parent_watch.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1000)).await;
                let parent_alive = registry.get_handle(main_call_id.as_str()).is_some()
                    || registry.get_handle_by_call_id(&main_call_id).is_some();
                // A real split (parent survived) disarms the suppression and
                // retires the safety net; a parent-gone classification is the
                // user hangup (③-4) — the suppression stays armed for the
                // consult teardown and so does the net, which now has to be
                // the one tearing the consult down.
                if parent_alive {
                    merged_flag.store(false, std::sync::atomic::Ordering::SeqCst);
                    if let Some(cancel) = watch_cancel {
                        cancel.cancel();
                    }
                }
                if let Some(gw) = gw {
                    let g = gw.read();
                    let missing_context = !g.meta_store.contains_key(&main_call_id);
                    if missing_context {
                        if let Some(meta) = &room.context_meta {
                            g.meta_store.insert(main_call_id.clone(), meta.clone());
                        }
                    }
                    if parent_alive {
                        let _ = g.send_to_owner_at(
                            &main_call_id,
                            &crate::rwi::ConferenceMemberLeft {
                                conf_id: room.conf_id.clone(),
                                call_id: main_call_id.clone(),
                                consult_session_id: Some(room.consult_call_id.clone()),
                                consult_parent_session_id: Some(main_call_id.clone()),
                                direction: room.direction.clone(),
                                session_id: Some(room.main_call_id.clone()),
                                leg_id: third.as_ref().map(|t| t.leg_id.to_string()),
                                leg_role: third.as_ref().map(|t| t.role.clone()),
                                member_role: Some("third_party".into()),
                                left_reason: Some("conference_split".into()),
                                agent_id: third
                                    .as_ref()
                                    .and_then(|t| t.agent_id.clone())
                                    .or_else(|| room.chair_agent_id.clone()),
                                agent_name: third.as_ref().and_then(|t| t.agent_name.clone()),
                                conference_mode: Some("client_local".into()),
                            },
                        );
                    } else {
                        let _ = g.send_to_owner_at(
                            &main_call_id,
                            &crate::rwi::ConferenceMemberLeft {
                                conf_id: room.conf_id.clone(),
                                call_id: main_call_id.clone(),
                                consult_session_id: Some(room.consult_call_id.clone()),
                                consult_parent_session_id: Some(main_call_id.clone()),
                                direction: room.direction.clone(),
                                session_id: Some(room.main_call_id.clone()),
                                leg_id: None,
                                leg_role: None,
                                member_role: Some("chairman".into()),
                                left_reason: Some("parent_call_ended".into()),
                                agent_id: room.chair_agent_id.clone(),
                                agent_name: room.chair_agent_name.clone(),
                                conference_mode: Some("client_local".into()),
                            },
                        );
                    }
                    // The context meta was pinned only because it was missing:
                    // drop it again so the ended call leaves no ghost entry.
                    if missing_context {
                        g.meta_store.remove(&main_call_id);
                    }
                }
            });
            return;
        }
        // The safety net's own teardown names itself `parent_call_ended`
        // (user hangup, vendor ③-4). Every other parent-gone shape is the
        // chairman hanging the whole call up (vendor ③-3,
        // `chairman_exit`) — his device BYEs both dialogs of the merge.
        let parent_ended_by_watch = self
            .local_three_way_parent_ended_by_watch
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst));
        let parent_alive = self
            .server
            .active_call_registry
            .get_handle(room.main_call_id.as_str())
            .is_some()
            || self
                .server
                .active_call_registry
                .get_handle_by_call_id(&room.main_call_id)
                .is_some();
        if parent_ended_by_watch {
            // The user hung up first and the safety net tore the consult
            // down: one deletion attributed to the chairman, and the
            // consulted agent's own release rides its leg hangup.
            // Room-level deletion — no member leg fields (vendor ③-4).
            drop(third);
            let pinned = pin_context(&self.server.rwi_gateway, &room.main_call_id);
            self.emit_local_three_way_left(&room, None, "chairman", "parent_call_ended");
            unpin_context(&self.server.rwi_gateway, &room.main_call_id);
            return;
        }
        if !parent_alive {
            // The parent is gone and the safety net did NOT fire it: the
            // chairman hung the whole call up (vendor ③-3).
            drop(third);
            let pinned = pin_context(&self.server.rwi_gateway, &room.main_call_id);
            self.emit_local_three_way_left(&room, None, "chairman", "chairman_exit");
            unpin_context(&self.server.rwi_gateway, &room.main_call_id);
            return;
        }
        // The main call is still up: the chairman removed the third party.
        // A near-simultaneous chairman hangup would end the parent within
        // the grace window; defer the attribution briefly so the stage is
        // classified correctly.
        let registry = self.server.active_call_registry.clone();
        let gw = self.server.rwi_gateway.clone();
        let main_call_id = room.main_call_id.clone();
        let consult_call_id = room.consult_call_id.clone();
        let conf_id = room.conf_id.clone();
        let room_direction = room.direction.clone();
        let chair_agent_id = room.chair_agent_id.clone();
        let chair_agent_name = room.chair_agent_name.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            let parent_alive = registry.get_handle(main_call_id.as_str()).is_some()
                || registry.get_handle_by_call_id(&main_call_id).is_some();
            let (member_role, left_reason, agent_id, agent_name) = if parent_alive {
                ("third_party", "third_party_removed", third.as_ref().and_then(|t| t.agent_id.clone()).unwrap_or_else(|| chair_agent_id.clone().unwrap_or_default()), third.as_ref().and_then(|t| t.agent_name.clone()))
            } else {
                ("chairman", "chairman_exit", chair_agent_id.clone().unwrap_or_default(), chair_agent_name.clone())
            };
            if let Some(gw) = gw {
                let g = gw.read();
                let third_removed = left_reason == "third_party_removed";
                let _ = g.send_to_owner_at(
                    &main_call_id,
                    &crate::rwi::ConferenceMemberLeft {
                        conf_id: conf_id.clone(),
                        call_id: main_call_id.clone(),
                        consult_session_id: Some(consult_call_id.clone()),
                        consult_parent_session_id: Some(main_call_id.clone()),
                        direction: room_direction.clone(),
                        session_id: Some(main_call_id.clone()),
                        leg_id: third_removed.then(|| third.as_ref().map(|t| t.leg_id.to_string())).flatten(),
                        leg_role: third_removed.then(|| third.as_ref().map(|t| t.role.clone())).flatten(),
                        member_role: Some(member_role.into()),
                        left_reason: Some(left_reason.into()),
                        agent_id: Some(agent_id),
                        agent_name,
                        conference_mode: Some("client_local".into()),
                    },
                );
            }
        });
    }

    fn accept_attended_commit(&mut self, headers: &rsipstack::sip::Headers) -> bool {
        use crate::call::session_id::{ATTENDED_COMMIT_HEADER, normalize_custom};
        use rsipstack::sip::Header;

        if self.meta.child_leg_role.as_deref() != Some("agent")
            || !Self::from_cluster_peer(&self.server, &self.context.cookie)
        {
            return false;
        }
        let mut commits = headers.iter().filter_map(|header| match header {
            Header::Other(name, value) if name.eq_ignore_ascii_case(ATTENDED_COMMIT_HEADER) => {
                Some(value.as_str())
            }
            _ => None,
        });
        let Some(commit) = commits.next().filter(|_| commits.next().is_none()) else {
            return false;
        };
        let mut fields = commit.splitn(5, ';');
        let (Some(root), Some(consult), Some(direction), Some(transferor)) = (
            fields.next(), fields.next(), fields.next(), fields.next(),
        ) else {
            return false;
        };
        // Match both IDs captured by the original cluster INVITE. Ordinary
        // softphone consult markers carry neither a commit nor authority.
        if self.meta.consult_parent_session_id.as_deref() != Some(root)
            || self.meta.consult_session_id.as_deref() != Some(consult)
            || !matches!(direction, "inbound" | "outbound" | "internal")
        {
            return false;
        }
        let original_parties = if let Some(parties) = fields.next() {
            let Ok(mut parties) = serde_json::from_str::<crate::rwi::RootCallInfo>(parties) else {
                return false;
            };
            if parties.call_id.as_deref().is_some_and(|call_id| call_id != root) {
                return false;
            }
            parties.call_id = Some(root.to_string());
            Some(parties)
        } else {
            None
        };
        let callee = LegId::from("callee");
        if let Some(transferor) = normalize_custom(transferor)
            && let Some(agent) = self.legs.get(&callee)
                .filter(|leg| matches!(leg.state, LegState::Connected | LegState::Hold))
                .and_then(|leg| leg.agent_id.clone())
                .filter(|id| !id.is_empty() && id != &transferor)
        {
            if let Some((leg, retained)) = self.retained_transfer.as_ref() {
                return leg == &callee && retained.root_session_id == root
                    && retained.direction == direction && retained.agent_id == agent;
            }
            self.commit_retained_transfer(callee, crate::rwi::proto::RetainedTransfer {
                root_session_id: root.to_string(),
                direction: direction.to_string(),
                agent_id: agent,
                root: original_parties,
            }, Some(transferor));
            return true;
        }
        false
    }

    fn commit_retained_transfer(
        &mut self,
        leg: LegId,
        retained: crate::rwi::proto::RetainedTransfer,
        transferor_agent: Option<String>,
    ) {
        if self.retained_transfer.is_some() {
            return;
        }
        self.retained_transfer = Some((leg.clone(), retained.clone()));
        if let Some(transferor) = transferor_agent.filter(|id| id != &retained.agent_id)
            && self.leg_role_of(leg.as_str()).as_deref() == Some("agent")
        {
            self.emit_typed_rwi_event(&crate::rwi::event::CallTransferRetained {
                call_id: self.context.session_id.clone(),
                session_id: self.context.session_id.clone(),
                leg_id: leg.to_string(),
                leg_role: "agent".into(),
                agent_id: retained.agent_id.clone(),
                direction: retained.direction.clone(),
                retained_transfer: retained,
                transfer_source: crate::rwi::TransferSource {
                    source_type: "agent".into(),
                    agent_id: Some(transferor),
                    ..Default::default()
                },
            });
        }
    }

    async fn handle_updated_dialog(
        &mut self,
        side: DialogSide,
        dialog_id: DialogId,
        request: rsipstack::sip::Request,
        tx_handle: TransactionHandle,
    ) -> Result<()> {
        debug!(session_id = %self.id,
            %dialog_id,
            method = ?request.method,
            side = ?side,
            "Received UPDATE/INVITE on dialog"
        );

        let Some(leg_id) = self.leg_id_for_dialog(&dialog_id.to_string()) else {
            tx_handle
                .respond(StatusCode::CallTransactionDoesNotExist, None, None)
                .await
                .ok();
            return Ok(());
        };
        let affects_pair = self.bridged_peer_leg_id(&leg_id).is_some()
            || (self.conference.is_none() && side == DialogSide::Caller);

        // restsend private convention: the consulted leg's consult_state
        // signal (a local 3-way merge is a pure client-side conference the
        // server does not know about) — the client announces merge edges via
        // a body-less in-dialog UPDATE carrying a `User-to-User:
        // consult-state=…` marker header. Marked updates are relayed to the
        // opposite side of the dialog; unmarked ones fall through untouched.
        use crate::call::session_id::ATTENDED_COMMIT_HEADER;
        let phase = Self::consult_state_marker_from_headers(&request.headers);
        let peer_commit = request.headers.iter()
            .any(|header| header.name().eq_ignore_ascii_case(ATTENDED_COMMIT_HEADER));
        if peer_commit {
            if side != DialogSide::Caller || leg_id.as_str() != "caller"
                || phase.map(|(phase, _)| phase) != Some("talk")
                || request.method != rsipstack::sip::Method::Update || !request.body.is_empty()
                || !self.accept_attended_commit(&request.headers)
            {
                tx_handle.reply(StatusCode::Conflict).await?;
                return Ok(());
            }
            // The UPDATE transaction confirms the committed PBX state.
            // Delivery of the softphone's presentation marker is separate.
            tx_handle.reply(StatusCode::OK).await?;
        }
        if let Some((phase, client_local)) = phase {
            // The device-facing PBX owns local conference reporting. Relaying
            // the presentation marker alone keeps old devices compatible and
            // does not depend on the next PBX supporting conference reporting.
            let device_facing = !peer_commit
                && request.method == rsipstack::sip::Method::Update
                && request.body.is_empty()
                && !Self::from_cluster_peer(&self.server, &self.context.cookie);
            if device_facing {
                match phase {
                    "merged" if client_local => self.note_local_three_way_merged(),
                    "talk" => self.end_local_three_way(true),
                    _ => {}
                }
            }
            // A client-local merge is confirmed to the announcing device as
            // soon as its room effects are applied above: the device resumes
            // its held main leg on this response, and a far end that never
            // answers the relay (an external consult leg holds the marker
            // bound) must not hold that resume. The relay still runs for the
            // consulted side's presentation.
            let confirmed_locally = device_facing && phase == "merged" && client_local;
            if confirmed_locally {
                tx_handle.reply(StatusCode::OK).await?;
            }

            let target_side = match side {
                DialogSide::Caller => DialogSide::Callee,
                _ => DialogSide::Caller,
            };
            info!(session_id = %self.id, %phase, side = ?side, ?target_side, %leg_id,
                "consult_state UPDATE — relaying marker to opposite side");
            let marker_headers = vec![rsipstack::sip::Header::Other(
                "User-to-User".into(),
                format!("consult-state={phase}").into(),
            )];
            // App-driven sessions (queue / IVR in-session hand-off) never
            // register a classic callee side: the dispatched agent legs live
            // in the leg registry under dynamic ids. When the opposite side
            // has no dialog, fall back to every CONNECTED dynamic leg so the
            // consulted agent still receives the merge / transfer edge
            // (prd 2026-11-10 b3w P1b: "No dialog found for leg callee"
            // swallowed the marker and the agent stayed on the pre-merge
            // label although the P2P consult path relays fine).
            use crate::call::domain::LegState;
            // The marker relay is bounded: external trunk legs never answer
            // a consult-state UPDATE, and a full mid-dialog timeout would
            // stall the chairman's device for half a minute on a retrieve
            // (vendor A5). Registered endpoints and cluster hops answer
            // within milliseconds; the bound only caps the silent-trunk
            // worst case, after which the PBX confirms the marker locally —
            // its room effects are already applied above.
            let relayed = tokio::time::timeout(
                Self::CONSULT_STATE_RELAY_TIMEOUT,
                async {
                    match self
                        .send_mid_dialog_request_to_side(
                            target_side,
                            rsipstack::sip::Method::Update,
                            marker_headers.clone(),
                            None,
                        )
                        .await
                    {
                        Ok(resp) => Ok(resp),
                        Err(side_err) => {
                            let targets: Vec<crate::call::domain::LegId> = self
                                .legs
                                .iter()
                                .filter(|(id, leg)| {
                                    id.as_str() != "caller"
                                        && matches!(leg.state, LegState::Connected | LegState::Hold)
                                        && self.legs.get_dialog(id).is_some()
                                })
                                .map(|(id, _)| id.clone())
                                .collect();
                            if targets.is_empty() {
                                return Err(side_err);
                            }
                            info!(session_id = %self.id, legs = ?targets,
                                "consult_state UPDATE — no classic opposite side, relaying to dynamic legs");
                            let mut delivered: Option<rsipstack::sip::Response> = None;
                            for id in &targets {
                                match self
                                    .send_mid_dialog_request_to_leg(
                                        id,
                                        rsipstack::sip::Method::Update,
                                        marker_headers.clone(),
                                        None,
                                    )
                                    .await
                                {
                                    Ok(resp) => {
                                        delivered = resp;
                                        if delivered.is_some() {
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        warn!(session_id = %self.id, %e, leg_id = %id,
                                            "consult_state UPDATE — dynamic leg relay failed");
                                    }
                                }
                            }
                            Ok(delivered)
                        }
                    }
                },
            )
            .await;
            let response = match relayed {
                Ok(Ok(resp)) => resp,
                Ok(Err(e)) => {
                    debug!(session_id = %self.id, %e,
                        "consult_state UPDATE — no relay target, confirming locally");
                    None
                }
                Err(_) => {
                    info!(session_id = %self.id, %phase,
                        "consult_state UPDATE relay exceeded the marker bound — confirming locally");
                    None
                }
            };
            if confirmed_locally {
                // Already answered above; the relayed status only reflects
                // the consulted side's presentation.
                return Ok(());
            }
            let response = match response {
                Some(resp) => resp,
                None => {
                    // Nothing answered the relay (silent trunk / no target):
                    // the marker's room effects are already applied — confirm
                    // locally instead of hanging the chairman's device.
                    if !peer_commit {
                        tx_handle.reply(StatusCode::OK).await?;
                    }
                    return Ok(());
                }
            };

            if !peer_commit {
                tx_handle.respond(response.status_code, None, None).await.ok();
            }
            return Ok(());
        }

        let update_result = self.update_dialog_timer_from_headers(&dialog_id, &request.headers);
        if let Err(e) = &update_result {
            warn!(session_id = %self.id,
                %dialog_id,
                error = %e,
                side = ?side,
                "Failed to refresh session timer"
            );
        }

        let mut status = if update_result.is_ok() {
            rsipstack::sip::StatusCode::OK
        } else {
            rsipstack::sip::StatusCode::SessionIntervalTooSmall
        };

        let mut headers = if update_result.is_err() {
            self.timers.get(&dialog_id).map(|timer| {
                vec![rsipstack::sip::Header::Other(
                    HEADER_MIN_SE.to_string(),
                    timer.min_se.as_secs().to_string(),
                )]
            })
        } else {
            self.successful_refresh_response_headers(&dialog_id)
        }
        .unwrap_or_default();

        if side == DialogSide::Caller && update_result.is_ok() {
            if let Some(focus) = self
                .context
                .dialplan
                .extensions
                .get::<crate::proxy::call::ConferenceFocusContext>()
            {
                headers.push(rsipstack::sip::Header::Contact(
                    format!("<{}>;isfocus", focus.uri).into(),
                ));
            }
        }

        let body = if update_result.is_ok() && !request.body.is_empty() {
            let offer_sdp = String::from_utf8_lossy(&request.body).to_string();
            let parsed_offer =
                rustrtc::SessionDescription::parse(rustrtc::SdpType::Offer, &offer_sdp).ok();
            let answer_result = if !affects_pair {
                // An unbridged dialog still negotiates its own SDP. It must
                // neither relay the offer to A nor overwrite A-C's SDP caches.
                let answer = async {
                    let peer = if let Some(peer) = self.legs.media_leg(&leg_id) {
                        peer
                    } else {
                        let mode = self.legs.get_transport(&leg_id).unwrap_or_else(|| {
                            self.callee_transport_mode(Self::offer_is_webrtc(&offer_sdp))
                        });
                        let codecs = MediaNegotiator::build_callee_codec_offer_with_allow(
                            &offer_sdp,
                            &self.resolve_effective_codecs(),
                        );
                        let video = if self.video_relay_enabled() {
                            self.video_caps_from_sdp(&offer_sdp)
                        } else {
                            Vec::new()
                        };
                        let config = self.build_leg_config(mode.clone(), codecs, video);
                        let peer =
                            crate::media::leg::LegInner::new(leg_id.as_str(), &config, None)?;
                        self.attach_media_leg(&leg_id, peer.clone());
                        self.legs.set_transport(leg_id.clone(), mode);
                        peer
                    };
                    // Codec the anchored media path is armed with BEFORE this
                    // re-INVITE re-negotiation (see the pin below).
                    let previous_codec = peer
                        .negotiated()
                        .and_then(|profile| profile.audio)
                        .map(|audio| audio.codec);
                    let answer = peer.apply_sdp(&offer_sdp, rustrtc::SdpType::Offer).await?;
                    // Pin the answer to the codec this leg already negotiated
                    // with the anchored media path (conference-room bridge /
                    // transcoder). Echoing the offer's whole codec list let
                    // the leg's sender negotiate a codec different from the
                    // one the room encoder produces; the sender then stamps
                    // the new payload type on the old codec's bytes and both
                    // parties hear wideband buzz right after hold/resume
                    // (production 2026-11-14, transfer-room calls).
                    let pinned = self.rewrite_answer_to_selected_audio_codecs(
                        &answer,
                        &offer_sdp,
                        None,
                        previous_codec,
                        "unpaired leg re-INVITE answer",
                    );
                    peer.accept();
                    // Keep the leg's sender / egress codec aligned with the
                    // pinned answer (the room's encoder stays on the same
                    // codec, so PT and payload cannot diverge).
                    if let Err(error) = peer.apply_profile_from_sdp(&pinned).await {
                        debug!(
                            session_id = %self.id,
                            %leg_id,
                            %error,
                            "Failed to align unpaired leg profile after re-INVITE"
                        );
                    }
                    self.legs.set_answer(leg_id.clone(), pinned.clone());
                    Ok::<_, anyhow::Error>(Self::align_answer_direction_with_offer(
                        &offer_sdp, &pinned,
                    ))
                }
                .await;
                answer
                    .map(|sdp| (status.clone(), Some(sdp)))
                    .map_err(|error| {
                        (
                            StatusCode::NotAcceptableHere,
                            "Failed to negotiate unbridged leg",
                            error,
                        )
                    })
            } else if self.bypasses_local_media() {
                self.relay_signaling_only_offer(side, request.method.clone(), &offer_sdp)
                    .await
                    .map(|(result_status, answer_sdp)| {
                        // Align answer direction for bypass mode
                        let aligned = answer_sdp
                            .map(|sdp| Self::align_answer_direction_with_offer(&offer_sdp, &sdp));
                        (result_status, aligned)
                    })
                    .map_err(|e| {
                        (
                            rsipstack::sip::StatusCode::ServerInternalError,
                            "Failed to relay signaling-only dialog offer",
                            e,
                        )
                    })
            } else {
                self.build_local_dialog_answer(side, &leg_id, request.method.clone(), &offer_sdp)
                    .await
                    .map(|answer_sdp| (status.clone(), Some(answer_sdp)))
                    .map_err(|e| {
                        (
                            rsipstack::sip::StatusCode::NotAcceptableHere,
                            "Failed to build local answer for re-INVITE",
                            e,
                        )
                    })
            };

            match answer_result {
                Ok((result_status, answer_sdp)) => {
                    status = result_status;
                    if status.kind() != rsipstack::sip::status_code::StatusCodeKind::Successful {
                        headers.clear();
                    }
                    // Apply hold transition for all branches on success
                    if status.kind() == rsipstack::sip::StatusCodeKind::Successful {
                        if let Some(ref offer) = parsed_offer {
                            if affects_pair {
                                self.apply_reinvite_hold_transition(
                                    side,
                                    &leg_id,
                                    offer,
                                    &request.headers.0,
                                )
                                .await;
                            } else if let Some(audio) = offer
                                .media_sections
                                .iter()
                                .find(|m| m.kind == rustrtc::MediaKind::Audio)
                            {
                                let state = if Self::is_hold_direction(audio.direction, Some(offer))
                                {
                                    LegState::Hold
                                } else {
                                    LegState::Connected
                                };
                                let prev = self.leg_prev_state(&leg_id);
                                self.update_leg_state(&leg_id, state);
                                // Conference-attached leg (attended-transfer
                                // room): the hold/unhold must reach the
                                // partner session — the in-session bridged
                                // peer is the retired consult dialog.
                                self.route_transfer_room_hold(&leg_id, prev, state)
                                    .await;
                            }
                        }
                        // Negotiation updates the peers; only the session decides
                        // whether they should be connected. Refresh codec/video
                        // routing after hold state has been applied, so a held
                        // pair cannot be reconnected by an SDP update.
                        if affects_pair
                            && !self.bypasses_local_media()
                            && self.bridge().is_some_and(|bridge| bridge.is_bridged())
                        {
                            self.update_media_path().await;
                        } else if affects_pair && !self.bypasses_local_media() {
                            // Negotiation just landed for a pair whose route
                            // never activated (`setup_bridge` deferred it while
                            // media was pending) — this IS the usable-media
                            // arrival the deferral keeps the pair for.
                            self.retry_deferred_media_bridge().await;
                        }
                    }
                    if let Some(answer_sdp) = answer_sdp {
                        headers.push(rsipstack::sip::Header::ContentType(
                            "application/sdp".into(),
                        ));
                        Some(answer_sdp.into_bytes())
                    } else {
                        None
                    }
                }
                Err((error_status, message, error)) => {
                    warn!(session_id = %self.id,
                        %dialog_id,
                        error = %error,
                        side = ?side,
                        "{message}"
                    );
                    status = error_status;
                    headers.clear();
                    None
                }
            }
        } else {
            None
        };

        let _ = tx_handle
            .respond(status, (!headers.is_empty()).then_some(headers), body)
            .await;
        Ok(())
    }

    async fn handle_dialog_state(&mut self, state: DialogState) -> Result<()> {
        match state {
            DialogState::Confirmed(_, _) => {
                // rsipstack re-emits Confirmed per in-dialog transaction;
                // a held caller leg must stay Hold (mirrors callee side).
                let caller = LegId::from("caller");
                if self.leg_prev_state(&caller) != Some(LegState::Hold) {
                    self.update_leg_state(&caller, LegState::Connected);
                }
            }
            DialogState::Updated(dialog_id, request, tx_handle) => {
                self.handle_updated_dialog(DialogSide::Caller, dialog_id, request, tx_handle)
                    .await?;
            }
            DialogState::Options(_, _, tx_handle) => {
                // During drain every OPTIONS reports 500 to signal the
                // draining state (a 500 to an in-dialog OPTIONS does not
                // terminate the dialog, so active calls are unaffected).
                let code = if crate::shutdown::is_draining() {
                    rsipstack::sip::StatusCode::ServerInternalError
                } else {
                    rsipstack::sip::StatusCode::OK
                };
                tx_handle.respond(code, None, None).await.ok();
            }
            DialogState::Info(dialog_id, request, tx_handle) => {
                self.handle_dialog_info(DialogSide::Caller, &dialog_id, request, tx_handle)
                    .await?;
            }
            DialogState::Notify(dialog_id, request, tx_handle) => {
                self.handle_dialog_notify(dialog_id, request, tx_handle)
                    .await?;
            }
            DialogState::Terminated(dialog_id, reason) => {
                // Outbound agent app hand-off: the caller leg is the REFER/blind
                // transferor that already handed the call to an in-session app
                // serving the customer (the "callee" leg). Its own BYE releases
                // only the caller leg — the app and the customer connection
                // continue (mirrors the callee-side "Unpaired leg terminated"
                // branch used by the classic inbound shape). Guard on both legs
                // being live so an app-initiated hangup (which marks the caller
                // Ended first) still tears the session down normally.
                // API SIP transfers also retire the caller/agent before its
                // BYE completes; the surviving customer must keep the session.
                if (self.app_media_leg.read().is_some()
                    || (self.meta.transferred
                        && !self.legs.contains_key(&LegId::from("caller"))))
                    && self
                        .legs
                        .get(&LegId::from("callee"))
                        .is_some_and(|leg| matches!(leg.state, LegState::Connected | LegState::Hold))
                    // Caller leg still live (agent's own BYE) OR already
                    // released by the server-driven API transfer.
                    && self
                        .legs
                        .get(&LegId::from("caller"))
                        .is_none_or(|leg| matches!(leg.state, LegState::Connected | LegState::Hold))
                {
                    self.release_transferor_caller_leg(&dialog_id).await;
                    return Ok(());
                }
                // A COMPLETED customer blind transfer already released the
                // transferor server-side (queue-dispatched sessions dial the
                // agent leg as `caller`). The transferor device's own BYE for
                // that dialog races in AFTER the leg removal (the deferred
                // release consumes `pending_customer_transfer_release` at the
                // target-answer edge, so the guard above no longer holds) —
                // it is the release's echo, NOT a call-ending customer
                // hangup: retire just the dialog and keep the
                // customer↔target bridge alive. (production 2026-11-15: the
                // late BYE hit the caller-terminated teardown and dropped
                // the whole transferred call.)
                if self.meta.transferred
                    && !self.legs.contains_key(&LegId::from("caller"))
                    && self.legs.len() >= 2
                {
                    self.unschedule_timer(&dialog_id);
                    self.timers.remove(&dialog_id);
                    self.update_refresh_disabled.remove(&dialog_id);
                    self.unregister_dialog_owner(&dialog_id).await;
                    self.server.dialog_layer.remove_dialog(&dialog_id);
                    self.update_snapshot_cache();
                    info!(session_id = %self.id,
                        "Late BYE for the released transferor leg — transferred bridge preserved");
                    return Ok(());
                }
                // A pending customer-anchored transfer: the transferor's own
                // BYE is the "already handed off" hangup — retire only its leg
                // and let the pending hand-off complete (the target answer
                // bridges the customer).
                if self
                    .pending_customer_transfer_release
                    .as_ref()
                    .is_some_and(|pending| pending.agent_leg == LegId::from("caller"))
                    && self
                        .legs
                        .get(&LegId::from("callee"))
                        .is_some_and(|leg| matches!(leg.state, LegState::Connected | LegState::Hold))
                {
                    self.release_transferor_caller_leg(&dialog_id).await;
                    return Ok(());
                }
                // A COMPLETED customer blind transfer already released the
                // transferor server-side (queue-dispatched sessions dial the
                // agent leg as `caller`). The transferor device's own BYE for
                // that dialog races in AFTER the leg removal (the deferred
                // release consumes `pending_customer_transfer_release` at the
                // target-answer edge, so the guard above no longer holds) —
                // it is the release's echo, NOT a call-ending customer
                // hangup: retire just the dialog and keep the
                // customer↔target bridge alive. (production 2026-11-15: the
                // late BYE hit the caller-terminated teardown and dropped
                // the whole transferred call.)
                if self.meta.transferred
                    && !self.legs.contains_key(&LegId::from("caller"))
                    && self.legs.len() >= 2
                {
                    self.unschedule_timer(&dialog_id);
                    self.timers.remove(&dialog_id);
                    self.update_refresh_disabled.remove(&dialog_id);
                    self.unregister_dialog_owner(&dialog_id).await;
                    self.server.dialog_layer.remove_dialog(&dialog_id);
                    self.update_snapshot_cache();
                    info!(session_id = %self.id,
                        "Late BYE for the released transferor leg — transferred bridge preserved");
                    return Ok(());
                }
                // A pending customer-anchored transfer: the transferor's own
                // BYE is the "already handed off" hangup — retire only its leg
                // and let the pending hand-off complete (the target answer
                // bridges the customer).
                if self
                    .pending_customer_transfer_release
                    .as_ref()
                    .is_some_and(|pending| pending.agent_leg == LegId::from("caller"))
                    && self
                        .legs
                        .get(&LegId::from("callee"))
                        .is_some_and(|leg| matches!(leg.state, LegState::Connected | LegState::Hold))
                {
                    self.release_transferor_caller_leg(&dialog_id).await;
                    return Ok(());
                }
                if self
                    .conference
                    .as_ref()
                    .is_some_and(|room| room.leg_id.as_str() != "caller")
                {
                    self.notify_transferred_agent_disconnected(&LegId::from("caller"), false)
                        .await;
                }
                // An inbound caller's BYE detaches the room owner before
                // the session records its own terminal reason below.
                let can_attribute_caller_bye = match self.meta.hangup_reason {
                    None | Some(CallRecordHangupReason::ByCaller) => true,
                    // On an agent-home child, REFER describes the departed
                    // transferor. The incoming BYE still ends the customer leg.
                    Some(CallRecordHangupReason::ByRefer) => {
                        self.meta.child_leg_role.as_deref() == Some("agent")
                    }
                    _ => false,
                };
                let caller_bye = (matches!(reason, TerminatedReason::UacBye)
                    && self.context.dialplan.direction == crate::call::DialDirection::Inbound
                    && can_attribute_caller_bye)
                    .then_some(CallRecordHangupReason::ByCaller);
                if self
                    .detach_ended_conference_leg(&LegId::from("caller"), caller_bye)
                    .await
                {
                    let external_parent = self.extensions.read()
                        .get::<crate::proxy::proxy_call::session_hooks::VerifiedConsultationParent>()
                        .map(|parent| parent.root_session_id.clone());
                    if self.routed_consultation_origin.is_some() || external_parent.is_some() {
                        // The room owner commits before handing its binding to
                        // this actor. A fast caller BYE may overtake that command.
                        let committed = self.transfer_partner.is_some()
                            || if let Some(room) = self.conference.as_ref()
                                .filter(|room| room.pre_transfer_state.is_some())
                            {
                                self.server.conference_server.manager_raw()
                                    .get_conference(&room.conference_id).await
                                    .is_some_and(|room| room.host_leg_id.is_some())
                            } else {
                                false
                            };
                        let (reason, hangup_by) = if committed {
                            (Some("refer"), Some("transfer"))
                        } else {
                            (Some("callee"), Some("agent"))
                        };
                        if let Some(parent) = external_parent.as_deref()
                            && let Some(agent) = self.legs.get(&LegId::from("caller"))
                                .and_then(|leg| leg.agent_id.as_deref())
                        {
                            // The external call continues in the room without
                            // A's leg, so final cleanup cannot release A.
                            self.emit_consultation_origin(agent, parent, "released", reason, hangup_by);
                        } else {
                            self.release_consultation_origin(reason, hangup_by);
                        }
                    }
                    self.unschedule_timer(&dialog_id);
                    self.timers.remove(&dialog_id);
                    self.update_refresh_disabled.remove(&dialog_id);
                    self.legs.remove(&LegId::from("caller"));
                    self.unregister_dialog_owner(&dialog_id).await;
                    self.server.dialog_layer.remove_dialog(&dialog_id);
                    self.update_snapshot_cache();
                    return Ok(());
                }
                self.update_leg_state(&LegId::from("caller"), LegState::Ended);
                self.meta.pending_transfer = None;

                // Our own teardown BYE also emits a Terminated event. Keep an
                // earlier root cause (for example RTP timeout or autohangup).
                match reason {
                    TerminatedReason::UacBye => {
                        if self.meta.hangup_reason.is_none() {
                            self.meta.hangup_reason = Some(CallRecordHangupReason::ByCaller);
                            self.meta.hangup_by_side = Some("local".to_string());
                            // On direct outbound UAS calls the remote UAC is
                            // the originating seat when the caller leg owns that role.
                            let originating_agent_call = self.context.dialplan.direction == DialDirection::Outbound
                                || (self.context.dialplan.direction == DialDirection::Internal
                                    && self.leg_remote_is_agent(&LegId::from("callee")));
                            if originating_agent_call
                                && !self.primary_leg_uac
                                && self.legs.get(&LegId::from("caller"))
                                    .is_some_and(|leg| leg.leg_role() == "agent")
                            {
                                self.meta.hangup_by_side =
                                    Some(self.caller_remote_bye_side().to_string());
                            }
                        }
                        info!(session_id = %self.id, "Caller initiated hangup (UacBye)");
                    }
                    TerminatedReason::UasBye => {
                        if self.meta.hangup_reason.is_none() {
                            self.meta.hangup_reason = Some(CallRecordHangupReason::ByCallee);
                            // In an originate the remote UAS is the dialed
                            // participant. The session pin can name the CTI agent.
                            if self.primary_leg_uac {
                                self.meta.hangup_by_side =
                                    Some(self.caller_remote_bye_side().to_string());
                            }
                        }
                        info!(session_id = %self.id, "Callee initiated hangup (UasBye) on caller dialog");
                    }
                    _ => {
                        debug!(session_id = %self.id, ?reason, "Caller dialog terminated with reason");
                    }
                }

                let callee_ids: Vec<_> = self
                    .callee_dialogs
                    .iter()
                    .map(|entry| entry.key().clone())
                    .collect();
                self.pending_hangup.extend(callee_ids);
                // If an app (voicemail / IVR record / csat) is recording when the
                // caller hangs up, finalize the recording now so the app receives
                // RecordingComplete and can persist (e.g. save the voicemail)
                // before we cancel the event loop. persist is spawned, so a brief
                // bounded grace is enough for on_record_complete to kick it off.
                self.finalize_recording_for_app_shutdown().await;
                self.cancel_token.cancel();
                if self.app_runtime.is_running() {
                    // A teardown BYE must not overwrite an earlier system cause.
                    let exit_reason = match self.meta.hangup_reason.as_ref() {
                        Some(
                            CallRecordHangupReason::ByCaller
                            | CallRecordHangupReason::ByCallee
                            | CallRecordHangupReason::Canceled,
                        ) => crate::call::app::ExitReason::RemoteHangup(
                            self.meta.hangup_reason.clone(),
                        ),
                        None if matches!(reason, TerminatedReason::UacCancel) => {
                            crate::call::app::ExitReason::RemoteHangup(Some(
                                CallRecordHangupReason::Canceled,
                            ))
                        }
                        _ => crate::call::app::ExitReason::Hangup,
                    };
                    let _ = self
                        .app_runtime
                        .stop_app_with_exit_reason(Some("caller_hangup".to_string()), exit_reason)
                        .await;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Release the caller leg after an outbound agent hand-off, keeping the
    /// in-session app and the customer (callee) connection alive. The caller is
    /// the REFER/blind transferor that has already left (its BYE terminated the
    /// dialog); only its leg/dialog bookkeeping is retired here. Mirrors the
    /// callee-side "Unpaired leg terminated; active call continues" branch.
    async fn release_transferor_caller_leg(&mut self, dialog_id: &rsipstack::dialog::DialogId) {
        info!(
            session_id = %self.id,
            %dialog_id,
            "Transferor caller leg released; in-session app continues on the customer leg"
        );
        // The transferor of a pending customer-anchored blind transfer hung up
        // after initiating it (RFC 5589: the transfer proceeds). The transfer
        // is real — mark it so CDR/RWI keep the transferred semantics while
        // the pending hand-off completes at the target's answer edge.
        let transfer_initiated = self
            .pending_customer_transfer_release
            .as_ref()
            .is_some_and(|pending| pending.agent_leg == LegId::from("caller"));
        if transfer_initiated {
            self.mark_transferred_with(None);
        }
        self.update_leg_state(&LegId::from("caller"), LegState::Ended);
        self.pending_hangup.remove(dialog_id);
        self.unregister_dialog_owner(dialog_id).await;
        self.server.dialog_layer.remove_dialog(dialog_id);
        self.legs.retain_dialogs_by_dialog_id(dialog_id);
        self.unschedule_timer(dialog_id);
        self.timers.remove(dialog_id);
        self.update_refresh_disabled.remove(dialog_id);
        // Drop the caller leg (and detach it from the media bridge) when it is
        // still registered. The remote/queued BYE already terminated its
        // dialog, so no BYE is queued back; a server-driven API transfer may
        // have released the leg already (then this is dialog bookkeeping only).
        if self.legs.contains_key(&LegId::from("caller")) {
            if let Err(error) = self
                .handle_remove_leg(LegId::from("caller"), Some("transferor_bye".to_string()))
                .await
            {
                warn!(session_id = %self.id, %error, "Failed to remove transferor caller leg");
            }
        }
        // The caller dialog is gone; `caller_dialog_id()` now falls back to the
        // surviving customer dialog for any later teardown BYE.
        self.caller_dialog = None;
        self.update_media_path().await;
        self.update_snapshot_cache();
    }

    /// Release the agent leg for a server-driven (API) customer-anchored
    /// transfer — no transferor BYE arrives, so the leg is retired here and the
    /// agent-disconnect hooks fire, mirroring `HangupAgentLeg`.
    pub(super) async fn release_api_transfer_agent_leg(&mut self, agent_leg: &LegId) {
        if !self.legs.contains_key(agent_leg) {
            return;
        }
        // Leg-scoped hook context: the departing agent resolves from THE
        // LEG, not from the session attribution — the caller may have already
        // handed the session attribution to the transfer target (deferred
        // release, `PendingCustomerTransferRelease`).
        let mut ctx = self.session_hook_ctx_for_leg(agent_leg);
        if let Err(error) = self
            .handle_remove_leg(agent_leg.clone(), Some("api_transfer".to_string()))
            .await
        {
            warn!(session_id = %self.id, %error,
                "Failed to release agent leg after customer-anchored transfer");
        }
        self.mark_transferred_with(None);
        ctx.transferred = true;
        for hook in self.server.session_hooks.iter() {
            hook.on_agent_disconnected(&ctx, &*self.app_runtime).await;
        }
    }

    async fn handle_dialog_info(
        &mut self,
        side: DialogSide,
        dialog_id: &rsipstack::dialog::DialogId,
        request: rsipstack::sip::Request,
        tx_handle: TransactionHandle,
    ) -> Result<()> {
        // Resolve which leg this dialog belongs to (dynamic agent legs are
        // first-class — the legacy caller/callee sides don't cover them).
        let dialog_leg = self.leg_id_for_dialog(&dialog_id.to_string());
        if self.conference.is_some() {
            // Conference participants have no single SIP peer. In particular,
            // do not forward INFO to their previous point-to-point peer.
            tx_handle.respond(StatusCode::OK, None, None).await.ok();
            return Ok(());
        }
        let content_type = Self::request_content_type(&request);
        let is_dtmf = content_type
            .as_deref()
            .is_some_and(|ct| ct.contains("application/dtmf-relay"));
        let body_text = String::from_utf8_lossy(request.body());
        let is_picture_fast_update =
            Self::is_picture_fast_update_info(content_type.as_deref(), &body_text);

        let leg_label = match side {
            DialogSide::Caller => "caller",
            DialogSide::Callee => "callee",
        };

        if is_dtmf {
            let application_bound = self.app_media_leg.read().is_some();
            let input_leg = dialog_leg
                .as_ref()
                .map(|leg| leg.as_str())
                .unwrap_or(leg_label);
            if application_bound && !Self::accepts_application_input(&self.app_media_leg, input_leg)
            {
                // A retained transferor must not drive the customer's successor menu.
                tx_handle.respond(StatusCode::OK, None, None).await.ok();
                return Ok(());
            }
            info!(session_id = %self.id,
                session_id = %self.context.session_id,
                "✓ Received SIP INFO with DTMF (application/dtmf-relay content type)"
            );
            debug!(session_id = %self.id,
                session_id = %self.context.session_id,
                body = %body_text,
                "INFO DTMF message body"
            );
            if let Some(digit_char) = parse_dtmf_digit(&body_text) {
                let application_leg = self
                    .app_media_leg
                    .read()
                    .clone()
                    .unwrap_or_else(|| LegId::from("caller"));
                forward_dtmf_event(
                    digit_char,
                    input_leg,
                    application_leg.as_str(),
                    &self.context.session_id,
                    &self.app_runtime,
                    &self.server.rwi_gateway,
                    &self.bridge_dtmf_tx,
                    &self.bridge_trace_context,
                    &self.bridge_dtmf_digits,
                    &self.context.original_caller,
                    &self.context.original_callee,
                    super::util::trace_sip_headers(&self.app_runtime).await,
                    self.leg_role_of(leg_label),
                );
            }
            // Forward DTMF INFO to the peer dialog
            let peer_side = match side {
                DialogSide::Caller => "callee",
                DialogSide::Callee => "caller",
            };
            let forward_result = match side {
                DialogSide::Caller => {
                    // Forward to the connected callee dialog
                    match self.meta.connected_callee_dialog_id.clone() {
                        Some(callee_id) => match self.server.dialog_layer.get_dialog(&callee_id) {
                            Some(dlg) => {
                                let fwd_headers = vec![rsipstack::sip::Header::ContentType(
                                    rsipstack::sip::headers::ContentType::from(
                                        "application/dtmf-relay",
                                    ),
                                )];
                                Self::send_info_to_dialog(
                                    &dlg,
                                    fwd_headers,
                                    request.body().to_vec(),
                                )
                                .await
                            }
                            None => Ok(()),
                        },
                        None => Ok(()),
                    }
                }
                DialogSide::Callee => {
                    // Forward to the caller (server) dialog
                    match self.caller_dialog.as_ref() {
                        Some(server_dialog) => {
                            let fwd_headers = vec![rsipstack::sip::Header::ContentType(
                                rsipstack::sip::headers::ContentType::from(
                                    "application/dtmf-relay",
                                ),
                            )];
                            server_dialog
                                .info(Some(fwd_headers), Some(request.body().to_vec()))
                                .await
                                .map(|_| ())
                                .map_err(|e| anyhow::anyhow!(e))
                        }
                        None => Ok(()),
                    }
                }
            };
            if let Err(e) = forward_result {
                warn!(session_id = %self.id,
                    session_id = %self.context.session_id,
                    error = %e,
                    "Failed to forward SIP INFO DTMF to {}", peer_side
                );
            } else {
                debug!(session_id = %self.id,
                    session_id = %self.context.session_id,
                    "Forwarded SIP INFO DTMF to {}", peer_side
                );
            }
        } else if is_picture_fast_update {
            self.handle_picture_fast_update(side).await;
        } else if content_type
            .as_deref()
            .is_some_and(|ct| ct.contains(RUSTPBX_COMMAND_CT))
        {
            self.handle_rustpbx_info_command(&body_text, dialog_leg, &tx_handle)
                .await?;
            // Do NOT forward to peer — this is a PBX-internal command
            return Ok(());
        } else {
            debug!(session_id = %self.id,
                session_id = %self.context.session_id,
                ct = ?content_type,
                "Received SIP INFO without recognized content type"
            );
        }
        tx_handle
            .respond(rsipstack::sip::StatusCode::OK, None, None)
            .await
            .ok();
        Ok(())
    }

    /// Parse the music parameter from INFO command params, returning an
    /// optional [`MediaSource`] that can be passed to Hold or used directly.
    fn parse_info_music_param(
        params: &serde_json::Value,
    ) -> Option<crate::call::domain::MediaSource> {
        params.get("music").and_then(Self::parse_info_media_source)
    }

    /// Pure function: map an INFO action + params to a [`CallCommand`].
    /// Does NOT access `self` — can be unit-tested in isolation.
    /// Returns `None` for unknown/no-op actions.
    pub(crate) fn parse_info_command(
        action: &str,
        params: Option<&serde_json::Value>,
        parsed: &serde_json::Value,
    ) -> Option<CallCommand> {
        match action {
            "media.play" | "media.inject_start" => {
                let source = params
                    .and_then(|p| p.get("source"))
                    .and_then(Self::parse_info_media_source)
                    .unwrap_or(MediaSource::Silence);
                Some(CallCommand::Play {
                    leg_id: params
                        .and_then(|p| p.get("leg_id"))
                        .and_then(|v| v.as_str())
                        .map(LegId::new),
                    source,
                    options: Some(crate::call::domain::PlayOptions {
                        loop_playback: params
                            .and_then(|p| p.get("loop"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        await_completion: false,
                        interrupt_on_dtmf: params
                            .and_then(|p| p.get("interrupt_on_dtmf"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        track_id: None,
                        send_progress: false,
                        // `side_only: true` disables the opposite-leg mirror —
                        // the named `leg_id` (default caller) is then the only
                        // ear. Default false keeps the legacy mirror behaviour.
                        side_only: params
                            .and_then(|p| p.get("side_only"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                    }),
                })
            }
            "media.stop" | "media.inject_stop" => Some(CallCommand::StopPlayback {
                leg_id: params
                    .and_then(|p| p.get("leg_id"))
                    .and_then(|v| v.as_str())
                    .map(LegId::new),
            }),
            "record.start" => Some(CallCommand::StartRecording {
                config: crate::call::domain::RecordConfig {
                    unique_id: None,
                    discard: None,
                    path: params
                        .and_then(|p| p.get("path"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    max_duration_secs: params
                        .and_then(|p| p.get("max_duration"))
                        .and_then(|v| v.as_u64().map(|d| d as u32)),
                    beep: params
                        .and_then(|p| p.get("beep"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true),
                    format: params
                        .and_then(|p| p.get("format"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    channels: params
                        .and_then(|p| p.get("channels"))
                        .and_then(|v| v.as_u64().map(|c| c as u16)),
                    mono_caller_only: params
                        .and_then(|p| p.get("mono_caller_only"))
                        .and_then(|v| v.as_bool()),
                    segment_type: params
                        .and_then(|p| p.get("type").or_else(|| p.get("segment_type")))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    segment_id: params
                        .and_then(|p| p.get("id").or_else(|| p.get("segment_id")))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    label: params
                        .and_then(|p| p.get("label"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    notify_app: params
                        .and_then(|p| p.get("notify_app"))
                        .and_then(|v| v.as_bool()),
                },
            }),
            "record.stop" => Some(CallCommand::StopRecording),
            "hold" => Some(CallCommand::Hold {
                leg_id: LegId::new(
                    params
                        .and_then(|p| p.get("leg_id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("caller"),
                ),
                music: params.and_then(Self::parse_info_music_param),
            }),
            "unhold" => Some(CallCommand::Unhold {
                leg_id: LegId::new(
                    params
                        .and_then(|p| p.get("leg_id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("caller"),
                ),
            }),
            "consult.initiate" => Some(CallCommand::Hold {
                leg_id: LegId::new(
                    params
                        .and_then(|p| p.get("leg_id"))
                        .and_then(|v| v.as_str())
                        .or_else(|| parsed.get("call_id").and_then(|v| v.as_str()))
                        .unwrap_or("caller"),
                ),
                music: None,
            }),
            "consult.cancel" => Some(CallCommand::Unhold {
                leg_id: LegId::new(
                    params
                        .and_then(|p| p.get("leg_id"))
                        .and_then(|v| v.as_str())
                        .or_else(|| parsed.get("call_id").and_then(|v| v.as_str()))
                        .unwrap_or("caller"),
                ),
            }),
            _ => None,
        }
    }

    /// Handle a rustpbx JSON command received via SIP INFO with
    /// `application/vnd.rustpbx+json` content type.  The command is dispatched
    /// asynchronously through the session command channel and the INFO request
    /// is always acknowledged with 200 OK.
    ///
    /// For `ivr.exec` the handler performs the hold synchronously and then
    /// enqueues the `StartApp` command, so the callee is held before the IVR
    /// starts on the caller side.
    async fn handle_rustpbx_info_command(
        &mut self,
        body: &str,
        dialog_leg: Option<LegId>,
        tx_handle: &TransactionHandle,
    ) -> Result<()> {
        let parsed: serde_json::Value = match serde_json::from_str(body) {
            Ok(v) => v,
            Err(e) => {
                warn!(session_id = %self.id,
                    session_id = %self.context.session_id,
                    error = %e,
                    body = %body,
                    "SIP INFO rustpbx command: invalid JSON"
                );
                tx_handle
                    .respond(rsipstack::sip::StatusCode::OK, None, None)
                    .await
                    .ok();
                return Ok(());
            }
        };

        // Determine action — support both `action` and legacy `cmd` fields
        let action = parsed
            .get("action")
            .and_then(|v| v.as_str())
            .or_else(|| parsed.get("cmd").and_then(|v| v.as_str()))
            .unwrap_or_default()
            .to_string();

        let params = parsed.get("params");

        if action == "record.stop_segment" {
            return self
                .handle_recording_segment_stop_info(params, dialog_leg, tx_handle)
                .await;
        }

        // ── ivr.exec: bundled IVR execution (hold callee + start app) ──
        if action == "ivr.exec" {
            return self
                .handle_ivr_exec_command(params.cloned(), dialog_leg, tx_handle)
                .await;
        }

        // ── app.start / app.stop: generic non-bundled app control ──
        if action == "app.start" {
            let app_name = params
                .and_then(|p| p.get("app_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("ivr")
                .to_string();
            let app_params = params.and_then(|p| p.get("app_params")).cloned();
            let cmd = CallCommand::StartApp {
                app_name,
                params: app_params,
                auto_answer: false,
            };
            Self::send_or_log_cmd(&self.cmd_tx, cmd, &action, &self.context.session_id);
            tx_handle
                .respond(rsipstack::sip::StatusCode::OK, None, None)
                .await
                .ok();
            return Ok(());
        }

        if action == "app.stop" {
            let cmd = CallCommand::StopApp { reason: None };
            Self::send_or_log_cmd(&self.cmd_tx, cmd, &action, &self.context.session_id);
            tx_handle
                .respond(rsipstack::sip::StatusCode::OK, None, None)
                .await
                .ok();
            return Ok(());
        }

        let cmd: Option<CallCommand> = Self::parse_info_command(&action, params, &parsed);

        match cmd {
            Some(cmd) => {
                Self::send_or_log_cmd(&self.cmd_tx, cmd, &action, &self.context.session_id)
            }
            None => {
                warn!(session_id = %self.id,
                    session_id = %self.context.session_id,
                    action = %action,
                    "SIP INFO rustpbx command: unknown action"
                );
            }
        }

        tx_handle
            .respond(rsipstack::sip::StatusCode::OK, None, None)
            .await
            .ok();
        Ok(())
    }

    /// Helper to send a command to the session command channel with logging.
    pub(super) fn send_or_log_cmd(
        cmd_tx: &Option<mpsc::Sender<CallCommand>>,
        cmd: CallCommand,
        action: &str,
        session_id: &str,
    ) {
        if let Some(tx) = cmd_tx {
            if let Err(e) = tx.try_send(cmd) {
                warn!(
                    session_id = %session_id,
                    action = %action,
                    error = %e,
                    "SIP INFO rustpbx command: failed to enqueue"
                );
            } else {
                info!(
                    session_id = %session_id,
                    action = %action,
                    "SIP INFO rustpbx command accepted"
                );
            }
        }
    }

    async fn handle_recording_segment_stop_info(
        &mut self,
        params: Option<&serde_json::Value>,
        dialog_leg: Option<LegId>,
        transaction: &TransactionHandle,
    ) -> Result<()> {
        let text = |key| {
            params
                .and_then(|p| p.get(key))
                .and_then(|v| v.as_str())
                .filter(|value| !value.trim().is_empty())
        };
        let Some((label, unique_id)) = text("label").zip(text("unique_id")) else {
            transaction
                .respond(StatusCode::BadRequest, None, None)
                .await?;
            return Ok(());
        };
        let ours = self.active_recording.as_ref().is_some_and(|active| {
            active.segment_type == "agent" && active.label == label && active.unique_id == unique_id
        });
        let completed = self.completed_recording_segments.iter().any(|segment| {
            segment.segment_type == "agent"
                && segment.label == label
                && segment.unique_id.as_deref() == Some(unique_id)
        });
        let ack = serde_json::json!({"unique_id": unique_id, "stopped": true})
            .to_string()
            .into_bytes();
        if ours {
            // Execute in the receiving loop: queue acceptance is not recorder completion.
            let result = self.stop_and_publish_recording().await;
            // A failed finalize consumes the backend; a later Ok(None) is not success.
            let finalized = matches!(&result, Ok(Some(_)))
                && self.completed_recording_segments.iter().any(|segment| {
                    segment.segment_type == "agent"
                        && segment.label == label
                        && segment.unique_id.as_deref() == Some(unique_id)
                });
            if !finalized {
                let error = result.err().unwrap_or_else(|| {
                    anyhow!("recording finalization did not publish the requested segment")
                });
                warn!(session_id = %self.id, %unique_id, %error, "Recording segment stop failed");
                self.record_trace(
                    crate::call_errors::TraceEvent::new(
                        crate::call_errors::TraceKind::Recording,
                        "Recording segment stop failed to finalize the recorder",
                    )
                    .severity(crate::call_errors::ErrSeverity::Warn)
                    .code(crate::callrecord::recording_upload::recording_trace_codes::STOP_FAILED)
                    .detail(serde_json::json!({
                        "label": label,
                        "unique_id": unique_id,
                        "error": error.to_string(),
                    })),
                );
                transaction
                    .respond(StatusCode::ServerInternalError, None, None)
                    .await?;
                return Ok(());
            }
        } else if !completed {
            let upstream_peer = self
                .context
                .cookie
                .get_extension::<crate::call::CallerPeerContext>()
                .and_then(|peer| peer.0.parse::<std::net::SocketAddr>().ok())
                .is_some_and(|peer| self.server.cluster_peer_ips.contains(&peer.ip()));
            if upstream_peer
                && dialog_leg
                    .as_ref()
                    .is_some_and(|leg| leg.as_str() != "caller")
                && let Some(dialog) = self.caller_dialog.clone()
            {
                let transaction = transaction.clone();
                let label = label.to_string();
                let unique_id = unique_id.to_string();
                let cancel = self.cancel_token.clone();
                // Only downstream-to-upstream requests may traverse a peer chain.
                // The origin owns retries; intermediate nodes forward one attempt.
                tokio::spawn(async move {
                    let result = tokio::select! {
                        _ = cancel.cancelled() => Err(anyhow!("session ended during recording stop")),
                        result = Self::send_recording_segment_stop_once(&dialog, &label, &unique_id) => result,
                    };
                    let (status, body) = match result {
                        Ok(()) => (StatusCode::OK, Some(ack)),
                        Err(_) => (StatusCode::ServiceUnavailable, None),
                    };
                    let _ = transaction.respond(status, None, body).await;
                });
                return Ok(());
            }
            // A missing recorder is not proof that this identity was finalized.
            // This 404 is the smoking gun for "the promised agent recording
            // never started upstream" — log it and surface it in the CDR
            // timeline (it used to be completely silent).
            warn!(session_id = %self.id,
                session_id = %self.context.session_id,
                label = %label,
                unique_id = %unique_id,
                "record.stop_segment: no active or completed agent segment matches this identity"
            );
            self.record_trace(
                crate::call_errors::TraceEvent::new(
                    crate::call_errors::TraceKind::Recording,
                    "Peer record.stop_segment matched no segment on this node",
                )
                .severity(crate::call_errors::ErrSeverity::Warn)
                .code(crate::callrecord::recording_upload::recording_trace_codes::PEER_SEGMENT_STOP_NOT_FOUND)
                .detail(serde_json::json!({
                    "label": label,
                    "unique_id": unique_id,
                })),
            );
            transaction
                .respond(StatusCode::NotFound, None, None)
                .await?;
            return Ok(());
        }
        transaction.respond(StatusCode::OK, None, Some(ack)).await?;
        Ok(())
    }

    async fn send_recording_segment_stop_once(
        dialog: &InviteDialog,
        label: &str,
        unique_id: &str,
    ) -> Result<()> {
        let body = serde_json::json!({
            "action": "record.stop_segment",
            "params": {"label": label, "unique_id": unique_id},
        })
        .to_string()
        .into_bytes();
        let headers = vec![rsipstack::sip::Header::ContentType(
            RUSTPBX_COMMAND_CT.into(),
        )];
        let response = tokio::time::timeout(
            RECORDING_STOP_TIMEOUT,
            dialog.info(Some(headers), Some(body)),
        )
        .await??
        .ok_or_else(|| anyhow!("upstream dialog is not confirmed"))?;
        if response.status_code != StatusCode::OK {
            return Err(anyhow!("recording stop rejected: {}", response.status_code));
        }
        let ack: serde_json::Value = serde_json::from_slice(response.body())?;
        if ack.get("unique_id").and_then(|v| v.as_str()) != Some(unique_id)
            || ack.get("stopped").and_then(|v| v.as_bool()) != Some(true)
        {
            return Err(anyhow!("peer did not confirm recording finalization"));
        }
        Ok(())
    }

    async fn request_recording_segment_stop(
        dialog: &InviteDialog,
        label: &str,
        unique_id: &str,
    ) -> Result<()> {
        for attempt in 0..RECORDING_STOP_ATTEMPTS {
            match Self::send_recording_segment_stop_once(dialog, label, unique_id).await {
                Ok(()) => return Ok(()),
                Err(error) if attempt + 1 == RECORDING_STOP_ATTEMPTS => return Err(error),
                Err(_) => tokio::time::sleep(RECORDING_STOP_RETRY_DELAY).await,
            }
        }
        unreachable!("recording stop attempt budget is positive")
    }

    async fn fail_ivr_exec_start(&mut self, reason: String) {
        {
            let mut extensions = self.extensions.write();
            if extensions
                .get::<crate::proxy::proxy_call::ivr_exec_hook::IvrExecState>()
                .is_none()
            {
                return;
            }
            extensions.insert(crate::proxy::proxy_call::ivr_exec_hook::IvrExecResult {
                app_execution_id: None,
                status: "failed".to_string(),
                reason,
                routing_target: None,
                collected: Default::default(),
                trace: Vec::new(),
                duration_ms: 0,
                completion_time: chrono::Utc::now().to_rfc3339(),
            });
        }
        let _ = self.handle_app_exited(None).await;
        let held_leg = {
            let mut extensions = self.extensions.write();
            let held_leg = extensions
                .get::<crate::proxy::proxy_call::ivr_exec_hook::IvrExecState>()
                .and_then(|state| state.held_leg.clone());
            extensions.remove::<crate::proxy::proxy_call::ivr_exec_hook::IvrExecState>();
            extensions.remove::<crate::proxy::proxy_call::ivr_exec_hook::IvrExecResult>();
            extensions.remove::<crate::proxy::proxy_call::ivr_exec_hook::IvrExecRouteHints>();
            held_leg
        };
        if let Some(leg_id) = held_leg
            && let Err(error) = self.handle_unhold(leg_id.clone()).await
        {
            warn!(session_id = %self.id, leg = %leg_id, %error,
                "Failed to release IVR exec hold after start failure");
        }
    }

    /// Resolve a route-point URI through the same matcher used by transfer flows.
    pub(super) async fn resolve_route_point(
        &self,
        route_point: &str,
        caller: &rsipstack::sip::Uri,
        carry_headers: Option<Vec<rsipstack::sip::Header>>,
    ) -> Result<Option<crate::config::RouteResult>> {
        let realm = self.server.proxy_config.load().select_realm("");
        let target = crate::call::build_sip_uri(route_point, &realm);
        let target_uri = rsipstack::sip::Uri::try_from(target.as_str())
            .map_err(|error| anyhow!("invalid route-point target: {error}"))?;
        super::util::route_leg(
            &self.server,
            &target_uri,
            caller,
            caller,
            carry_headers,
            &self.context.dialplan.direction,
            self.context.cookie.for_established_call(),
        )
        .await
    }

    /// Handle `ivr.exec` — bundled IVR execution.
    ///
    /// 1. Writes [`IvrExecState`] to session extensions
    /// 2. Holds callee + plays hold music (reuses the propagate-hold path)
    /// 3. Enqueues `StartApp` via the command channel
    async fn handle_ivr_exec_command(
        &mut self,
        params: Option<serde_json::Value>,
        dialog_leg: Option<LegId>,
        tx_handle: &TransactionHandle,
    ) -> Result<()> {
        let session_id = self.context.session_id.clone();
        let p = params.as_ref();
        let request_id = p
            .and_then(|p| p.get("request_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut app_name = p
            .and_then(|p| p.get("app"))
            .and_then(|v| v.as_str())
            .unwrap_or("ivr")
            .to_string();
        let ivr_params = p.and_then(|p| p.get("ivr_params")).cloned();
        let route_point = p
            .and_then(|p| p.get("route_point"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                ivr_params
                    .as_ref()
                    .and_then(|v| v.get("route_point"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            });
        let ivr_name = p
            .and_then(|p| p.get("ivr_name"))
            .and_then(|v| v.as_str())
            .map(|value| value.to_string());
        let route_point = route_point
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let ivr_name = ivr_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if route_point.is_some() == ivr_name.is_some() {
            warn!(
                session_id = %self.id,
                "ivr.exec requires exactly one of route_point or ivr_name"
            );
            tx_handle
                .respond(rsipstack::sip::StatusCode::BadRequest, None, None)
                .await
                .ok();
            return Ok(());
        }
        if self
            .extensions
            .read()
            .get::<crate::proxy::proxy_call::ivr_exec_hook::IvrExecState>()
            .is_some()
        {
            tx_handle
                .respond(rsipstack::sip::StatusCode::BusyHere, None, None)
                .await
                .ok();
            return Ok(());
        }
        let mut base_params = None;
        let mut route_context = None;
        let mut route_hints = None;
        if let Some(route_point) = route_point {
            let caller = self
                .context
                .dialplan
                .caller
                .clone()
                .ok_or_else(|| anyhow!("ivr.exec route point has no caller identity"))?;
            let current_headers = self
                .app_runtime
                .current_app_invocation()
                .await
                .map(|context| context.sip_headers)
                .or_else(|| {
                    self.app_runtime
                        .app_context()
                        .map(|context| context.call_info.sip_headers.clone())
                })
                .unwrap_or_default();
            let carry_headers = current_headers
                .iter()
                .map(|(name, value)| rsipstack::sip::Header::Other(name.clone(), value.clone()))
                .collect::<Vec<_>>();
            let route_result = match self
                .resolve_route_point(
                    route_point,
                    &caller,
                    (!carry_headers.is_empty()).then_some(carry_headers),
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    warn!(session_id = %self.id, route_point, %error,
                        "ivr.exec route point is invalid");
                    tx_handle
                        .respond(rsipstack::sip::StatusCode::BadRequest, None, None)
                        .await
                        .ok();
                    return Ok(());
                }
            };
            match route_result {
                Some(crate::config::RouteResult::Application {
                    option,
                    app_name: routed_app,
                    app_params,
                    hints,
                    ..
                }) => {
                    app_name = routed_app;
                    base_params = app_params;
                    let mut inherited_headers = current_headers.clone();
                    // flowname selects the routed application flow and is
                    // therefore authoritative only when produced by this
                    // route. Preserve ordinary call-context headers.
                    inherited_headers.retain(|name, _| !name.eq_ignore_ascii_case("flowname"));
                    route_context = Some(crate::call::app::AppRouteContext {
                        callee: route_point.to_string(),
                        sip_headers: crate::call::app::merge_sip_headers(
                            &inherited_headers,
                            option.headers.as_deref().unwrap_or_default(),
                        ),
                        variables: Default::default(),
                    });
                    route_hints = hints;
                }
                Some(crate::config::RouteResult::Abort(status, _)) => {
                    tx_handle.respond(status, None, None).await.ok();
                    return Ok(());
                }
                _ => {
                    warn!(session_id = %self.id, route_point,
                        "ivr.exec route point did not resolve to an application");
                    tx_handle
                        .respond(rsipstack::sip::StatusCode::NotFound, None, None)
                        .await
                        .ok();
                    return Ok(());
                }
            }
        } else if let Some(ivr_name) = ivr_name {
            let file = self.server.data_context.resolve_ivr_file(ivr_name).await;
            base_params = Some(serde_json::json!({ "file": file }));
        }
        let app_params = merge_ivr_exec_app_params(base_params, ivr_params, route_point);
        let hold_agent = p
            .and_then(|p| p.get("hold_agent"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let webhook_url = p
            .and_then(|p| p.get("webhook_url"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let metadata = p
            .and_then(|p| p.get("metadata"))
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let override_music = p
            .and_then(|p| p.get("music"))
            .and_then(Self::parse_info_media_source);

        // 1. Write IvrExecState so the post-exit hook can reconstruct the result.
        // The initiating leg is whoever sent the INFO on (the agent's dynamic
        // leg in the multi-leg model — NOT necessarily the legacy "callee").
        // Falling back to "callee" keeps the single-callee behaviour intact.
        let caller_initiated = dialog_leg
            .as_ref()
            .map(|leg| leg.as_str() == "caller")
            .unwrap_or(true);
        let initiator_leg = dialog_leg
            .filter(|leg| leg.as_str() != "caller")
            .unwrap_or_else(|| LegId::from("callee"));
        let held_leg_id = if caller_initiated {
            self.legs
                .iter()
                .find(|(id, leg)| id.as_str() != "caller" && leg.state == LegState::Connected)
                .map(|(id, _)| id.clone())
                .unwrap_or_else(|| LegId::from("callee"))
        } else {
            initiator_leg.clone()
        };
        {
            let mut ext = self.extensions.write();
            ext.insert(crate::proxy::proxy_call::ivr_exec_hook::IvrExecState {
                app_execution_id: None,
                request_id: request_id.clone(),
                held_leg: if hold_agent {
                    Some(held_leg_id.clone())
                } else {
                    None
                },
                initiator_leg: initiator_leg.clone(),
                webhook_url,
                app_name: app_name.clone(),
                metadata,
            });
            if let Some(hints) = route_hints {
                ext.insert(crate::proxy::proxy_call::ivr_exec_hook::IvrExecRouteHints::new(hints));
            }
        }

        // 2. Hold the agent leg + play music (use override_music if provided,
        // else default). The app must not start unless hold negotiation succeeds.
        if hold_agent {
            if let Err(e) = self.handle_hold(held_leg_id.clone(), override_music).await {
                warn!(session_id = %self.id,
                    session_id = %self.context.session_id,
                    leg = %held_leg_id,
                    error = %e,
                    "ivr.exec: hold of initiator leg failed"
                );
                self.fail_ivr_exec_start("hold_failed".to_string()).await;
                tx_handle
                    .respond(rsipstack::sip::StatusCode::ServerInternalError, None, None)
                    .await
                    .ok();
                return Ok(());
            }
        }

        // 3. Start the app on the caller leg.
        let cmd = match route_context {
            Some(route_context) => CallCommand::StartAppWithRouteContext {
                app_name,
                params: Some(app_params),
                auto_answer: false,
                route_context,
            },
            None => CallCommand::StartApp {
                app_name,
                params: Some(app_params),
                auto_answer: false,
            },
        };
        let enqueued = self
            .cmd_tx
            .as_ref()
            .is_some_and(|tx| tx.try_send(cmd).is_ok());
        if !enqueued {
            warn!(session_id = %self.id, "ivr.exec command could not be enqueued");
            self.fail_ivr_exec_start("app_enqueue_failed".to_string())
                .await;
            tx_handle
                .respond(rsipstack::sip::StatusCode::ServerInternalError, None, None)
                .await
                .ok();
            return Ok(());
        }
        info!(session_id = %session_id, action = "ivr.exec", "SIP INFO rustpbx command accepted");

        // Ack the INFO immediately.
        tx_handle
            .respond(rsipstack::sip::StatusCode::OK, None, None)
            .await
            .ok();
        Ok(())
    }

    /// Convert a JSON value to a domain [`MediaSource`] using the same
    /// convention as the RWI `MediaSource` (source_type + uri/uris).
    fn parse_info_media_source(src: &serde_json::Value) -> Option<MediaSource> {
        let source_type = src
            .get("source_type")
            .and_then(|v| v.as_str())
            .unwrap_or("file");
        match source_type {
            "files" => {
                // Multi-URL: use the first URI as a single file for now.
                // Full multi-URL playback will be added in a follow-up.
                let uri = src
                    .get("uris")
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.first())
                    .and_then(|v| v.as_str());
                uri.map(|u| MediaSource::File {
                    path: u.to_string(),
                })
            }
            "file" | "url" => {
                let uri = src.get("uri").and_then(|v| v.as_str())?;
                if source_type == "url" {
                    Some(MediaSource::Url {
                        url: uri.to_string(),
                    })
                } else {
                    Some(MediaSource::File {
                        path: uri.to_string(),
                    })
                }
            }
            "silence" => Some(MediaSource::Silence),
            _ => None,
        }
    }

    fn request_content_type(request: &rsipstack::sip::Request) -> Option<String> {
        request.headers.iter().find_map(|h| {
            if let rsipstack::sip::Header::ContentType(ct) = h {
                Some(ct.value().to_lowercase())
            } else {
                None
            }
        })
    }

    fn is_picture_fast_update_info(content_type: Option<&str>, body: &str) -> bool {
        content_type.is_some_and(|ct| ct.contains("application/media_control+xml"))
            && body.to_ascii_lowercase().contains("picture_fast_update")
    }

    async fn handle_picture_fast_update(&self, requester_side: DialogSide) {
        // Video is passed through at the SDP layer (MediaBridge does not manage
        // video). Keyframe requests are forwarded by the peer's RTP transport.
        debug!(session_id = %self.id,
            session_id = %self.context.session_id,
            side = ?requester_side,
            "picture_fast_update handled at the SDP/transport layer"
        );
    }

    async fn handle_dialog_notify(
        &mut self,
        dialog_id: DialogId,
        request: rsipstack::sip::Request,
        tx_handle: TransactionHandle,
    ) -> Result<()> {
        let _ = tx_handle
            .respond(rsipstack::sip::StatusCode::OK, None, None)
            .await;

        if !has_event_package(&request.headers, "refer") {
            return Ok(());
        }
        let body = String::from_utf8_lossy(request.body());
        let Some(sip_status) = parse_sipfrag_status(&body) else {
            return Ok(());
        };
        let terminated =
            get_header_value(&request.headers, "Subscription-State").is_some_and(|state| {
                state
                    .split(';')
                    .next()
                    .is_some_and(|phase| phase.trim().eq_ignore_ascii_case("terminated"))
            });
        if let Some(pending) = &self.pending_relayed_refer {
            if pending.transferee_dialog != dialog_id || !terminated || sip_status < 200 {
                return Ok(());
            }
            let pending = self
                .pending_relayed_refer
                .take()
                .expect("pending REFER was checked");
            let status = if (200..300).contains(&sip_status) {
                // The replacement now owns the conversation. Retire the
                // original dialog only after notifying the transferor.
                self.meta
                    .hangup_reason
                    .get_or_insert(CallRecordHangupReason::ByRefer);
                self.pending_hangup.insert(self.caller_dialog_id());
                sip_status
            } else {
                match self
                    .run_transfer_room_fallback(&pending.source_dialog, &pending.replaces)
                    .await
                {
                    Ok(()) => 200,
                    Err((status, reason)) => {
                        warn!(session_id = %self.id, call_id = %pending.source_dialog.call_id,
                            transferee_call_id = %dialog_id.call_id,
                            leg = "transferee", direction = "peer_to_pbx",
                            sip_status, status, %reason, "Relayed attended REFER and PBX handoff failed");
                        status
                    }
                }
            };
            self.finish_attended_refer(&pending.source_dialog, &pending.refer_to, status)
                .await;
        } else if dialog_id == self.caller_dialog_id()
            && self
                .legs
                .iter()
                .any(|(_, leg)| leg.state == LegState::Ending)
        {
            // The legacy server-originated blind REFER marks its source
            // Ending on 202. An expired or unrelated attended NOTIFY must
            // never release an otherwise active original call.
            self.emit_refer_event(
                sip_status,
                None,
                crate::call::domain::ReferNotifyEventType::Notify,
            )
            .await;
            if (200..300).contains(&sip_status) {
                self.meta
                    .hangup_reason
                    .get_or_insert(CallRecordHangupReason::ByRefer);
                self.pending_hangup.insert(dialog_id);
            }
        }
        Ok(())
    }

    /// Send a REFER NOTIFY with a hard ceiling so a doomed transaction
    /// cannot starve the single-threaded session loop.
    pub(super) async fn notify_refer_bounded(
        dialog: &InviteDialog,
        status: rsipstack::sip::StatusCode,
        sub_state: &str,
    ) -> Result<Option<rsipstack::sip::Response>> {
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            dialog.notify_refer(status, sub_state),
        )
        .await
        {
            Ok(result) => result.map_err(|e| anyhow!("REFER NOTIFY failed: {}", e)),
            Err(_) => Err(anyhow!("REFER NOTIFY timed out after 5s")),
        }
    }

    /// Own the REFER subscription and transfer operation in the same task.
    pub(super) async fn handle_inbound_refer(
        &mut self,
        dialog_id: rsipstack::dialog::DialogId,
        target: String,
        headers: HashMap<String, String>,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
    ) -> Result<()> {
        let Some(rsipstack::dialog::dialog::Dialog::Invite(dialog)) =
            self.server.dialog_layer.get_dialog(&dialog_id)
        else {
            return Err(anyhow!("REFER dialog no longer exists: {}", dialog_id));
        };
        // A failed NOTIFY transaction must not prevent the accepted transfer
        // from running: the phone may already have sent BYE.
        if let Err(error) = Self::notify_refer_bounded(&dialog, StatusCode::Trying, "active").await
        {
            warn!(session_id = %self.id, %error, "Failed to send initial REFER NOTIFY");
        } else {
            info!(session_id = %self.id, "Sent initial REFER NOTIFY: 100 Trying");
        }
        if let Some(room) = self
            .server
            .conference_server
            .list_conferences_detail()
            .await
            .into_iter()
            .find(|room| room.focus_uri.as_deref() == Some(target.as_str()))
        {
            // Conference join via REFER is a transfer flow (three-way /
            // merge): stash the origin before the join mutates the session
            // so the conference_* and later call_* events of this call
            // carry `transfer_source`. Keep-first — an origin captured by
            // an earlier transfer step must not be degraded.
            if let Some(ref transferor) = self.leg_id_for_dialog(&dialog_id.to_string()) {
                let source = self.transfer_source_snapshot(transferor).await;
                self.stash_transfer_source_if_unset(source);
            }
            let result = self
                .handle_join_conference_peer(room.id.0.clone(), dialog_id)
                .await;
            let status = match &result {
                Ok(leg) => {
                    info!(session_id = %self.id, room = %room.id.0, %leg, "Existing call joined SIP conference");
                    self.emit_typed_rwi_event(&crate::rwi::ConferenceJoined {
                        conf_id: room.id.0.clone(),
                        call_id: self.context.session_id.clone(),
                        leg_id: self.participant_leg(leg).to_string(),
                        leg_role: self.leg_role_of(leg.as_str()),
                    });
                    StatusCode::OK
                }
                Err(error) => {
                    warn!(session_id = %self.id, %error, "Conference REFER attachment failed");
                    StatusCode::ServerInternalError
                }
            };
            if let Err(error) =
                Self::notify_refer_bounded(&dialog, status, "terminated;reason=noresource").await
            {
                warn!(session_id = %self.id, %error, "Failed to send final conference REFER NOTIFY");
            }
            // Keep the transferor's old dialog until its own BYE.
            return result.map(|_| ());
        }
        let transferor = self.leg_id_for_dialog(&dialog_id.to_string());
        if let Some(ref leg_id) = transferor {
            if !self.pending_refers.is_empty() {
                let _ = Self::notify_refer_bounded(
                    &dialog,
                    StatusCode::RequestPending,
                    "terminated;reason=noresource",
                )
                .await;
                return Ok(());
            }
            if let transfer::TransferTarget::Sip { uri, .. } =
                transfer::parse_transfer_target(&target)
            {
                let target_leg = LegId::new(format!("transfer-{}", uuid::Uuid::new_v4()));
                let source = self.transfer_source_snapshot(leg_id).await;
                self.stash_transfer_source(source.clone());
                // Resolve the registered target in add_leg_body after routing.
                self.pending_refers.insert(
                    target_leg.clone(),
                    PendingRefer {
                        dialog,
                        transferor: leg_id.clone(),
                        target: target.clone(),
                        source,
                    },
                );
                info!(session_id = %self.id, %target, %target_leg,
                    "REFER stage: target leg dialing");
                self.meta.transfer_in_progress = true;
                self.sync_rtp_timeout_pause();
                if let Err(error) = self
                    .handle_add_leg(
                        uri,
                        Some(target_leg.clone()),
                        vec![],
                        Some(LegId::from("caller")),
                        None,
                    )
                    .await
                {
                    let status = error
                        .downcast_ref::<transfer::BlindTransferDialError>()
                        .map(|error| error.code)
                        .unwrap_or(500);
                    self.finish_pending_refer(&target_leg, status).await;
                    return Err(error);
                }
                self.update_snapshot_cache();
                // LegConnected/LegFailed finishes this REFER. Keep processing
                // the original dialogs while the independent target rings.
                return Ok(());
            }
        }
        // `target` is consumed by the hand-off below; keep copies for the
        // transferred-leg timeline stamped on success.
        let refer_target = target.clone();
        let refer_kind =
            transfer::transfer_target_type_str(&transfer::parse_transfer_target(&refer_target))
                .unwrap_or("sip")
                .to_string();
        let result = if let Some(ref leg_id) = transferor {
            self.handle_transfer(
                leg_id.clone(),
                target,
                false,
                transfer::TransferDisposition::Refer,
                callee_state_rx,
                headers,
            )
            .await
        } else {
            Err(transfer::BlindTransferDialError {
                code: 481,
                message: "Unknown transferor dialog".to_string(),
            }
            .into())
        };
        if result.is_ok() {
            if let Some(leg_id) = transferor.as_ref() {
                // The application owns caller media now. Retain the exact
                // REFER source leg and its dialog until its own BYE.
                if self.bridge.contains_leg(leg_id) {
                    self.clear_bridge().await;
                }
            }
            if self.meta.connected_callee_dialog_id.as_ref() == Some(&dialog_id) {
                self.meta.connected_callee_dialog_id = None;
                self.meta.connected_callee = None;
            }
            // A REFER hand-off to an application successor (queue / IVR /
            // route point / …) takes the transferor out of the call, but —
            // unlike the SIP-target path (`finish_pending_refer`) and the
            // Sip/Bridge target branches — nothing stamped the transfer, so
            // the transferor's later BYE was never classified as a transfer
            // exit (`transferred_agent_context` returned None) and the CC
            // hook never closed its agent recording segment: the segment
            // kept rolling over the successor stage. Stamp it here,
            // mirroring `finish_pending_refer`. The flag is sticky; the
            // guard also avoids a duplicate leg-timeline event when a
            // Bridge target branch has already marked.
            if !self.meta.transferred {
                self.mark_transferred_with(Some(serde_json::json!({
                    "target": refer_target,
                    "kind": refer_kind,
                })));
            }
        }
        let status = match &result {
            Ok(()) => 200,
            Err(error) => error
                .downcast_ref::<transfer::BlindTransferDialError>()
                .map(|e| e.code)
                .unwrap_or(500),
        };
        if let Err(error) = Self::notify_refer_bounded(
            &dialog,
            StatusCode::from(status),
            "terminated;reason=noresource",
        )
        .await
        {
            warn!(session_id = %self.id, %error, status, "Failed to send final REFER NOTIFY");
        } else {
            info!(session_id = %self.id, status, "Sent final REFER NOTIFY");
        }
        result
    }

    /// Resolve the remote participant of B's old dialog and attach its media.
    pub(super) async fn handle_join_conference_peer(
        &mut self,
        conference_id: String,
        dialog_id: rsipstack::dialog::DialogId,
    ) -> Result<LegId> {
        use crate::call::domain::LegState;
        let caller = self
            .caller_dialog
            .as_ref()
            .ok_or_else(|| anyhow!("Caller dialog is gone"))?;
        let callee_leg = self.resolve_transfer_leg();
        let callee = self.legs.get_dialog(&callee_leg);
        let peer = if caller.id() == dialog_id && caller.state().is_confirmed() {
            callee
                .filter(|dialog| dialog.state().is_confirmed())
                .map(|_| callee_leg)
        } else if callee
            .is_some_and(|dialog| dialog.id() == dialog_id && dialog.state().is_confirmed())
        {
            Some(LegId::from("caller"))
        } else {
            None
        }
        .ok_or_else(|| anyhow!("Dialog is not a connected call endpoint"))?;
        if !self.pending_refers.is_empty()
            || !self
                .legs
                .get(&peer)
                .is_some_and(|leg| matches!(leg.state, LegState::Connected | LegState::Hold))
        {
            return Err(anyhow!("Conference peer is unavailable"));
        }
        if let Some(conference) = &self.conference {
            if conference.leg_id == peer && conference.conference_id.0 == conference_id {
                return Ok(peer);
            }
            return Err(anyhow!("Session already has a conference participant"));
        }
        if let Some(room) = self
            .server
            .conference_server
            .get_conference_id_for_leg(&self.participant_leg(&peer))
            .await
        {
            if room.0 == conference_id {
                return Ok(peer);
            }
            return Err(anyhow!("Peer already belongs to another conference"));
        }
        let pre_transfer_state = self.legs.get(&peer).map(|leg| leg.state);
        self.prepare_conference_leg(&peer).await?;
        let result = async {
            self.handle_join_mixer_leg(conference_id.clone(), peer.clone())
                .await?;
            if self.conference.is_none() {
                let room = crate::call::runtime::ConferenceId::from(conference_id.as_str());
                let commands = self
                    .cmd_tx
                    .clone()
                    .ok_or_else(|| anyhow!("Session command queue is closed"))?;
                self.server
                    .conference_server
                    .manager_raw()
                    .bind_participant_session(&room, &self.participant_leg(&peer), commands)?;
                self.conference = Some(ConferenceAttachment {
                    leg_id: peer.clone(),
                    conference_id: room,
                    pre_transfer_state,
                });
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = result {
            self.leave_conference_leg(&peer, None).await.ok();
            if let Some(previous) = pre_transfer_state {
                self.restore_conference_peer(&peer, previous).await;
            }
            return Err(error);
        }
        self.sync_rtp_timeout_pause();
        Ok(peer)
    }

    pub(super) async fn rollback_attended_room(
        &mut self,
        room: &crate::call::runtime::ConferenceId,
    ) -> bool {
        let Some((leg, previous)) = self.conference.as_ref()
            .filter(|attachment| &attachment.conference_id == room)
            .and_then(|attachment| Some((attachment.leg_id.clone(), attachment.pre_transfer_state?)))
        else {
            return false;
        };
        if let Err(error) = self.leave_conference_leg(&leg, None).await {
            warn!(session_id = %self.id, %leg, %error, "Failed to detach transfer room participant");
        }
        self.restore_conference_peer(&leg, previous).await;
        true
    }

    async fn restore_conference_peer(&mut self, leg: &LegId, previous: LegState) {
        self.update_leg_state(leg, previous);
        if previous == LegState::Hold {
            if let Err(error) = self.apply_hold_media(leg, None).await {
                warn!(session_id = %self.id, %leg, %error, "Failed to restore hold media after transfer rollback");
            }
            let restored = async {
                let sdp = self.generate_sdp_for_side(leg, true)?;
                self.send_reinvite_to_leg(leg, sdp).await
            }.await;
            if let Err(error) = restored {
                warn!(session_id = %self.id, %leg, %error, "Failed to restore held dialog after transfer rollback");
            }
        }
        self.update_media_path().await;
        self.sync_rtp_timeout_pause();
    }

    pub(super) async fn prepare_conference_leg(&mut self, leg: &LegId) -> Result<()> {
        if !self.pending_refers.is_empty()
            || !self.legs.get(leg).is_some_and(|l| {
                matches!(
                    l.state,
                    crate::call::domain::LegState::Connected | crate::call::domain::LegState::Hold
                )
            })
        {
            return Err(anyhow!("Bridge endpoint is unavailable"));
        }
        let dialog = if leg.as_str() == "caller" {
            self.caller_dialog.clone()
        } else {
            self.legs.get_dialog(leg).and_then(|d| match d {
                rsipstack::dialog::dialog::Dialog::Invite(d) => Some(d.clone()),
                _ => None,
            })
        };
        if dialog.as_ref().is_some_and(|d| d.state().is_terminated()) {
            return Err(anyhow!("Bridge endpoint is gone"));
        }
        if self.media_leg(leg).is_none() {
            let dialog = dialog
                .ok_or_else(|| anyhow!("Bridge endpoint has neither media nor a SIP dialog"))?;
            let mode = self
                .legs
                .get_transport(leg)
                .unwrap_or_else(|| self.caller_transport_mode());
            let (peer, offer) = self.create_leg_peer(leg, mode.clone()).await?;
            // Bounded re-INVITE: never park the session loop on a stale contact.
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                dialog.reinvite(Some(Self::sdp_headers()), Some(offer.into_bytes())),
            )
            .await
            .map_err(|_| anyhow!("conference re-INVITE timed out after 15s"))??
            .ok_or_else(|| anyhow!("Bridge media anchoring timed out"))?;
            if response.status_code.kind() != rsipstack::sip::StatusCodeKind::Successful {
                peer.stop();
                return Err(anyhow!(
                    "Bridge media anchoring rejected: {}",
                    response.status_code
                ));
            }
            let answer = String::from_utf8_lossy(response.body()).into_owned();
            peer.apply_sdp(&answer, rustrtc::SdpType::Answer).await?;
            peer.accept();
            self.attach_media_leg(leg, peer);
            self.legs.set_transport(leg.clone(), mode);
            self.legs.set_answer(leg.clone(), answer);
        } else if self
            .legs
            .get(leg)
            .is_some_and(|l| l.state == crate::call::domain::LegState::Hold)
        {
            let sdp = self.generate_sdp_for_side(leg, false)?;
            self.send_reinvite_to_leg(leg, sdp).await?;
        }
        self.update_leg_state(leg, crate::call::domain::LegState::Connected);
        if let Some(peer) = self.media_leg(leg) {
            peer.resume_rtp_timeout();
            peer.set_ingress_quiet_expected(false);
        }
        Ok(())
    }

    /// Hold can suspend media without changing the selected conversation.
    fn is_caller_peer(&self, leg_id: &LegId) -> bool {
        if self.conference.is_some() {
            return false;
        }
        // After an outbound hand-off, the customer/target pair has no caller
        // leg. A live caller outside the pair still belongs to a consultation.
        if self.bridge.legs.len() == 2
            && (self.bridge.contains_leg(&LegId::from("caller"))
                || !self.legs.contains_key(&LegId::from("caller")))
        {
            return leg_id.as_str() != "caller" && self.bridge.contains_leg(leg_id);
        }
        self.meta
            .connected_callee_dialog_id
            .as_ref()
            .and_then(|id| self.leg_id_for_dialog(&id.to_string()))
            .is_some_and(|id| id == *leg_id)
    }

    async fn finish_pending_refer(&mut self, target_leg: &LegId, status: u16) {
        let Some(pending) = self.pending_refers.remove(target_leg) else {
            return;
        };
        self.meta.transfer_in_progress = false;
        if status == 200 {
            if !self.server.session_hooks.is_empty() {
                let ctx = self.session_hook_ctx();
                for hook in self.server.session_hooks.iter() {
                    hook.on_call_connected(&ctx).await;
                }
                self.sync_agent_context_to_rwi_meta();
            }
            self.mark_transferred_with(Some(
                serde_json::json!({"target": pending.target, "kind": "sip"}),
            ));
            self.emit_typed_rwi_event(&crate::rwi::CallTransferred {
                call_id: self.context.session_id.clone(),
                transfer_target: Some(pending.target),
                transfer_target_type: Some("sip".to_string()),
                transfer_source: pending.source,
                direction: self.transfer_event_direction(),
            });
        } else {
            self.handle_remove_leg(target_leg.clone(), None).await.ok();
        }
        self.sync_rtp_timeout_pause();
        self.update_snapshot_cache();
        if let Err(error) = Self::notify_refer_bounded(
            &pending.dialog,
            StatusCode::from(status),
            "terminated;reason=noresource",
        )
        .await
        {
            warn!(session_id = %self.id, %error, status, "Failed to send final REFER NOTIFY");
        } else {
            info!(session_id = %self.id, status, "Sent final REFER NOTIFY");
        }
        if status != 200 && pending.dialog.state().is_terminated() {
            self.handle_start_return_app().await;
        }
    }

    async fn handle_callee_state(&mut self, state: DialogState) -> Result<()> {
        debug!(session_id = %self.id,
            session_id = %self.context.session_id,
            state = %state,
            "Callee dialog state"
        );
        match state {
            DialogState::Confirmed(dialog_id, _response) => {
                if let Some(handle) = self
                    .server
                    .active_call_registry
                    .get_handle(&self.id.to_string())
                {
                    self.server
                        .active_call_registry
                        .register_dialog_identity(&dialog_id, handle);
                }
                if let Some(leg_id) = self.leg_id_for_dialog(&dialog_id.to_string())
                    && !self.legs.is_trunk(&leg_id)
                {
                    // Customer-anchored blind transfer: the confirmed dialog
                    // may beat the queued LegConnected command (separate
                    // channels). Hand the attribution over HERE so the leg's
                    // answer event and the CC attribution below carry the
                    // TARGET agent. The pending goes BACK into the slot with
                    // `attribution_handed_over` set: the release half must
                    // wait for the LegConnected command, whose arm accepts
                    // the answer SDP and settles the customer↔target bridge
                    // BEFORE the transferor removal re-runs the media path
                    // (an un-negotiated target would be dropped as the
                    // unpaired leg). `take_..` is idempotent.
                    let mut pending_customer_transfer =
                        self.take_pending_customer_transfer_for(&leg_id);
                    if let Some(pending) = pending_customer_transfer.take() {
                        pending_customer_transfer =
                            Some(self.begin_pending_customer_transfer(pending));
                    }
                    if let Some(pending) = pending_customer_transfer.take() {
                        self.pending_customer_transfer_release = Some(pending);
                    }
                    // Confirmation belongs to this dialog, including a retained
                    // unbridged participant. Do not undo its negotiated hold.
                    if self.leg_prev_state(&leg_id) != Some(LegState::Hold) {
                        self.update_leg_state(&leg_id, LegState::Connected);
                    }
                    // Stamp agent identity when the confirmed leg is a
                    // registered agent (transfer B-leg / app hand-off dial).
                    // Without this the CC hook's end-of-call attribution falls
                    // back to the session parties, which after an IVR B-leg
                    // hand-off still point at the app URI — the answered
                    // agent lost their cc_calls row entirely and, once a
                    // later transfer replaced the parties, the row drifted
                    // to the transfer target (prd 2026-11-10).
                    let endpoint = self.legs.get(&leg_id).and_then(|leg| leg.endpoint.clone());
                    if let Some(agent) = self.leg_agent_id(endpoint.as_deref()).await
                        && self.pinned_agent_id().is_none()
                    {
                        if let Some(leg) = self.legs.get_mut(&leg_id)
                            && leg.agent_id.is_none()
                        {
                            leg.agent_id = Some(agent.clone());
                        }
                        Self::set_pinned_agent_id(&self.extensions, &agent);
                        info!(
                            session_id = %self.id,
                            leg_id = %leg_id,
                            agent = %agent,
                            "confirmed leg stamped with agent identity"
                        );
                    }
                }
                info!(session_id = %self.id,
                    session_id = %self.context.session_id,
                    "Callee dialog confirmed"
                );
            }
            DialogState::Updated(dialog_id, request, tx_handle) => {
                self.handle_updated_dialog(DialogSide::Callee, dialog_id, request, tx_handle)
                    .await?;
            }
            DialogState::Notify(dialog_id, request, tx_handle) => {
                self.handle_dialog_notify(dialog_id, request, tx_handle)
                    .await?;
            }
            DialogState::Terminated(terminated_dialog_id, reason) => {
                let connected_callee_terminated =
                    self.meta.connected_callee_dialog_id.as_ref() == Some(&terminated_dialog_id);
                let tracked_callee_terminated =
                    self.callee_dialogs.contains_key(&terminated_dialog_id);

                let terminated_leg = self.leg_id_for_dialog(&terminated_dialog_id.to_string());
                // Customer BYE while a customer-anchored transfer is pending:
                // nobody is left to serve — abort the pending hand-off and end
                // the session (teardown BYEs the still-dialing target leg).
                if self
                    .pending_customer_transfer_release
                    .as_ref()
                    .is_some_and(|pending| terminated_leg.as_ref() == Some(&pending.customer_leg))
                {
                    if matches!(reason, TerminatedReason::UasBye) {
                        self.record_callee_remote_bye(terminated_leg.as_ref());
                    }
                    self.handle_hangup(&HangupCommand::all(
                        self.meta.hangup_reason.clone(),
                        None,
                    ))
                    .await;
                    return Ok(());
                }
                // 发起即释放 echo: the transferor was already released
                // server-side (dial-time release — its leg and dialog
                // bookkeeping are gone, hence no terminated_leg / tracking).
                // The released device's own BYE races in afterwards; retire
                // the dialog and keep the customer↔target bridge alive — the
                // generic cascade below would CANCEL the still-ringing
                // transfer target (production 2026-11-15: the whole
                // transferred call dropped; the queue_e2e ACW case: 487 at
                // the target).
                if self.meta.transferred
                    && terminated_leg.is_none()
                    && !tracked_callee_terminated
                    && !connected_callee_terminated
                {
                    self.pending_hangup.remove(&terminated_dialog_id);
                    self.unschedule_timer(&terminated_dialog_id);
                    self.timers.remove(&terminated_dialog_id);
                    self.update_refresh_disabled.remove(&terminated_dialog_id);
                    self.unregister_dialog_owner(&terminated_dialog_id).await;
                    self.server
                        .dialog_layer
                        .remove_dialog(&terminated_dialog_id);
                    self.update_snapshot_cache();
                    info!(session_id = %self.id,
                        dialog_id = %terminated_dialog_id,
                        "Released transferor's late BYE — transferred bridge preserved");
                    return Ok(());
                }
                let application_peer_terminated = self
                    .app_media_leg
                    .read()
                    .as_ref()
                    .is_some_and(|target| Some(target) == terminated_leg.as_ref());
                let conference_leg = terminated_leg.as_ref().is_some_and(|leg| {
                    self.conference
                        .as_ref()
                        .is_some_and(|conference| &conference.leg_id == leg)
                });
                let retained_room_leg = conference_leg
                    && self.conference.as_ref().is_some_and(|room| room.pre_transfer_state.is_some());
                let conference_survives = if let Some(leg) = &terminated_leg {
                    self.detach_ended_conference_leg(leg, None).await
                } else {
                    false
                };
                let unpaired = conference_leg
                    || conference_survives
                    || terminated_leg.as_ref().is_some_and(|id| {
                        !self.is_caller_peer(id)
                            && self.legs.get(id).is_some_and(|leg| {
                                matches!(leg.state, LegState::Connected | LegState::Hold)
                            })
                    });
                if let Some(leg) = terminated_leg.as_ref() {
                    self.notify_transferred_agent_disconnected(leg, retained_room_leg).await;
                }
                self.pending_hangup.remove(&terminated_dialog_id);
                self.callee_dialogs.remove(&terminated_dialog_id);
                self.legs.retain_dialogs_by_dialog_id(&terminated_dialog_id);
                self.unschedule_timer(&terminated_dialog_id);
                self.timers.remove(&terminated_dialog_id);
                self.update_refresh_disabled.remove(&terminated_dialog_id);
                self.unregister_dialog_owner(&terminated_dialog_id).await;
                // The remote BYE already terminated this leg; remove it before dropping
                // its guard so guard cleanup does not send a second BYE back.
                self.server
                    .dialog_layer
                    .remove_dialog(&terminated_dialog_id);
                self.callee_guards
                    .retain(|guard| guard.id() != &terminated_dialog_id);

                if application_peer_terminated {
                    // After the transferor leaves, this leg owns the running app;
                    // its BYE ends the session rather than leaving an orphan IVR.
                    if matches!(reason, TerminatedReason::UasBye) {
                        self.record_callee_remote_bye(terminated_leg.as_ref());
                    }
                    self.handle_hangup(&HangupCommand::all(
                        Some(CallRecordHangupReason::ByCallee),
                        None,
                    ))
                    .await;
                    return Ok(());
                }
                if unpaired {
                    if let Some(leg_id) = terminated_leg {
                        self.legs.remove(&leg_id);
                    }
                    self.update_snapshot_cache();
                    debug!(session_id = %self.id, dialog_id = %terminated_dialog_id, "Unpaired leg terminated; active call continues");
                    return Ok(());
                }

                if !tracked_callee_terminated && !connected_callee_terminated {
                    debug!(session_id = %self.id,
                        dialog_id = %terminated_dialog_id,
                        ?reason,
                        "Ignoring terminated untracked callee dialog"
                    );
                    return Ok(());
                }

                if self.meta.connected_callee_dialog_id.is_some() && !connected_callee_terminated {
                    debug!(session_id = %self.id,
                        dialog_id = %terminated_dialog_id,
                        connected_dialog_id = ?self.meta.connected_callee_dialog_id,
                        ?reason,
                        "Ignoring terminated non-connected callee dialog"
                    );
                    return Ok(());
                }

                if let Some(pending) = self
                    .pending_refers
                    .values()
                    .find(|p| p.dialog.id() == terminated_dialog_id)
                {
                    let transferor = pending.transferor.clone();
                    self.legs.remove(&transferor);
                    self.meta.connected_callee_dialog_id = None;
                    self.meta.connected_callee = None;
                    self.update_snapshot_cache();
                    return Ok(());
                }

                self.update_leg_state(&LegId::from("callee"), LegState::Ended);

                // A BYE cascaded from the caller leg is not a new root cause.
                // Only populate the reason when nothing recorded it earlier.
                match &reason {
                    TerminatedReason::UasBye => {
                        self.record_callee_remote_bye(terminated_leg.as_ref());
                        info!(session_id = %self.id, "Callee initiated hangup (UasBye)");
                    }
                    TerminatedReason::UacBye => {
                        if self.meta.hangup_reason.is_none() {
                            self.meta.hangup_reason = Some(CallRecordHangupReason::ByCaller);
                            self.meta.hangup_by_side = Some("local".to_string());
                        }
                        info!(session_id = %self.id, "Caller initiated hangup (UacBye) on callee dialog");
                    }
                    _ => {
                        debug!(session_id = %self.id, ?reason, "Callee dialog terminated with reason");
                    }
                }

                if connected_callee_terminated {
                    self.meta.connected_callee = None;
                    self.meta.connected_callee_dialog_id = None;

                    // Run the unified post-disconnect handler directly (CSAT
                    // hooks first, then return_app, then hangup).
                    if self.meta.transferred && !self.legs.contains_key(&LegId::from("caller")) {
                        // The customer owns the session after the transferor
                        // leaves, even while the transferor's BYE is in flight.
                        self.handle_hangup(&HangupCommand::all(
                            self.meta.hangup_reason.clone(),
                            None,
                        ))
                        .await;
                    } else if !self
                        .caller_dialog
                        .as_ref()
                        .is_none_or(|d| d.state().is_terminated())
                    {
                        self.handle_start_return_app().await;
                    }
                } else {
                    let (code, reason_str) = match reason {
                        TerminatedReason::UasBusy => {
                            (Some(StatusCode::BusyHere), Some("Busy Here".to_string()))
                        }
                        TerminatedReason::UasDecline => {
                            (Some(StatusCode::Decline), Some("Decline".to_string()))
                        }
                        TerminatedReason::UasBye => (None, None),
                        TerminatedReason::Timeout => (
                            Some(StatusCode::RequestTimeout),
                            Some("Request Timeout".to_string()),
                        ),
                        TerminatedReason::ProxyError(status_code) => {
                            (Some(status_code), Some("Proxy Error".to_string()))
                        }
                        TerminatedReason::ProxyAuthRequired => (
                            Some(StatusCode::ProxyAuthenticationRequired),
                            Some("Proxy Authentication Required".to_string()),
                        ),
                        TerminatedReason::UasOther(status_code) => (Some(status_code), None),
                        _ => (
                            Some(StatusCode::ServerInternalError),
                            Some("Internal Error".to_string()),
                        ),
                    };

                    if let Some(code) = code {
                        info!(session_id = %self.id,
                            session_id = %self.context.session_id,
                            status_code = code.code(),
                            reason_text = %code.text(),
                            "Callee rejected the call"
                        );
                        self.meta.last_error = Some((code.clone(), reason_str.clone()));
                        self.meta.invite_final_status.get_or_insert(code.code());
                        if self.meta.hangup_reason.is_none() {
                            self.meta.hangup_reason =
                                Some(sip_status_to_hangup_reason(code.code()));
                        }

                        // If the callee extension has voicemail enabled, chain to
                        // voicemail instead of passing the rejection to the caller.
                        // This covers busy, no-answer, offline, decline, etc.
                        if self.context.dialplan.voicemail_enabled
                            && !self
                                .caller_dialog
                                .as_ref()
                                .is_none_or(|d| d.state().is_terminated())
                        {
                            if let Some(ext) = extract_sip_username(&self.context.original_callee) {
                                info!(session_id = %self.id,
                                    session_id = %self.context.session_id,
                                    extension = %ext,
                                    status = %code.code(),
                                    "Voicemail enabled for callee, starting voicemail app instead of rejecting"
                                );
                                if self.start_voicemail_app(&ext).await.is_ok() {
                                    // Voicemail app took over — don't reject the caller.
                                    return Ok(());
                                }
                                warn!(session_id = %self.id,
                                    session_id = %self.context.session_id,
                                    extension = %ext,
                                    "Voicemail app failed to start, falling back to rejection"
                                );
                            }
                        }

                        if matches!(code.code(), 408 | 480 | 486 | 487) {}
                        if let Err(e) = self
                            .reject_with_tone(
                                code.code(),
                                code.text().to_string(),
                                reason_str.clone(),
                            )
                            .await
                        {
                            warn!(session_id = %self.context.session_id, error = %e, "Failed to send rejection response to caller");
                        }
                    }
                }
            }
            DialogState::Options(_, _, tx_handle) => {
                let code = if crate::shutdown::is_draining() {
                    rsipstack::sip::StatusCode::ServerInternalError
                } else {
                    rsipstack::sip::StatusCode::OK
                };
                tx_handle.respond(code, None, None).await.ok();
            }
            DialogState::Info(dialog_id, request, tx_handle) => {
                if self
                    .leg_id_for_dialog(&dialog_id.to_string())
                    .is_some_and(|id| {
                        !self.is_caller_peer(&id)
                            && !Self::accepts_application_input(&self.app_media_leg, id.as_str())
                    })
                {
                    // There is no selected peer or caller application for this
                    // participant's DTMF/video/control input to affect.
                    tx_handle.respond(StatusCode::OK, None, None).await.ok();
                    return Ok(());
                }
                self.handle_dialog_info(DialogSide::Callee, &dialog_id, request, tx_handle)
                    .await?;
            }
            _ => {}
        }
        Ok(())
    }

    pub async fn execute_dialplan(
        &mut self,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
    ) -> Result<(), CalleeError> {
        let flow = self.context.dialplan.flow.clone();
        self.execute_flow(&flow, callee_state_rx).await
    }

    /// Prepare caller media for queue/app audio playback.
    ///
    /// If the caller dialog is not yet confirmed (still in early/183 state),
    /// this answers the call (200 OK) so that audio can be played on the
    /// confirmed media bridge.  Used by the `CallCommand::Play` handler when
    /// the queue app plays hold music, busy prompts, etc.
    async fn prepare_queue_playback_media(&mut self) {
        if self
            .caller_dialog
            .as_ref()
            .is_some_and(|d| d.state().is_confirmed())
        {
            if self.media_leg(&LegId::from("caller")).is_none() {
                warn!(session_id = %self.context.session_id, "Queue playback: answered caller has no media peer");
            }
            return;
        }

        if let Err(error) = self.accept_call(None, None).await {
            warn!(session_id = %self.context.session_id,
                error = %error,
                "Queue playback: failed to prepare caller media before audio"
            );
        }
    }

    /// Start the queue app from a resolved [`QueuePlan`].
    ///
    /// Shared by both the route→queue dispatch (`execute_flow`) and the
    /// queue-transfer path (`handle_queue_transfer`).  Resolves custom targets
    /// (skill-groups), applies the optional `queue_location_enricher`, stores
    /// the resolved plan in `pending_queue`, then starts the "queue" app.
    pub(crate) async fn start_queue_app(
        &mut self,
        mut plan: crate::call::QueuePlan,
        overflow_overrides: Option<crate::call::app::QueueOverflowOverrides>,
    ) -> Result<()> {
        use crate::call::DialStrategy;

        let agents = match &plan.dial_strategy {
            Some(DialStrategy::Sequential(l)) => l.clone(),
            Some(DialStrategy::Parallel(l)) => l.clone(),
            None => Vec::new(),
        };

        // Broadcast `queue_joined` BEFORE agent resolution so it is strictly
        // the FIRST queue event of this entry — skill-group candidate /
        // assignment events emitted during `resolve_custom_targets` below must
        // never precede it. Uses the same display id the queue app factory
        // will put into `QueueConfig::name`, so every later queue event
        // (`queue_agent_offered`, `queue_left`, ...) matches. `skill_groups`
        // lists this entry's `skill-group:` dial targets (primary first).
        let mut skill_group_ids: Vec<String> = Vec::new();
        for l in &agents {
            let uri_str = l.aor.to_string();
            if let Some(id) = uri_str.strip_prefix("skill-group:") {
                let id = id.trim().to_string();
                if !id.is_empty() && !skill_group_ids.contains(&id) {
                    skill_group_ids.push(id);
                }
            }
        }
        let joined_at = Instant::now();
        let primary_skill_group = skill_group_ids.first().cloned();
        // Record entry before candidate lookup so the CDR timeline and wait
        // duration use the same queue boundary.
        let queue_name = plan.queue_name.clone();
        let queue_label = plan.label.clone().unwrap_or_default();
        let skill_group = primary_skill_group.clone().unwrap_or_default();
        let mut queue_detail = serde_json::json!({ "queue_name": queue_name });
        if !queue_label.is_empty() && queue_label != queue_name {
            queue_detail["queue_label"] = serde_json::Value::String(queue_label);
        }
        if !skill_group.is_empty() {
            queue_detail["skill_group"] = serde_json::Value::String(skill_group);
        }
        self.record_trace(
            crate::call_errors::TraceEvent::new(
                crate::call_errors::TraceKind::Queue,
                if queue_name.is_empty() {
                    "Entered queue".to_string()
                } else {
                    format!("Entered queue '{}'", queue_name)
                },
            )
            .severity(crate::call_errors::ErrSeverity::Info)
            .detail(queue_detail),
        );

        let joined_emitted = self.server.rwi_gateway.is_some();
        if joined_emitted {
            let gw = self.server.rwi_gateway.as_ref().unwrap().read();
            gw.broadcast(&crate::rwi::QueueJoined {
                call_id: self.context.session_id.clone(),
                queue_id: plan.display_queue_id(),
                skill_groups: (!skill_group_ids.is_empty()).then(|| skill_group_ids.clone()),
                // Absent == 0 so default-priority flows keep the exact same
                // wire payload as before the field existed.
                priority: (plan.priority != 0).then_some(plan.priority),
                // First entry into this queue app — the ACD re-entry counter
                // lives in the queue app (attempt >= 2 on agent-miss re-joins).
                attempt: None,
                agent_id: None,
            });
        }

        // Resolve custom targets (skill-groups → specific agents). Capture the
        // primary skill-group id BEFORE resolution rewrites the dial strategy —
        // the queue app factory needs it to resolve the escalation plan.
        let resolved_agents = self
            .resolve_custom_targets_with_priority(agents, plan.priority)
            .await;

        // Enrich via queue_location_enricher if configured
        let mut queue_enricher_setup = None;
        let caller_headers: Vec<rsipstack::sip::Header> = self
            .caller_dialog
            .as_ref()
            .map(|d| d.initial_request().headers.into())
            .unwrap_or_default();
        let direction_str = self.context.dialplan.direction.to_string();
        let caller =
            crate::models::call_record::extract_sip_username(&self.context.original_caller)
                .unwrap_or_else(|| self.context.original_caller.clone());
        let callee =
            crate::models::call_record::extract_sip_username(&self.context.original_callee)
                .unwrap_or_else(|| self.context.original_callee.clone());
        let queue_id_owned = plan.queue_name.clone();
        let queue_label_owned = plan
            .label
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| queue_id_owned.clone());
        // UUI `sg=` / screen-pop context: prefer the primary skill group
        // the queue actually dials (`skill-group:{id}` target); fall back
        // to the queue id for plain queues.
        let skill_owned = primary_skill_group
            .clone()
            .unwrap_or_else(|| queue_id_owned.clone());
        // UUI `ivr=` — set by `start_ivr_app` / IVR application flow so a
        // later queue dispatch carries the originating IVR short code.
        let ivr_owned = self.session_ext_get("ivr");
        // IVR entry stamp written when the app started (see the
        // `ivr` ext above) — carries "how long in IVR" into the
        // monitor's route context.
        let ivr_entered_at = self
            .session_ext_get("ivr_entered_at")
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
            .map(|t| t.with_timezone(&chrono::Utc));
        let ticket_id = other_header_ci(
            &caller_headers,
            &["X-CRM-Ticket-Id", "X-Ticket-Id", "X-CRM-Ticket"],
        );
        let customer_id = other_header_ci(&caller_headers, &["X-CRM-Customer-Id", "X-Customer-Id"]);
        let session_id_owned = self.context.session_id.to_string();
        // Queue entry stamp: wait-clock base for the monitor's meta-fallback
        // queued rows (shared `cc_acd_queue` row missing / reaped).
        let queue_entered_at = chrono::Utc::now();

        // Stamp the queue context meta UNCONDITIONALLY (not only when the
        // enricher is configured): the monitor derives the queued-state
        // fallback from these fields, so every queue entry must carry them.
        {
            let registry = self.server.active_call_registry.clone();
            let mut ctx = registry
                .get_context_meta(&session_id_owned)
                .unwrap_or_default();
            ctx.queue_id = Some(queue_id_owned.clone()).filter(|s| !s.is_empty());
            ctx.queue_name = Some(queue_label_owned.clone()).filter(|s| !s.is_empty());
            ctx.skill_group_id = Some(skill_owned.clone()).filter(|s| !s.is_empty());
            ctx.ivr_node_id = ivr_owned.clone();
            ctx.ivr_entered_at = ivr_entered_at;
            ctx.ticket_id = ticket_id.clone();
            ctx.customer_id = customer_id.clone();
            ctx.queue_entered_at = Some(queue_entered_at);
            registry.set_context_meta(session_id_owned.clone(), ctx);
        }

        let resolved_agents = if let Some(enricher) = &self.server.queue_location_enricher {
            // Capture the enrich context for the queue app: its dynamic
            // dial-list re-resolution (wait-retention assignment /
            // `resolve_agents`) must re-apply the enricher or the agent
            // INVITE loses the screen-pop headers on those paths.
            queue_enricher_setup = Some(crate::call::app::queue::QueueLocationEnricherSetup {
                enricher: enricher.clone(),
                session_id: session_id_owned.clone(),
                queue_name: queue_label_owned.clone(),
                queue_id: queue_id_owned.clone(),
                caller: caller.clone(),
                callee: callee.clone(),
                direction: direction_str.clone(),
                skill_group_id: Some(skill_owned.clone()),
                ivr_node_id: ivr_owned.clone(),
                caller_headers: caller_headers.clone(),
            });
            enricher
                .enrich(
                    resolved_agents,
                    &crate::proxy::call::QueueEnrichContext {
                        session_id: &session_id_owned,
                        queue_name: &queue_label_owned,
                        queue_id: &queue_id_owned,
                        caller: &caller,
                        callee: &callee,
                        direction: &direction_str,
                        skill_group_id: Some(&skill_owned),
                        ivr_node_id: ivr_owned.as_deref(),
                        caller_headers: &caller_headers,
                    },
                )
                .await
        } else {
            resolved_agents
        };

        let is_parallel = matches!(plan.dial_strategy, Some(DialStrategy::Parallel(_)));
        let agent_uris: Vec<String> = resolved_agents.iter().map(|l| l.aor.to_string()).collect();

        // The queue app dials from `plan.dial_strategy`, so write the resolved
        // locations back into the plan. Custom targets (skill-groups) that
        // resolved to zero reachable agents become an empty strategy — the
        // queue app then plays the busy prompt and executes its fallback
        // instead of dialing the raw `skill-group:` URI as if it were a SIP
        // contact (which would leave the caller on hold music forever).
        plan.dial_strategy = Some(if is_parallel {
            DialStrategy::Parallel(resolved_agents)
        } else {
            DialStrategy::Sequential(resolved_agents)
        });

        info!(session_id = %self.id,
            queue = %plan.queue_name,
            agents = agent_uris.len(),
            parallel = is_parallel,
            "Starting queue app"
        );

        // Authoritative queue metadata for hooks, CDR, abandon detection and
        // cc_* / RWI webhook correlation (`session_hook_ctx` reads CallMeta).
        let queue_id = if !plan.queue_name.is_empty() {
            plan.queue_name.clone()
        } else if let Some(label) = plan.label.as_ref().filter(|s| !s.is_empty()) {
            label.clone()
        } else {
            String::new()
        };
        if !queue_id.is_empty() {
            self.meta.queue_name = Some(queue_id);
        }
        if let Some(label) = plan.label.as_ref().filter(|s| !s.is_empty()) {
            self.meta.queue_label = Some(label.clone());
        }
        if let Some(sg) = primary_skill_group.as_ref().filter(|s| !s.is_empty()) {
            self.meta.skill_group_id = Some(sg.clone());
        }

        let has_resolved_agents = !agent_uris.is_empty();

        // PBX-wide queue wait music (`[proxy] queue_hold_music`, falling
        // back to `[proxy] hold_music` — see `ProxyConfig::queue_wait_music`):
        // the queue's own `[queues.<name>.hold]` always wins; the global
        // default fills the gap so callers wait with holding music instead of
        // the agent ringback (two distinct sounds: queued vs agent ringing).
        // Single choke point — every queue ingress (route rule, skill-group
        // ACD, consult-to-queue transfer) funnels through this plan.
        crate::call::apply_queue_hold_music_default(
            &mut plan,
            self.server.proxy_config.load().queue_wait_music(),
        );

        // A skill-group target enables skill routing in the queue app, which
        // re-resolves the group in `on_enter` — so the app may dial agents the
        // pre-resolution below did not see. Captured before the move.
        let is_skill_group_queue = primary_skill_group.is_some();

        // Store resolved plan in context for the queue app factory
        if let Some(ctx) = self.app_runtime.app_context() {
            *ctx.pending_queue.lock() = Some(PendingQueuePlan {
                plan: plan.clone(),
                agent_uris,
                parallel: is_parallel,
                skill_group_id: primary_skill_group,
                overflow_overrides,
                joined_emitted,
                joined_at: Some(joined_at),
                queue_enricher: queue_enricher_setup,
                // A transfer-in entry inherits the transferrer's identity as
                // caller ANI — their device must stay dispatchable when the
                // call is transferred back into their own queue.
                transfer_in: self.queue_entry_is_transfer_in(),
            });
        }

        if let Err(e) = self
            .ensure_app_running_with(
                "queue",
                None,
                plan.accept_immediately,
                &format!("queue '{}'", plan.queue_name),
                None,
            )
            .await
        {
            let info = &crate::proxy::proxy_call::error_catalog::QUEUE_START_FAILED;
            self.meta.error_code = Some(info);
            let detail = serde_json::json!({
                "queue": plan.queue_name,
                "error": format!("{e:?}"),
            });
            self.record_trace(crate::call_errors::call_error_trace(
                info,
                Some(detail.clone()),
            ));
            self.emit_typed_rwi_event(&crate::rwi::CallError {
                call_id: self.context.session_id.clone(),
                session_id: Some(self.context.session_id.clone()),
                stage: "queue".to_string(),
                app: info.app.to_string(),
                code: info.code.to_string(),
                severity: info.severity.as_str().to_string(),
                message: info.message.to_string(),
                sip_status: info.sip_status,
                detail: Some(detail),
            });
            // Avoid an orphan `queue_joined`: with the queue app never
            // started, no `queue_left` would ever close the lifecycle.
            if joined_emitted && let Some(gw) = self.server.rwi_gateway.as_ref() {
                gw.read().broadcast(&crate::rwi::QueueLeft {
                    call_id: self.context.session_id.clone(),
                    queue_id: plan.display_queue_id(),
                    reason: Some("start_failed".to_string()),
                    skill_groups: None,
                });
            }
            return Err(anyhow!("Failed to start queue app: {:?}", e));
        }

        // The running app owns the terminal-phase attribution.
        self.meta.app_name = Some("queue".to_string());

        // Inject dial_next_agent to kick off sequential agent dialing
        // (parallel mode auto-dials in on_enter).
        //
        // The kick must also fire when a skill-group target pre-resolved to
        // ZERO agents: `on_enter` re-resolves the group against the live
        // registry (`resolve_agents`), so an agent that flipped to Idle in the
        // gap between pre-resolution and app start would otherwise be put on
        // the sequential dial list with nothing to trigger the first INVITE —
        // the caller sat on hold music until abandoning while the agent stayed
        // Idle. Harmless when the re-resolve ALSO finds nothing: the app is
        // already in wait retention and `dial_next_agent` no-ops there.
        //
        // Plain (non-skill-group) queues that resolved no agents still skip the
        // kick — `on_enter` fell through to the busy-prompt/fallback path, so a
        // second dial attempt would replay the busy prompt.
        if !is_parallel && (has_resolved_agents || is_skill_group_queue) {
            let (name, data) = QueueSignal::DialNext.to_custom();
            let _ = self.app_runtime.inject_event(serde_json::json!({
                "type": "custom",
                "name": name,
                "data": data,
            }));
        }

        Ok(())
    }

    /// Start the queue app from `CallCommand::StartApp("queue", params)` app
    /// params — see [`crate::call::QueuePlan::from_app_params`] for the
    /// accepted target forms. The optional ACD `priority` is stored as a
    /// session extension (`queue_priority`) for ACD/pacing consumers; the
    /// plan itself carries the dial target only.
    async fn start_queue_app_from_params(
        &mut self,
        params: Option<&serde_json::Value>,
    ) -> Result<()> {
        let Some(params) = params else {
            anyhow::bail!("queue app requires params with a `queue` target");
        };
        let (plan, priority) = crate::call::QueuePlan::from_app_params(params)?;
        let plan =
            plan.with_default_hold_music(self.server.proxy_config.load().queue_wait_music());
        if let Some(priority) = priority {
            self.session_ext_set("queue_priority", priority.to_string());
        }
        self.start_queue_app(plan, None).await
    }

    fn execute_flow<'a>(
        &'a mut self,
        flow: &'a crate::call::DialplanFlow,
        callee_state_rx: &'a mut mpsc::UnboundedReceiver<DialogState>,
    ) -> futures::future::BoxFuture<'a, Result<(), CalleeError>> {
        use crate::call::DialplanFlow;
        use futures::FutureExt;

        async move {
            match flow {
                DialplanFlow::Targets(strategy) => {
                    self.run_targets(strategy, callee_state_rx).await
                }

                DialplanFlow::Queue { plan, next } => {
                    // Extract agents from plan
                    let agents = match &plan.dial_strategy {
                        Some(DialStrategy::Sequential(l)) => l.clone(),
                        Some(DialStrategy::Parallel(l)) => l.clone(),
                        None => {
                            warn!(session_id = %self.id, "No dial strategy in queue plan");
                            return self.execute_flow(next, callee_state_rx).await;
                        }
                    };

                    if agents.is_empty() {
                        warn!(session_id = %self.id, "No agents configured in queue plan");
                        return self.execute_flow(next, callee_state_rx).await;
                    }

                    match self.start_queue_app(plan.clone(), None).await {
                        Ok(()) => Ok(()),
                        Err(e) => {
                            warn!(session_id = %self.id, error = %e, "Queue: failed to start queue app, trying next flow");
                            self.execute_flow(next, callee_state_rx).await
                        }
                    }
                }
                DialplanFlow::Application {
                    app_name,
                    app_params,
                    auto_answer,
                } => {
                    info!(app_name = %app_name, "Executing application flow");
                    self.meta.app_name = Some(app_name.clone());
                    // Stamp the app-routed contract: the CALLER of an
                    // application session is a self-service customer, NOT an
                    // agent — CcCallSessionHook must not mark a registered
                    // agent caller Busy off this call (it would lock the
                    // agent out of ACD dispatch).
                    self.session_ext_set("cc_app_routed", app_name.clone());
                    if app_name == "ivr" {
                        let ivr_short = app_params
                            .as_ref()
                            .and_then(|p| {
                                p.get("name")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string)
                                    .or_else(|| {
                                        p.get("file").and_then(|v| v.as_str()).and_then(|f| {
                                            std::path::Path::new(f)
                                                .file_stem()
                                                .and_then(|s| s.to_str())
                                                .map(str::to_string)
                                        })
                                    })
                            })
                            .unwrap_or_else(|| "ivr".into());
                        self.session_ext_set("ivr", ivr_short);
                        // Wall-clock stamp consumed by the queue-location
                        // enricher → ActiveCallContextMeta.ivr_entered_at
                        // (monitor "how long in IVR").
                        self.session_ext_set("ivr_entered_at", chrono::Utc::now().to_rfc3339());
                    }
                                if let Err(e) = self
                        .app_runtime
                        .start_app(app_name, app_params.clone(), *auto_answer)
                        .await
                    {
                        warn!(session_id = %self.id, app_name = %app_name, error = %e, "Failed to start application");
                        // Select a standardized error code by app name so the
                        // terminal End trace and CDR carry a meaningful reason
                        // (e.g. missing IVR config). Falling through to
                        // `reject_with_tone` plays the configured failure cue
                        // (see RingbackAudio::error) before the rejection.
                        let info = match app_name.as_str() {
                            "voicemail" => {
                                &crate::call::app::error_catalog::VOICEMAIL_START_FAILED
                            }
                            "conference" => {
                                &crate::call::app::error_catalog::CONFERENCE_START_FAILED
                            }
                            _ => &crate::call::app::error_catalog::IVR_START_FAILED,
                        };
                        self.meta.error_code = Some(info);
                        let kind = if app_name == "voicemail" {
                            crate::call_errors::TraceKind::Voicemail
                        } else {
                            crate::call_errors::TraceKind::Ivr
                        };
                        self.record_trace(
                            crate::call_errors::TraceEvent::new(
                                kind,
                                format!("Failed to start {} application: {}", app_name, e),
                            )
                            .severity(crate::call_errors::ErrSeverity::Error)
                            .code(info.code)
                            .detail(serde_json::json!({
                                "app": app_name,
                                "error": e.to_string(),
                            })),
                        );
                        return Err((
                            info.sip_status.unwrap_or(500),
                            format!("Failed to start {} application", app_name),
                            None,
                        ));
                    }
                    // Start succeeded — record the descriptive Info trace.
                    if app_name == "voicemail" {
                        let ext = app_params
                            .as_ref()
                            .and_then(|p| p.get("extension").and_then(|v| v.as_str()))
                            .unwrap_or_default();
                        self.record_trace(
                            crate::call_errors::TraceEvent::new(
                                crate::call_errors::TraceKind::Voicemail,
                                if ext.is_empty() {
                                    "Voicemail application started".to_string()
                                } else {
                                    format!("Voicemail: caller routed to mailbox '{}'", ext)
                                },
                            )
                            .severity(crate::call_errors::ErrSeverity::Info),
                        );
                    } else {
                        self.record_trace(
                            crate::call_errors::TraceEvent::new(
                                crate::call_errors::TraceKind::Ivr,
                                format!("Application '{}' started", app_name),
                            )
                            .severity(crate::call_errors::ErrSeverity::Info),
                        );
                    }
                    if app_name == "conference" {
                        // The conference app calls ctrl.answer() in on_enter,
                        // which only QUEUES the Answer command. Joining inline
                        // here would race the answer (no media tracks yet).
                        // Instead queue a JoinConference command behind it:
                        // command ordering guarantees the leg is Connected
                        // when the join runs.
                        let conf_id = app_params
                            .as_ref()
                            .and_then(|p| p.get("id").and_then(|v| v.as_str()))
                            .unwrap_or(&format!("conf-{}", self.id.0))
                            .to_string();
                        Self::send_or_log_cmd(
                            &self.cmd_tx,
                            CallCommand::JoinConference { conf_id },
                            "queue JoinConference",
                            &self.context.session_id.to_string(),
                        );
                                    } else {
                                    }
                    Ok(())
                }
            }
        }
        .boxed()
    }

    async fn run_targets(
        &mut self,
        strategy: &crate::call::DialStrategy,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
    ) -> Result<(), CalleeError> {
        use crate::call::DialStrategy;

        match strategy {
            DialStrategy::Sequential(targets) => {
                self.dial_sequential(targets, callee_state_rx).await
            }
            DialStrategy::Parallel(targets) => self.dial_parallel(targets, callee_state_rx).await,
        }
    }

    async fn dial_sequential(
        &mut self,
        targets: &[crate::call::Location],
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
    ) -> Result<(), CalleeError> {
        self.record_trace(
            crate::call_errors::TraceEvent::new(
                crate::call_errors::TraceKind::Ring,
                format!("Dialing {} target(s) sequentially", targets.len()),
            )
            .severity(crate::call_errors::ErrSeverity::Info),
        );
        if targets.is_empty() {
            self.meta.error_code = Some(&crate::proxy::proxy_call::error_catalog::DIAL_NO_TARGETS);
            return Err(into_callee_err(
                &StatusCode::TemporarilyUnavailable,
                Some("No targets to dial".to_string()),
            ));
        }

        let mut last_error = into_callee_err(
            &StatusCode::TemporarilyUnavailable,
            Some("All targets failed".to_string()),
        );

        for (idx, target) in targets.iter().enumerate() {
            info!(index = idx, target = %target.aor, "Trying sequential target");

            match self
                .try_single_target(target, callee_state_rx, None, None, None)
                .await
            {
                Ok(()) => {
                    info!(session_id = %self.id, index = idx, "Sequential target succeeded");
                    return Ok(());
                }
                Err(e) => {
                    warn!(session_id = %self.id, index = idx, error = ?e, "Sequential target failed");
                    last_error = e;
                }
            }
        }

        self.meta.error_code =
            Some(&crate::proxy::proxy_call::error_catalog::DIAL_ALL_TARGETS_FAILED);
        Err(last_error)
    }

    async fn dial_parallel(
        &mut self,
        targets: &[crate::call::Location],
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
    ) -> Result<(), CalleeError> {
        if targets.is_empty() {
            self.meta.error_code = Some(&crate::proxy::proxy_call::error_catalog::DIAL_NO_TARGETS);
            return Err(into_callee_err(
                &StatusCode::TemporarilyUnavailable,
                Some("No targets to dial".to_string()),
            ));
        }

        for target in targets {
            info!(target = %target.aor, "dial_parallel: target");
        }

        self.fork_targets_parallel(targets, callee_state_rx).await
    }

    /// Fork INVITEs to all targets concurrently and bridge with the first
    /// that answers (200 OK), cancelling the rest.
    ///
    /// Returns `Ok(())` on first successful connection, or an error when
    /// every target has failed (busy, no-answer, reject, timeout, …).
    async fn fork_targets_parallel(
        &mut self,
        targets: &[crate::call::Location],
        _callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
    ) -> Result<(), CalleeError> {
        use futures::StreamExt;
        use futures::stream::FuturesUnordered;
        use rsipstack::dialog::invitation::InviteOption;
        use rsipstack::sip::StatusCodeKind;

        self.record_trace(
            crate::call_errors::TraceEvent::new(
                crate::call_errors::TraceKind::Ring,
                format!("Forking INVITEs to {} target(s) in parallel", targets.len()),
            )
            .severity(crate::call_errors::ErrSeverity::Info),
        );

        if targets.is_empty() {
            self.meta.error_code = Some(&crate::proxy::proxy_call::error_catalog::DIAL_NO_TARGETS);
            return Err(into_callee_err(
                &StatusCode::TemporarilyUnavailable,
                Some("No targets to dial".to_string()),
            ));
        }

        if self.context.dialplan.caller.is_none() {
            self.meta.error_code = Some(&crate::proxy::proxy_call::error_catalog::DIAL_NO_CALLER);
            return Err(into_callee_err(
                &StatusCode::ServerInternalError,
                Some("No caller in dialplan".to_string()),
            ));
        }

        let _cluster_enabled = !self.server.cluster_peer_ips.is_empty();

        let default_expires = self
            .server
            .proxy_config
            .load()
            .session_expires
            .unwrap_or(DEFAULT_SESSION_EXPIRES);
        let _session_timer_enabled = self
            .server
            .proxy_config
            .load()
            .session_timer_mode()
            .is_enabled();

        // Build INVITE options for every target
        let dialog_layer = self.server.dialog_layer.clone();
        let fork_cancel = CancellationToken::new();
        let mut fork_set = FuturesUnordered::new();
        let state_tx = self.callee_event_tx.clone().ok_or_else(|| {
            into_callee_err(
                &StatusCode::ServerInternalError,
                Some("No callee event sender".to_string()),
            )
        })?;

        for (idx, target) in targets.iter().enumerate() {
            if fork_cancel.is_cancelled() {
                break;
            }

            let leg_id_str = format!("fork-{idx}");
            let (invite_option, callee_uri, _callee_call_id, _routed_via_home_proxy) = match self
                .build_target_invite_option(target, Some(&leg_id_str), None)
                .await
            {
                Ok(res) => res,
                Err(e) => {
                    warn!(session_id = %self.context.session_id, error = ?e, "Failed to build invite option for fork");
                    continue;
                }
            };

            let fork_tx = state_tx.clone();
            let dlg = dialog_layer.clone();
            let ct = fork_cancel.clone();

            let join = crate::utils::spawn(async move {
                tokio::select! {
                    biased;
                    result = dlg.do_invite(invite_option, fork_tx) => {
                        Some((idx, result, callee_uri))
                    }
                    _ = ct.cancelled() => {
                        None
                    }
                }
            });

            fork_set.push(join);
        }

        // If the caller hasn't confirmed yet, send 180 Ringing before forking
        if !self
            .caller_dialog
            .as_ref()
            .is_some_and(|d| d.state().is_confirmed())
        {
            if let Some(dialog) = self.caller_dialog.as_ref() {
                let _ = dialog.ringing(None, None);
            }
        }

        // Race the forked INVITEs – first 200 OK wins
        // Fire on_call_ringing hooks now that callees are ringing.
        // Use the first target's AOR for agent identity.
        // (No provisional response yet — early_media is always false here.)
        if !self.server.session_hooks.is_empty() && !targets.is_empty() {
            self.meta.routed_callee = Some(targets[0].aor.to_string());
            let ctx = self.session_hook_ctx();
            for hook in self.server.session_hooks.iter() {
                hook.on_call_ringing(&ctx, false).await;
            }
            // The CC hook resolves + publishes the agent attribution here
            // (parallel-ring targets) — sync it so the per-provisional
            // `call_ringing` emitted below carries it.
            self.sync_agent_context_to_rwi_meta();
        }

        let mut failures = 0u32;
        let mut last_error = into_callee_err(
            &StatusCode::TemporarilyUnavailable,
            Some("All targets failed".to_string()),
        );
        let total = targets.len() as u32;
        let mut caller_end_check = tokio::time::interval(Duration::from_millis(100));

        while !fork_set.is_empty() {
            let join_result = tokio::select! {
                _ = caller_end_check.tick() => {
                    if self.caller_dialog.as_ref().is_none_or(|d| d.state().is_terminated()) {
                        info!(session_id = %self.id,
                            session_id = %self.context.session_id,
                            "Caller dialog terminated while parallel callee INVITEs were pending"
                        );
                        fork_cancel.cancel();
                        self.cleanup_loser_fork_dialogs(&mut fork_set).await;
                        self.cancel_token.cancel();
                        return Err(into_callee_err(
                            &StatusCode::RequestTerminated,
                            Some("Caller cancelled".to_string()),
                        ));
                    }
                    continue;
                }
                _ = self.cancel_token.cancelled() => {
                    fork_cancel.cancel();
                    self.cleanup_loser_fork_dialogs(&mut fork_set).await;
                    return Err(into_callee_err(
                        &StatusCode::RequestTerminated,
                        Some("Caller cancelled".to_string()),
                    ));
                }
                Some(join_result) = fork_set.next() => join_result,
            };

            match join_result {
                Ok(Some((winner_idx, Ok((dialog, response)), callee_uri))) => {
                    if let Some(ref resp) = response {
                        if resp.status_code.kind() == StatusCodeKind::Successful {
                            info!(session_id = %self.id,
                                fork = winner_idx,
                                callee_uri = %callee_uri,
                                "fork_targets_parallel: target answered first"
                            );

                            self.meta.routed_caller = self
                                .context
                                .dialplan
                                .caller
                                .as_ref()
                                .map(|uri| uri.to_string());
                            // Store original target AOR, not resolved contact.
                            let winner_aor = targets
                                .get(winner_idx)
                                .map(|t| t.aor.to_string())
                                .unwrap_or_else(|| callee_uri.to_string());
                            self.meta.routed_callee = Some(winner_aor);

                            // Cancel all remaining forks
                            fork_cancel.cancel();

                            // Drain the loser forks: any that already got a 2xx
                            // have their confirmed dialog registered in
                            // dialog_layer by `do_invite`, but no
                            // ClientDialogGuard is created for them — the old
                            // cleanup only removed the leg from LegRegistry,
                            // leaking the dialog entry. Remove + hang up each
                            // confirmed loser.
                            self.cleanup_loser_fork_dialogs(&mut fork_set).await;

                            let dialog_id = dialog.id();

                            // Clean up leftover fork legs
                            for cleanup_idx in 0..targets.len() {
                                if cleanup_idx != winner_idx {
                                    let leg_to_remove = LegId::from(format!("fork-{cleanup_idx}"));
                                    self.legs.remove(&leg_to_remove);
                                }
                            }

                            // Rename the winning fork leg to "callee".
                            // remove_preserve_media, NOT remove(): the latter
                            // stops the media peer and kills the winner's RTP
                            // transport.
                            let win_leg = LegId::from(format!("fork-{winner_idx}"));
                            let winner_media_peer = self.legs.media_leg(&win_leg);
                            if let Some(mut leg) = self.legs.remove_preserve_media(&win_leg) {
                                leg.id = LegId::from("callee");
                                self.legs.insert(LegId::from("callee"), leg);
                            }
                            // Per-fork mode (Anchored only): rebind the winning
                            // fork's media peer to "callee". The per-fork peers
                            // carry the UDP port advertised in the INVITE, so
                            // the winner's RTP lands on THIS peer.
                            if let Some(peer) = winner_media_peer
                                .filter(|_| self.media_profile.path == MediaPathMode::Anchored)
                            {
                                self.attach_media_leg(&LegId::from("callee"), peer);
                                info!(
                                    session_id = %self.id,
                                    fork = winner_idx,
                                    "Fork winner: rebound media peer to 'callee'"
                                );
                            }
                            // Per-fork mode skipped the shared create_callee_track,
                            // so the MediaBridge was never created AND the
                            // caller media peer was never ensured (that path
                            // also lives in create_callee_track). Do both now.
                            if self.media_profile.path == MediaPathMode::Anchored {
                                if self.media.bridge.is_none() {
                                    self.media.bridge =
                                        Some(crate::media::media_bridge::MediaBridge::new_with_quality_stats(
                                            self.id.to_string(),
                                            self.context.dialplan.media.quality_stats.clone(),
                                        ));
                                    info!(
                                        session_id = %self.id,
                                        "Fork winner: created MediaBridge (per-fork mode)"
                                    );
                                }
                                if self.media_leg(&LegId::from("caller")).is_none() {
                                    if let Err(e) = self.ensure_caller_leg().await {
                                        warn!(
                                            session_id = %self.id,
                                            error = %e,
                                            "Fork winner: failed to ensure caller leg"
                                        );
                                    }
                                }
                            }

                            // Stop the early-media ringback playback: its loop
                            // keeps writing into the caller leg's egress
                            // pipeline and contends with the caller<->winner
                            // relay (SPSC) — the relay starves after a few
                            // packets and the caller hears nothing.
                            if let Some(peer) = self.media_leg(&LegId::from("caller")) {
                                peer.stop_playback().await.ok();
                            }

                            return self
                                .finalize_callee_connection(
                                    dialog_id,
                                    response,
                                    callee_uri,
                                    &InviteOption::default(),
                                    default_expires,
                                )
                                .await;
                        }
                    }
                    // Non-success response (4xx/5xx)
                    let code = response
                        .as_ref()
                        .map(|r| r.status_code.code())
                        .unwrap_or(StatusCode::TemporarilyUnavailable.code());
                    let text = response
                        .as_ref()
                        .map(|r| r.status_code.text().to_string())
                        .unwrap_or_else(|| StatusCode::TemporarilyUnavailable.text().to_string());
                    warn!(session_id = %self.id,
                        fork = winner_idx,
                        code = code,
                        text = %text,
                        "fork_targets_parallel: target rejected"
                    );
                    failures += 1;
                    last_error = (code, text, None);
                }
                Ok(Some((_idx, Err(e), _callee_uri))) => {
                    warn!(session_id = %self.id,
                        fork = _idx,
                        error = %e,
                        "fork_targets_parallel: target errored"
                    );
                    failures += 1;
                    last_error = into_callee_err(
                        &StatusCode::ServerInternalError,
                        Some(format!("Target fork failed: {e}")),
                    );
                }
                Ok(None) => {
                    // Fork was cancelled by fork_cancel (another fork won)
                    debug!(session_id = %self.id, "fork_targets_parallel: fork cancelled (another answered)");
                    failures += 1;
                }
                Err(e) => {
                    warn!(session_id = %self.id, error = %e, "fork_targets_parallel: join error");
                    failures += 1;
                    last_error = into_callee_err(
                        &StatusCode::ServerInternalError,
                        Some(format!("Fork join error: {e}")),
                    );
                }
            }

            // If all forks completed and none succeeded, we're done
            if failures >= total {
                info!(session_id = %self.id, failures, "fork_targets_parallel: all targets failed");
                return Err(last_error);
            }
        }

        Err(last_error)
    }

    /// Drain the remaining parallel-fork results after a fork race has been
    /// decided (winner chosen or all cancelled).
    ///
    /// A losing fork that already received a 2xx has its confirmed dialog
    /// registered in `dialog_layer` by rsipstack's `do_invite` (under the
    /// confirmed dialog id) and no `ClientDialogGuard` is created for it —
    /// removing only the leg from `LegRegistry` would leak the dialog entry.
    /// This removes and hangs up each confirmed loser so the
    /// dialog layer returns to empty once the call drains.
    async fn cleanup_loser_fork_dialogs(
        &self,
        fork_set: &mut futures::stream::FuturesUnordered<
            tokio::task::JoinHandle<
                Option<(
                    usize,
                    rsipstack::Result<(InviteDialog, Option<rsipstack::sip::Response>)>,
                    rsipstack::sip::Uri,
                )>,
            >,
        >,
    ) {
        use futures::StreamExt;
        use rsipstack::sip::StatusCodeKind;
        while let Some(join_result) = fork_set.next().await {
            if let Ok(Some((_loser_idx, Ok((loser_dialog, loser_resp)), _loser_uri))) = join_result
            {
                let confirmed = loser_resp
                    .as_ref()
                    .is_some_and(|r| r.status_code.kind() == StatusCodeKind::Successful);
                if confirmed {
                    let loser_id = loser_dialog.id();
                    self.server.dialog_layer.remove_dialog(&loser_id);
                    let dlg = loser_dialog.clone();
                    crate::utils::spawn(async move {
                        if let Err(e) = dlg.hangup().await {
                            warn!(id = %dlg.id(), error = %e, "fork loser hangup failed");
                        }
                    });
                }
            }
        }
    }

    /// Send 183 Session Progress with early media audio played to the caller.
    /// Supports file paths and `tone://frequency,duration_ms` format. The ring
    /// tone loops until the callee answers; the caller-side handle is dropped.
    async fn send_early_media_tone(&mut self, audio_path: &str) -> Result<()> {
        let loop_playback = !audio_path.starts_with("tone://");
        self.send_early_media(audio_path, loop_playback)
            .await
            .map(|_| ())
    }

    /// Play a one-shot early-media cue (e.g. a failure/beep tone) through the
    /// caller media peer.
    async fn send_early_media_cue(
        &mut self,
        audio_path: &str,
    ) -> Result<Option<crate::media::media_bridge::PlaybackHandle>> {
        let loop_playback = !audio_path.starts_with("tone://");
        self.send_early_media(audio_path, loop_playback).await
    }

    /// Prepare the caller media peer, send 183 Session Progress,
    /// and play `audio_path` as early media (ringback tone or short cue).
    /// Returns the playback handle when audio actually started.
    async fn send_early_media(
        &mut self,
        audio_path: &str,
        loop_playback: bool,
    ) -> Result<Option<crate::media::media_bridge::PlaybackHandle>> {
        // Ensure caller media exists before sending early audio.
        if let Err(e) = self.ensure_caller_leg().await {
            warn!(session_id = %self.id,
                session_id = %self.context.session_id,
                error = %e,
                "Failed to ensure caller leg for 183 early media"
            );
            return Ok(None);
        }

        if !self.media.early_media_sent {
            // Get caller-facing answer SDP from the caller leg's PC
            let answer_sdp = self
                .media_leg(&LegId::from("caller"))
                .and_then(|leg| leg.pc().local_description())
                .map(|desc| desc.to_sdp_string())
                .or_else(|| self.media.answer.clone())
                .unwrap_or_default();

            if answer_sdp.is_empty() {
                warn!(session_id = %self.id, "Cannot send 183: no local SDP available on caller leg");
                return Ok(None);
            }

            self.media.answer = Some(answer_sdp.clone());
            self.media.early_media_sent = true;

            // Send 183 Session Progress with SDP
            let ringing_result: anyhow::Result<()> = match self.caller_dialog.as_ref() {
                Some(dialog) => dialog
                    .ringing(Some(Self::sdp_headers()), Some(answer_sdp.into_bytes()))
                    .map_err(|e| anyhow!("{}", e)),
                None => Ok(()),
            };
            if let Err(e) = ringing_result {
                warn!(session_id = %self.context.session_id, error = %e, "Failed to send 183 Session Progress");
            } else {
                info!(session_id = %self.context.session_id, "Sent 183 Session Progress with early media");
                self.maybe_autostart_live_quality(crate::call::quality::QualityStartWhen::EarlyMedia).await;
            }
        }

        let peer = self
            .media_leg(&LegId::from("caller"))
            .ok_or_else(|| anyhow!("No caller media peer"))?;
        let audio: Box<dyn crate::media::audio_source::AudioSource> =
            if let Some(spec) = audio_path.strip_prefix("tone://") {
                let (frequency, duration) = spec
                    .split_once(',')
                    .ok_or_else(|| anyhow!("Invalid tone spec: {}", spec))?;
                Box::new(crate::media::audio_source::ToneAudioSource::new(
                    frequency.trim().parse()?,
                    Duration::from_millis(
                        duration
                            .trim()
                            .parse::<u64>()?
                            .max(Self::MIN_TONE_DURATION_MS),
                    ),
                    8000,
                )?)
            } else {
                Box::new(
                    crate::media::audio_source::FileAudioSource::new(
                        Self::resolve_audio_file_path(audio_path),
                        loop_playback,
                    )
                    .await?,
                )
            };
        if let Some(mb) = self.bridge_mut() {
            mb.unbridge().await?;
        }
        let handle = peer.play_media(audio, loop_playback).await?;
        self.record_play_start("progress-media", "ringback");
        Ok(Some(handle))
    }

    /// Natural playback duration of a failure-tone spec: the tone:// duration
    /// (with the minimum floor), or the audio file's estimated length. Used to
    /// wait for the cue to play once before the rejection.
    fn failure_tone_duration(spec: &str) -> std::time::Duration {
        if let Some(tone_spec) = spec.strip_prefix("tone://")
            && let Some((_, duration_ms)) = tone_spec.split_once(',')
            && let Ok(duration_ms) = duration_ms.trim().parse::<u64>()
        {
            return Duration::from_millis(duration_ms.max(Self::MIN_TONE_DURATION_MS));
        }
        let resolved = Self::resolve_audio_file_path(spec);
        crate::media::audio_source::estimate_audio_duration(&resolved)
    }

    fn is_refer_replacement(&self) -> bool {
        self.context.dialplan.extensions.get::<crate::call::ReferReplacesContext>().is_some()
            || self.context.cookie.get_extension::<crate::call::ReferReplacesContext>().is_some()
    }

    /// Reject the call with a specific status code, optionally playing a configured
    /// failure tone as 183 early media before sending the rejection.
    async fn reject_with_tone(
        &mut self,
        code: u16,
        text: String,
        reason: Option<String>,
    ) -> Result<()> {
        let status = StatusCode::Other(code, text);
        let audio_path = if self.is_refer_replacement() {
            None
        } else {
            self.context.dialplan.audio_profile.as_ref()
                .and_then(|profile| profile.for_status(&status))
                .map(str::to_owned)
        };
        if let Some(ref path) = audio_path {
            // `tone://` plays for its spec duration (with a minimum floor);
            // file tones play to natural completion. Either way the caller
            // hears the full cue before the rejection — never cut short.
            let tone_ms = path
                .strip_prefix("tone://")
                .map(|_| Self::failure_tone_duration(path).as_millis());
            info!(session_id = %self.id,
                session_id = %self.context.session_id,
                status = %status,
                audio = %path,
                tone_duration_ms = tone_ms,
                "Playing failure tone before rejection",
            );
            // Play the cue (looping) and wait its natural duration — the
            // caller hears the full prompt (file length or tone spec duration)
            // before the rejection; never cut short.
            match self.send_early_media_cue(path).await {
                Ok(Some(_handle)) => {
                    tokio::time::sleep(Self::failure_tone_duration(path)).await;
                    self.record_play_end("progress-media", false);
                }
                Ok(None) => {
                    // 183 already sent or no caller media — nothing to await.
                }
                Err(e) => {
                    warn!(session_id = %self.context.session_id, error = %e, "Failed to play failure tone");
                }
            }
        }
        if let Some(dialog) = self.caller_dialog.as_ref() {
            dialog.reject(Some(status), reason.clone())?;
        }
        Ok(())
    }

    /// Busy-wait (camp-on): the callee rejected with 486 Busy and the route
    /// carries a `[busy_wait]` policy. Park the caller with looping hold audio
    /// (183 early media) and re-dial the dialplan targets every
    /// `retry_interval` until one answers, the caller hangs up, or the wait
    /// budget expires. `Ok(())` once a target connected (bridge/answer already
    /// handled); otherwise the final `CalleeError`.
    async fn busy_wait_and_redial(
        &mut self,
        plan: crate::call::BusyWaitPlan,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
    ) -> Result<(), CalleeError> {
        let targets: Vec<crate::call::Location> = self
            .context
            .dialplan
            .flow
            .find_targets()
            .cloned()
            .unwrap_or_default();
        if targets.is_empty() {
            warn!(
                session_id = %self.context.session_id,
                "busy_wait configured but the dialplan has no targets; rejecting"
            );
            return Err(into_callee_err(
                &StatusCode::BusyHere,
                Some("Busy Here".to_string()),
            ));
        }

        info!(
            session_id = %self.id,
            session_id = %self.context.session_id,
            targets = targets.len(),
            retry_interval = ?plan.retry_interval,
            max_wait = ?plan.max_wait,
            hold_audio = %plan.hold_audio,
            "Callee busy; parking caller with hold audio and re-dialing"
        );

        if let Err(e) = self.send_early_media_tone(&plan.hold_audio).await {
            warn!(
                session_id = %self.context.session_id,
                error = %e,
                "Failed to play busy-wait hold audio"
            );
        }

        let started = Instant::now();
        let deadline = plan.max_wait.map(|d| started + d);
        let mut last_busy = into_callee_err(&StatusCode::BusyHere, Some("Busy Here".to_string()));

        loop {
            tokio::select! {
                _ = tokio::time::sleep(plan.retry_interval) => {}
                _ = self.cancel_token.cancelled() => {
                    return Err(into_callee_err(
                        &StatusCode::RequestTerminated,
                        Some("Caller cancelled".to_string()),
                    ));
                }
            }

            if self
                .caller_dialog
                .as_ref()
                .is_none_or(|d| d.state().is_terminated())
            {
                info!(
                    session_id = %self.context.session_id,
                    "Caller hung up while waiting for busy target"
                );
                return Err(into_callee_err(
                    &StatusCode::RequestTerminated,
                    Some("Caller cancelled".to_string()),
                ));
            }

            if let Some(deadline) = deadline
                && Instant::now() >= deadline
            {
                info!(
                    session_id = %self.context.session_id,
                    "busy_wait budget expired; rejecting with the last busy status"
                );
                if let Some(peer) = self.media_leg(&LegId::from("caller")) {
                    peer.stop_playback().await.ok();
                }
                return Err(last_busy);
            }

            let mut saw_busy = false;
            for target in &targets {
                match self
                    .try_single_target(target, callee_state_rx, None, None, None)
                    .await
                {
                    Ok(()) => return Ok(()),
                    Err(err @ (code, _, _)) if code == StatusCode::BusyHere.code() => {
                        saw_busy = true;
                        last_busy = err;
                    }
                    Err(other) => {
                        // Non-busy failure (offline / no-answer / error …) —
                        // stop camping and let the caller be rejected.
                        warn!(
                            session_id = %self.context.session_id,
                            target = %target.aor,
                            error = ?other,
                            "Non-busy failure during busy_wait; giving up"
                        );
                        if let Some(peer) = self.media_leg(&LegId::from("caller")) {
                            peer.stop_playback().await.ok();
                        }
                        return Err(other);
                    }
                }
            }
            debug_assert!(saw_busy, "round without busy or terminal failure");
        }
    }

    /// Ensure the caller media peer exists independently of a bridge.
    /// Idempotent — safe to call multiple times.
    async fn ensure_caller_leg(&mut self) -> Result<()> {
        let caller_offer = self
            .media
            .caller_offer
            .clone()
            .ok_or_else(|| anyhow!("No caller offer available"))?;
        // Classify from the offer itself (ICE+DTLS → WebRtc, RTP/SAVP or
        // a=crypto → Srtp, otherwise plain Rtp) so an SDES-SRTP offer gets an
        // Srtp caller leg and an `RTP/SAVP`+`a=crypto` answer — answering a
        // SAVP offer with plain `RTP/AVP` is an RFC 3264 violation and strict
        // clients (e.g. Groundwire over sips) refuse to flow media (issue
        // #281).
        let transport = Self::sdp_transport_mode(&caller_offer);
        let codecs = crate::media::negotiate::MediaNegotiator::build_codec_list_from_offer(
            &caller_offer,
            &[],
        );
        // The caller leg is the ANSWERER: it needs a video transceiver whenever
        // the caller's offer carries a video m-line (rustrtc's answer builder
        // requires a transceiver per remote section). The transceiver is added
        // from the offered caps regardless of the video policy; when the policy
        // strips video, the video m-line is forced inactive in the answer below.
        let video_codecs = self.video_caps_from_sdp(&caller_offer);

        let cfg = self.build_leg_config(transport.clone(), codecs, video_codecs);
        let caller_label = "caller";

        if self.media_leg(&LegId::from("caller")).is_some() {
            return Ok(());
        }
        let recorder_sender = self.setup_recording_capture()?;
        let prepared = async {
            let leg = crate::media::leg::LegInner::new(caller_label, &cfg, recorder_sender)?;
            let answer = leg
                .apply_sdp(&caller_offer, rustrtc::SdpType::Offer)
                .await?;
            Ok::<_, anyhow::Error>((leg, answer))
        }
        .await;
        let (leg, answer) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                // No caller peer owns the capture task when media setup fails.
                self.media.recording = Default::default();
                return Err(error);
            }
        };
        self.attach_media_leg(&LegId::from("caller"), leg);
        self.spawn_dtmf_forwarder();

        // Video policy = strip: disable video on the media path — the answer's
        // video m-line is forced inactive (port 0) so the caller can't send
        // video the proxy won't relay.
        let answer = if self.video_relay_enabled() {
            answer
        } else {
            crate::media::negotiate::MediaNegotiator::strip_video_from_sdp(&answer)
                .unwrap_or(answer)
        };
        self.media.answer = Some(answer);

        // Record the caller transport hint. The callee hint is intentionally
        // NOT set here: every callee-creation path (`create_callee_track`,
        // `initiate_sip_leg`, `build_target_invite_option`) derives and stores
        // its own mode via `callee_transport_mode()`. Overwriting it here
        // would clobber the proxy path's Srtp hint with an "opposite of
        // caller" guess.
        self.legs.set_transport(LegId::from("caller"), transport);

        self.set_auto_recorder_traced(Some(crate::config::RecordingAutoStartAt::Media))
            .await;

        Ok(())
    }

    async fn prepare_app_caller_media_bridge(&mut self) -> Option<String> {
        if let Err(e) = self.ensure_caller_leg().await {
            warn!(session_id = %self.id,
                session_id = %self.context.session_id,
                error = %e,
                "Failed to ensure caller leg for app media bridge"
            );
            return None;
        }
        self.media.answer.clone()
    }

    /// Final audio codec normalization for answers generated by PeerConnection.
    /// This keeps answer audio as an offer subset, ordered by the peer answer
    /// when available, while preserving the caller-offered payload types.
    fn rewrite_answer_to_selected_audio_codecs(
        &self,
        answer_sdp: &str,
        offer_sdp: &str,
        preferred_peer_sdp: Option<&str>,
        previous_negotiated_codec: Option<CodecType>,
        context: &str,
    ) -> String {
        let allow_codecs = self.resolve_effective_codecs();
        let preferred_audio_codecs: Vec<CodecType> = preferred_peer_sdp
            .map(|sdp| {
                MediaNegotiator::extract_codec_params(sdp)
                    .audio
                    .into_iter()
                    .map(|codec| codec.codec)
                    .collect()
            })
            .filter(|codecs: &Vec<CodecType>| !codecs.is_empty())
            .unwrap_or(allow_codecs);
        let offered_audio_codecs = MediaNegotiator::extract_codec_params(offer_sdp);
        let previous_offered = previous_negotiated_codec.filter(|previous_codec| {
            offered_audio_codecs
                .audio
                .iter()
                .any(|codec| codec.codec == *previous_codec)
        });
        let selected_audio_codecs = if let Some(previous_codec) = previous_offered {
            MediaNegotiator::build_codec_list_from_offer(offer_sdp, &[previous_codec])
        } else {
            MediaNegotiator::build_codec_list_from_offer(offer_sdp, &preferred_audio_codecs)
        };
        if selected_audio_codecs.is_empty() {
            warn!(session_id = %self.id,
                session_id = %self.context.session_id,
                context,
                "No compatible audio codec selected for SDP answer"
            );
            return answer_sdp.to_string();
        }
        debug!(
            session_id = %self.context.session_id,
            context,
            previous_negotiated_codec = ?previous_negotiated_codec,
            selected_audio_codecs = ?selected_audio_codecs.iter().map(|c| (c.payload_type, &c.codec, c.clock_rate)).collect::<Vec<_>>(),
            "SDP answer codec selection before rewrite"
        );

        MediaNegotiator::rewrite_sdp_codec_list(answer_sdp, &selected_audio_codecs).unwrap_or_else(
            || {
                warn!(session_id = %self.id,
                    session_id = %self.context.session_id,
                    context,
                    "Failed to rewrite SDP answer to selected audio codec"
                );
                answer_sdp.to_string()
            },
        )
    }

    #[cfg(test)]
    async fn resolve_custom_targets(
        &mut self,
        locations: Vec<crate::call::Location>,
    ) -> Vec<crate::call::Location> {
        self.resolve_custom_targets_with_priority(locations, 0)
            .await
    }

    /// Resolve custom targets while carrying the queue caller's
    /// ACD priority into the registry resolution (inline-ACD enqueue + FIFO
    /// gate ordering).
    async fn resolve_custom_targets_with_priority(
        &mut self,
        locations: Vec<crate::call::Location>,
        priority: u32,
    ) -> Vec<crate::call::Location> {
        let priority = crate::call::clamp_priority_u32_to_i32(priority);
        let mut expanded = Vec::new();
        let agent_registry = self.server.agent_registry.clone();
        // The caller device can itself be a registered agent (self-dispatch —
        // production 2026-11-15: 1003 dialed *81support and ACD handed the
        // call BACK to 1003): exclude it from the pre-resolve. A transfer-in
        // is the exception — the caller ANI is the transferrer's inherited
        // identity and their device is a legitimate (sometimes the only)
        // dispatch target (production 2026-11-26 transfer-back loop).
        let excluded_agent_ids = if self.queue_entry_is_transfer_in() {
            Vec::new()
        } else {
            match &agent_registry {
                Some(registry) => registry
                    .find_agent_by_uri(&self.context.original_caller)
                    .await
                    .into_iter()
                    .map(|agent| agent.agent_id)
                    .collect::<Vec<_>>(),
                None => Vec::new(),
            }
        };

        for location in locations {
            let uri_str = location.aor.to_string();

            // Check if this is a custom target that needs resolution
            // Custom targets typically have a scheme prefix like "skill-group:"
            if uri_str.contains(':') {
                let scheme = uri_str.split(':').next().unwrap_or("");

                // Only resolve known custom schemes, not standard SIP URIs
                if scheme != "sip" && scheme != "sips" && scheme != "tel" {
                    info!(session_id = %self.id, target = %uri_str, "Resolving custom target to agents");

                    if let Some(registry) = &agent_registry {
                        // Use the registry's resolve_target hook
                        // CC addon implements this to resolve skill-group: URIs
                        let agent_uris = registry
                            .resolve_target_with_exclusions(&uri_str, None, &self.id.0, priority, &excluded_agent_ids)
                            .await;

                        if agent_uris.is_empty() {
                            warn!(session_id = %self.id, target = %uri_str, "No agents resolved for custom target");
                        } else {
                            let resolved_sample =
                                agent_uris.iter().take(5).cloned().collect::<Vec<_>>();
                            let mut parsed_count = 0usize;
                            info!(session_id = %self.id,
                                target = %uri_str,
                                agent_count = agent_uris.len(),
                                resolved_uris = ?resolved_sample,
                                "Resolved custom target to agents"
                            );

                            // Create locations for each resolved agent URI.
                            // Try to look up the agent's registered location via the
                            // locator so we get the real transport/webrtc flags instead
                            // of building a bare Location that defaults to RTP.
                            for agent_uri in agent_uris {
                                if let Ok(uri) = rsipstack::sip::Uri::try_from(agent_uri.clone()) {
                                    // Write the original agent AOR to session extensions
                                    // so that CC hooks can identify the agent regardless
                                    // of what routed_callee/connected_callee end up being.
                                    // Only the FIRST (reserved head) agent is pinned —
                                    // overwriting for every candidate left the pin on the
                                    // LAST list entry, so the leg's 180 Ringing hook
                                    // attributed the dial to the wrong agent and
                                    // orphaned it in `Ringing` (blocking other calls).
                                    // Sequential fallback is still attributed correctly:
                                    // LegConnected overwrites the pin with the answering
                                    // leg's user-part.
                                    if self.extensions.agent_attribution().is_none() {
                                        let user_part = uri
                                            .auth
                                            .as_ref()
                                            .map(|a| a.user.clone())
                                            .unwrap_or_default();
                                        if !user_part.is_empty() {
                                            Self::set_pinned_agent_id(&self.extensions, &user_part);
                                        }
                                    }

                                    // Query the SIP registrar for this agent's live contact.
                                    let registered_locations =
                                        self.server.locator.lookup(&uri).await.unwrap_or_default();

                                    if let Some(reg_loc) = registered_locations.into_iter().next() {
                                        expanded.push(reg_loc);
                                    } else {
                                        // Agent not currently registered.
                                        // Use host_with_port so that agents on a
                                        // different port (e.g. test UAs) are not
                                        // incorrectly treated as same-realm offline.
                                        let host = uri.host_with_port.to_string();
                                        if self.server.is_same_realm(&host).await {
                                            // Local realm agent not registered → offline; skip.
                                            warn!(session_id = %self.id,
                                                agent = %agent_uri,
                                                "Agent offline (not registered in local realm), skipping"
                                            );
                                            continue;
                                        }
                                        // External realm address not in locator; pass
                                        // through as a bare location for external delivery.
                                        let mut agent_location = crate::call::Location {
                                            aor: uri,
                                            contact_raw: Some(agent_uri.clone()),
                                            ..Default::default()
                                        };
                                        // External/unregistered agent — route through
                                        // the route table if enabled (trunk + rewrite).
                                        match self.route_originated_leg(&agent_location).await {
                                            Ok((routed, hints)) => {
                                                agent_location = routed;
                                                self.track_routed_leg_hints(hints);
                                            }
                                            Err(e) => {
                                                warn!(session_id = %self.id, agent = %agent_uri, error = %e, "Route lookup failed for external agent; dialing directly");
                                            }
                                        }
                                        expanded.push(agent_location);
                                    }
                                    parsed_count += 1;
                                }
                            }

                            info!(session_id = %self.id,
                                target = %uri_str,
                                parsed_location_count = parsed_count,
                                "Resolved custom target parsed into dialable locations"
                            );
                        }
                    } else {
                        warn!(session_id = %self.id, "No agent registry available to resolve custom target");
                    }
                    continue;
                }
            }

            // Standard target, pass through as-is
            expanded.push(location);
        }

        let mut resolved = Vec::new();
        for location in expanded {
            if location.destination.is_some() || location.home_proxy.is_some() {
                resolved.push(location);
                continue;
            }

            // Include the port when deciding whether this target belongs to the
            // PBX. An explicit URI on another port is a directly dialable SIP
            // service, not an unregistered local extension.
            let target_realm = location.aor.host_with_port.to_string();
            if !self.server.is_same_realm(&target_realm).await {
                resolved.push(location);
                continue;
            }

            match self.server.locator.lookup(&location.aor).await {
                Ok(locations) if !locations.is_empty() => {
                    info!(session_id = %self.id,
                        target = %location.aor,
                        resolved_count = locations.len(),
                        "Resolved queue target through locator"
                    );
                    if let Some(location) = locations.into_iter().next() {
                        resolved.push(location);
                    }
                }
                Ok(_) => {
                    warn!(session_id = %self.id,
                        target = %location.aor,
                        "Queue target is an unregistered local extension, skipping"
                    );
                }
                Err(error) => {
                    warn!(session_id = %self.id,
                        target = %location.aor,
                        error = %error,
                        "Failed to resolve queue target through locator"
                    );
                    resolved.push(location);
                }
            }
        }

        resolved
    }

    pub(crate) async fn try_single_target(
        &mut self,
        target: &crate::call::Location,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
        no_trying_timeout: Option<std::time::Duration>,
        caller: Option<rsipstack::sip::Uri>,
        transfer_headers: Option<&HashMap<String, String>>,
    ) -> Result<(), CalleeError> {
        use rsipstack::dialog::dialog::DialogState;

        if self.context.dialplan.caller.is_none() {
            return Err(into_callee_err(
                &StatusCode::ServerInternalError,
                Some("No caller in dialplan".to_string()),
            ));
        }

        let _cluster_enabled = !self.server.cluster_peer_ips.is_empty();
        let default_expires = self
            .server
            .proxy_config
            .load()
            .session_expires
            .unwrap_or(crate::proxy::proxy_call::session_timer::DEFAULT_SESSION_EXPIRES);
        let caller_is_webrtc = self.is_caller_webrtc();
        let _ = caller_is_webrtc;
        self.legs.set_transport(
            crate::call::domain::LegId::from("caller"),
            self.caller_transport_mode(),
        );

        let (mut invite_option, callee_uri, callee_call_id, _routed_via_home_proxy) = self
            .build_target_invite_option(target, None, transfer_headers)
            .await?;
        if let Some(caller) = caller {
            invite_option.caller = caller;
        }

        self.meta.routed_caller = Some(invite_option.caller.to_string());
        self.meta.routed_callee = Some(target.aor.to_string());

        if let Some(home_proxy) = target.home_proxy.as_ref() {
            info!(session_id = %self.id,
                session_id = %self.context.session_id,
                %callee_uri,
                %home_proxy,
                "Routing INVITE to home proxy node"
            );
        }

        info!(session_id = %self.context.session_id, %callee_uri, callee_call_id, "Sending INVITE to callee");

        let state_tx = self.callee_event_tx.clone().ok_or_else(|| {
            into_callee_err(
                &StatusCode::ServerInternalError,
                Some("No callee event sender".to_string()),
            )
        })?;

        let dialog_layer = self.server.dialog_layer.clone();
        let mut retry_count = 0;
        let mut invitation = dialog_layer
            .do_invite(invite_option.clone(), state_tx.clone())
            .boxed();
        let mut caller_end_check = tokio::time::interval(Duration::from_millis(100));

        // No-trying timeout: if the downstream trunk fails to return ANY response
        // (provisional or final) within this window, give up early instead of waiting
        // the full rsipstack Timer B (32s). This prevents a single stuck trunk from
        // tying up a worker task and inflating observed 408s under load.
        let invite_sent_at = Instant::now();
        let no_trying_deadline = no_trying_timeout.map(|d| invite_sent_at + d);
        let mut no_trying_dismissed = no_trying_timeout.is_none();
        let connect_deadline = self.meta.pending_transfer.as_ref()
            .and_then(|pending| pending.timeouts.connect_timeout_ms)
            .map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms.get()));

        // Other dialogs share this receiver. Replay their events after the
        // attempt so a transferor BYE cannot abort a successful replacement,
        // and cannot disappear when the replacement fails.
        let mut deferred_states = Vec::new();
        let result = loop {
            tokio::select! {
                _ = async {
                    if let Some(deadline) = connect_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        futures::future::pending::<()>().await;
                    }
                }, if connect_deadline.is_some() => {
                    // Dropping do_invite cancels its unconfirmed dialog, without cancelling the caller.
                    break Err(into_callee_err(
                        &StatusCode::RequestTimeout, Some("Transfer connect timeout".to_string()),
                    ));
                }
                _ = caller_end_check.tick() => {
                    if self.caller_dialog.as_ref().is_none_or(|d| d.state().is_terminated()) {
                        info!(session_id = %self.id,
                            session_id = %self.context.session_id,
                            "Caller dialog terminated while callee INVITE was pending"
                        );
                        self.cancel_token.cancel();
                        break Err(into_callee_err(
                            &StatusCode::RequestTerminated,
                            Some("Caller cancelled".to_string()),
                        ));
                    }
                    // Check no-trying timeout (100ms granularity is sufficient for
                    // multi-second timeouts; avoids pin gymnastics with sleep futures
                    // across select! iterations).
                    if !no_trying_dismissed
                        && let Some(deadline) = no_trying_deadline
                        && Instant::now() >= deadline
                    {
                        warn!(session_id = %self.id,
                            session_id = %self.context.session_id,
                            %callee_uri,
                            "No-trying timeout reached, abandoning callee INVITE"
                        );
                        self.cancel_token.cancel();
                        break Err(into_callee_err(
                            &StatusCode::RequestTimeout,
                            Some("No-trying timeout".to_string()),
                        ));
                    }
                }
                _ = self.cancel_token.cancelled() => {
                    break Err(into_callee_err(
                        &StatusCode::RequestTerminated,
                        Some("Caller cancelled".to_string()),
                    ));
                }
                res = &mut invitation => {
                    break match res {
                        Ok((dialog, response)) => {
                            if let Some(ref resp) = response {
                                if self.server.proxy_config.load().session_timer_mode().is_enabled()
                                    && resp.status_code == StatusCode::SessionIntervalTooSmall
                                    && retry_count < 1
                                    && let Some(min_se_value) =
                                        get_header_value(&resp.headers, HEADER_MIN_SE)
                                        && let Some(min_se) = parse_min_se(&min_se_value) {
                                            if let Some(headers) = &mut invite_option.headers {
                                                headers.retain(|header| !matches!(header,
                                                    rsipstack::sip::Header::Other(name, _)
                                                        if name.eq_ignore_ascii_case(
                                                            HEADER_SESSION_EXPIRES,
                                                        )
                                                            || name.eq_ignore_ascii_case(HEADER_MIN_SE)
                                                ));

                                                for header in headers.iter_mut() {
                                                    if let rsipstack::sip::Header::Supported(value) = header {
                                                        let filtered: Vec<String> = value
                                                            .to_string()
                                                            .split(',')
                                                            .map(str::trim)
                                                            .filter(|entry| !entry.is_empty() && *entry != "timer")
                                                            .map(ToString::to_string)
                                                            .collect();
                                                        *header = rsipstack::sip::Header::Other(
                                                            HEADER_SUPPORTED.to_string(),
                                                            filtered.join(", "),
                                                        );
                                                    }
                                                }

                                                headers.retain(|header| match header {
                                                    rsipstack::sip::Header::Other(name, value)
                                                        if name.eq_ignore_ascii_case(HEADER_SUPPORTED) =>
                                                    {
                                                        !value.trim().is_empty()
                                                    }
                                                    rsipstack::sip::Header::Other(name, _) => {
                                                        !name.eq_ignore_ascii_case(
                                                            HEADER_SESSION_EXPIRES,
                                                        ) && !name.eq_ignore_ascii_case(
                                                            HEADER_MIN_SE,
                                                        )
                                                    }
                                                    _ => true,
                                                });
                                                headers.extend(build_default_session_timer_headers(
                                                    min_se.as_secs(),
                                                    min_se.as_secs(),
                                                ));
                                            }
                                            retry_count += 1;
                                            invitation = dialog_layer
                                                .do_invite(invite_option.clone(), state_tx.clone())
                                                .boxed();
                                            continue;
                                        }

                                if resp.status_code.kind() == rsipstack::sip::StatusCodeKind::Successful {
                                    Ok((dialog.id(), response))
                                } else {
                                    let code = resp.status_code.code();
                                    let text = resp.status_code.text().to_string();
                                    let reason = resp.reason_phrase().map(|s| s.to_string());
                                    Err((code, text, reason))
                                }
                            } else {
                                Err(into_callee_err(
                                    &StatusCode::ServerInternalError,
                                    Some("No response from callee".to_string()),
                                ))
                            }
                        }
                        Err(e) => Err(into_callee_err(
                            &StatusCode::ServerInternalError,
                            Some(format!("Invite failed: {}", e)),
                        )),
                    };
                }

                state = callee_state_rx.recv() => {
                    if let Some(DialogState::Trying(_)) = state {
                        // rsipstack reports 100 Trying separately from Early.
                        no_trying_dismissed = true;
                    } else if let Some(DialogState::Early(_, ref response)) = state {
                        // Keep the original peer/hold media untouched while a
                        // blind transfer rings. Select the new peer on answer.
                        if self.meta.transfer_in_progress && self.meta.connected_callee_dialog_id.is_some() {
                            no_trying_dismissed = true;
                            continue;
                        }
                        // Any non-100 provisional response also proves the downstream
                        // trunk is alive; dismiss the no-trying timer from now on.
                        no_trying_dismissed = true;

                        if self.meta.ring_time.is_none() {
                            self.meta.ring_time = Some(Instant::now());
                        }

                        let callee_sdp = String::from_utf8_lossy(response.body()).to_string();
                        if !callee_sdp.is_empty() && callee_sdp.contains("v=0") {
                            if !self.media.early_media_sent {
                                self.media.early_media_sent = true;
                                // Pin the home-node agent and publish addon identity
                                // before emitting the first leg-scoped ringing event.
                                self.ensure_child_agent_pinned().await;
                                self.fire_on_call_ringing_hooks(&LegId::from("callee"), true).await;
                                self.update_leg_state(&LegId::from("callee"), LegState::EarlyMedia);
                                self.emit_call_ringing(None, true, None);

                                if self.media_profile.path == MediaPathMode::Anchored {
                                    let caller_sdp = match self
                                        .prepare_caller_answer_from_callee_sdp(
                                            Some(callee_sdp),
                                            false,
                                            rustrtc::SdpType::Pranswer,
                                        )
                                        .await
                                    {
                                        Ok(caller_sdp) => caller_sdp,
                                        Err(error) => {
                                            warn!(session_id = %self.id,
                                                session_id = %self.context.session_id,
                                                error = %error,
                                                "Failed to prepare caller early-media answer"
                                            );
                                            None
                                        }
                                    };

                                    if let Some(dialog) = self.caller_dialog.as_ref() {
                                    if let Err(e) = dialog.ringing(
                                        Some(Self::sdp_headers()),
                                        caller_sdp.map(|sdp| sdp.into_bytes()),
                                    ) {
                                        warn!(session_id = %self.id,
                                            session_id = %self.context.session_id,
                                            error = %e,
                                            "Failed to send 183 Session Progress"
                                        );
                                    }
                                    }
                                    self.maybe_autostart_live_quality(crate::call::quality::QualityStartWhen::EarlyMedia).await;
                                } else {
                                    if let Some(dialog) = self.caller_dialog.as_ref() {
                                        if let Err(e) = dialog.ringing(
                                            Some(Self::sdp_headers()),
                                            Some(callee_sdp.into_bytes()),
                                        ) {
                                            warn!(session_id = %self.id,
                                                session_id = %self.context.session_id,
                                                error = %e,
                                                "Failed to relay provisional SDP"
                                            );
                                        }
                                    }
                                }
                            }
                        } else {
                            self.fire_on_call_ringing_hooks(&LegId::from("callee"), false).await;
                            if !self.media.early_media_sent {
                                // Child-leg session: pin the dialed agent
                                // BEFORE the leg-scoped ringing (see the
                                // early-media branch).
                                self.ensure_child_agent_pinned().await;
                                self.update_leg_state(&LegId::from("callee"), LegState::Ringing);
                            }
                            if let Some(dialog) = self.caller_dialog.as_ref() {
                            if let Err(e) = dialog.ringing(None, None) {
                                warn!(session_id = %self.id,
                                    session_id = %self.context.session_id,
                                    error = %e,
                                    "Failed to send 180 Ringing"
                                );
                            }
                            }

                            self.emit_call_ringing(None, false, None);
                        }
                        self.update_snapshot_cache();
                    } else if let Some(state) = state {
                        deferred_states.push(state);
                    }
                }
            }
        };
        for state in deferred_states {
            let _ = state_tx.send(state);
        }

        let (dialog_id, response): (DialogId, Option<rsipstack::sip::Response>) = result?;
        self.finalize_callee_connection(
            dialog_id,
            response,
            callee_uri,
            &invite_option,
            default_expires,
        )
        .await
    }

    /// Finalizes a successful callee connection after the INVITE 200 OK is received.
    /// Extracts callee SDP, answers the caller, registers the callee dialog, starts the
    /// session timer, and updates the snapshot cache.
    async fn finalize_callee_connection(
        &mut self,
        dialog_id: rsipstack::dialog::DialogId,
        response: Option<rsipstack::sip::Response>,
        callee_uri: rsipstack::sip::Uri,
        invite_option: &rsipstack::dialog::invitation::InviteOption,
        default_expires: u64,
    ) -> Result<(), CalleeError> {
        if let Some(handle) = self
            .server
            .active_call_registry
            .get_handle(&self.id.to_string())
        {
            self.server
                .active_call_registry
                .register_dialog_identity(&dialog_id, handle);
        }
        let callee_sdp = response.as_ref().and_then(|r: &rsipstack::sip::Response| {
            let body = r.body();
            Self::extract_sdp(body)
        });
        // Connecting the media peers replaces early-media playback directly;
        // do not switch the caller to silence before selecting the new source.

        let callee_guard =
            ClientDialogGuard::new(self.server.dialog_layer.clone(), dialog_id.clone());

        // Ensure callee leg exists in the MediaBridge.
        // For originate (UAC) path, the INVITE SDP was generated by RtpTrackBuilder,
        // so create_callee_track was never called and the bridge has no B leg.
        // Create one here so media_play / hold / comfort-noise can target it.
        if self.media.bridge.is_some() {
            let has_callee_leg = self.media_leg(&LegId::from("callee")).is_some();
            if !has_callee_leg {
                if let Some(ref callee_sdp_str) = callee_sdp {
                    let callee_is_webrtc =
                        Self::sdp_transport_mode(callee_sdp_str) == MediaTransport::WebRtc;
                    let callee_mode = self.callee_transport_mode(callee_is_webrtc);
                    let allow_codecs = self.resolve_effective_codecs();
                    let codecs = self
                        .media
                        .caller_offer
                        .as_ref()
                        .map(|offer| {
                            MediaNegotiator::build_callee_codec_offer_with_allow(
                                offer,
                                &allow_codecs,
                            )
                        })
                        .unwrap_or_default();
                    let video_codecs = if self.video_relay_enabled() {
                        self.media
                            .caller_offer
                            .as_ref()
                            .map(|offer| self.video_caps_from_sdp(offer))
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let cfg = self.build_leg_config(callee_mode, codecs, video_codecs);
                    // The callee leg feeds the same recording task so its
                    // ingress (the agent mic) can become the recorder's B
                    // channel while the call is held; its tap starts fully
                    // off (the caller leg owns both channels while bridged).
                    let recorder_sender = self.media.recording.capture_sender();
                    match crate::media::leg::LegInner::new("callee", &cfg, recorder_sender) {
                        Ok(leg) => {
                            // Starts fully OFF -- see `ensure_media_leg`; hold
                            // flips ingress->B via `apply_hold_recording_routes`.
                            leg.ingress_tap().set_capture_route(None, None);
                            if let Ok(offer) = leg.create_offer().await {
                                if self.bridge().is_some() {
                                    self.attach_media_leg(&LegId::from("callee"), leg);
                                    info!(
                                        session_id = %self.id,
                                        offer_len = offer.len(),
                                        "Created callee leg in bridge during finalize (originate path)"
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            warn!(
                                session_id = %self.id,
                                error = %e,
                                "Failed to create callee leg in bridge during finalize"
                            );
                        }
                    }
                }
            }
        }

        let caller_answer = self
            .prepare_caller_answer_from_callee_sdp(callee_sdp, false, rustrtc::SdpType::Answer)
            .await
            .map_err(|e| {
                warn!(session_id = %self.id,
                    session_id = %self.context.session_id,
                    error = %e,
                    "Failed to prepare caller answer"
                );
                into_callee_err(
                    &StatusCode::ServerInternalError,
                    Some(r#"SIP;cause=500;text="Media resource allocation failed""#.to_string()),
                )
            })?;

        self.meta.connected_callee_dialog_id = Some(dialog_id.clone());
        self.callee_dialogs.insert(dialog_id.clone(), ());
        let registry = &self.server.active_call_registry;
        if let Some(handle) = registry.get_handle(&self.context.session_id) {
            registry.register_dialog_identity(&dialog_id, handle);
        }
        self.callee_guards.push(callee_guard);

        self.accept_call(Some(callee_uri.to_string()), caller_answer)
            .await
            .map_err(|e| into_callee_err(&StatusCode::ServerInternalError, Some(e.to_string())))?;

        // Register callee dialog in unified map
        if let Some(dlg) = self.server.dialog_layer.get_dialog(&dialog_id) {
            self.legs.set_dialog(LegId::from("callee"), dlg);
        }
        if self
            .server
            .proxy_config
            .load()
            .session_timer_mode()
            .is_enabled()
        {
            if let Some(ref response) = response {
                let requested_session_interval = invite_option
                    .headers
                    .as_ref()
                    .and_then(|headers| {
                        headers
                            .iter()
                            .find(|header| {
                                header.name().eq_ignore_ascii_case(HEADER_SESSION_EXPIRES)
                            })
                            .map(|header| header.value().to_string())
                    })
                    .as_deref()
                    .and_then(SessionExpires::parse)
                    .map(|session_expires| session_expires.interval)
                    .unwrap_or_else(|| Duration::from_secs(default_expires));
                self.init_callee_timer(dialog_id.clone(), response, requested_session_interval);
            }
        }

        self.update_snapshot_cache();

        Ok(())
    }

    async fn prepare_callee_media_offer(
        &mut self,
        target: &crate::call::Location,
    ) -> Result<Option<Vec<u8>>> {
        let callee_is_webrtc = Self::callee_supports_webrtc(target);

        // Transport-aware parallel-fork caching. When multiple fork
        // targets share the same transport type, reuse the cached offer so all
        // forks promise the same bound port. Regenerate when transport differs
        // (e.g. one WebRTC fork and one RTP fork).
        if let Some(cached) = &self.media.callee_offer {
            if self.media.callee_offer_cached_webrtc == Some(callee_is_webrtc) {
                return Ok(Some(cached.clone().into_bytes()));
            }
        }
        self.media.callee_offer_cached_webrtc = Some(callee_is_webrtc);

        let caller_is_webrtc = self.is_caller_webrtc();
        let callee_sdp = if self.bypasses_local_media() && caller_is_webrtc == callee_is_webrtc {
            let allow_codecs = self.resolve_effective_codecs();
            if !allow_codecs.is_empty() {
                if let Some(ref caller_offer) = self.media.caller_offer {
                    let selected_codecs =
                        MediaNegotiator::build_codec_list_from_offer(caller_offer, &allow_codecs);
                    if selected_codecs.is_empty() {
                        warn!(session_id = %self.id,
                            session_id = %self.context.session_id,
                            context = "bypass callee offer",
                            "No compatible audio codec selected for pass-through SDP offer"
                        );
                        Some(caller_offer.clone())
                    } else {
                        Some(MediaNegotiator::rewrite_sdp_codec_list(
                            caller_offer,
                            &selected_codecs,
                        )
                        .unwrap_or_else(|| {
                            warn!(session_id = %self.id,
                                session_id = %self.context.session_id,
                                context = "bypass callee offer",
                                "Failed to rewrite pass-through SDP offer to selected audio codec list"
                            );
                            caller_offer.clone()
                        }))
                    }
                } else {
                    self.media.caller_offer.clone()
                }
            } else {
                self.media.caller_offer.clone()
            }
        } else {
            Some(self.create_callee_track(callee_is_webrtc).await?)
        };
        self.media.callee_offer = callee_sdp.clone();
        Ok(callee_sdp.map(|s| s.into_bytes()))
    }

    /// Create an INDEPENDENT media peer for a parallel-fork leg.
    ///
    /// Unlike [`Self::prepare_callee_media_offer`], this does NOT use the
    /// shared "callee" leg or its offer cache: each fork device needs its own
    /// UDP port so the symmetric-RTP latch can bind to that specific fork's
    /// RTP source (the shared leg's latch races between forks and can stick
    /// to the loser's address, killing the winner's audio).
    async fn create_fork_media_offer(
        &mut self,
        target: &crate::call::Location,
        leg_id: &str,
    ) -> Result<Option<Vec<u8>>> {
        let callee_is_webrtc = Self::callee_supports_webrtc(target);
        let mode = self.callee_transport_mode(callee_is_webrtc);
        let leg_id = crate::call::domain::LegId::from(leg_id);

        let (peer, offer) = self.create_leg_peer(&leg_id, mode).await?;
        // Ensure the logical leg entry exists before setting the media peer —
        // set_media_leg/get_mut silently drops when the entry is absent, and
        // build_target_invite_option's set_transport also no-ops on missing
        // entries, so fork-{idx} legs must be explicitly inserted here.
        if self.legs.get(&leg_id).is_none() {
            self.legs.insert(
                leg_id.clone(),
                crate::call::domain::Leg::new(leg_id.clone()),
            );
        }
        self.attach_media_leg(&leg_id, peer);
        Ok(Some(offer.into_bytes()))
    }

    async fn prepare_caller_answer_from_callee_sdp(
        &mut self,
        callee_sdp: Option<String>,
        force_regenerate: bool,
        callee_sdp_type: rustrtc::SdpType,
    ) -> Result<Option<String>> {
        let is_early_media = callee_sdp_type == rustrtc::SdpType::Pranswer;
        let rtp_timeout = self.rtp_timeout_config();

        // ── MediaBridge path: both legs exist → apply answer + bridge ────
        if let Some(callee_sdp_value) = callee_sdp.as_ref() {
            let has_callee_leg = self.media_leg(&LegId::from("callee")).is_some();

            let has_bridge =
                self.media_profile.path == MediaPathMode::Anchored || self.media.bridge.is_some();
            tracing::debug!(
                session_id = %self.id,
                has_bridge,
                has_callee_leg,
                "prepare_caller_answer_from_callee_sdp: checking MediaBridge path"
            );

            if has_bridge && has_callee_leg {
                let caller = self
                    .media_leg(&LegId::from("caller"))
                    .ok_or_else(|| anyhow!("Missing caller media peer"))?;
                let callee = self
                    .media_leg(&LegId::from("callee"))
                    .ok_or_else(|| anyhow!("Missing callee media peer"))?;
                if self.media.bridge.is_none() {
                    self.media.bridge = Some(MediaBridge::new_with_quality_stats(
                        self.id.to_string(),
                        self.context.dialplan.media.quality_stats.clone(),
                    ));
                }
                self.bridge_mut()
                    .unwrap()
                    .select_pair(caller, callee)
                    .await?;
                // Direct dialing owns this selection; later media resume restores it.
                self.bridge = BridgeConfig::bridge(LegId::from("caller"), LegId::from("callee"));
                let cmd_tx = self.cmd_tx.clone();
                let session_id = self.context.session_id.clone();
                // Once the callee answers, normalize caller audio to the
                // selected audio codec and answer caller video with only the
                // video capabilities accepted by the callee.
                let caller_answer = match (
                    self.media.answer.as_deref(),
                    self.media.caller_offer.as_deref(),
                ) {
                    (Some(answer), Some(caller_offer)) => {
                        let answer = self.rewrite_answer_to_selected_audio_codecs(
                            answer,
                            caller_offer,
                            Some(callee_sdp_value),
                            None,
                            "MediaBridge caller answer",
                        );
                        let caller_video_caps = self.video_caps_from_sdp(caller_offer);
                        let accepted_video_caps = MediaNegotiator::accepted_video_capabilities(
                            &caller_video_caps,
                            callee_sdp_value,
                        );
                        let answer = MediaNegotiator::rewrite_video_capabilities(
                            rustrtc::SdpType::Answer,
                            &answer,
                            &accepted_video_caps,
                        )
                        .map_err(|error| {
                            anyhow!("failed to build MediaBridge caller video answer: {error}")
                        })?;
                        Some(answer)
                    }
                    _ => self.media.answer.clone(),
                };
                self.media.answer = caller_answer.clone();

                {
                    let mb = self.bridge_mut().ok_or_else(|| anyhow!("No MediaBridge"))?;
                    if let Some(callee_leg) = mb.leg(LegSide::B) {
                        let sdp_type = callee_sdp_type;
                        callee_leg.apply_sdp(callee_sdp_value, sdp_type).await?;
                    }

                    // Keep the actual sender, egress codec, bridge profile and
                    // recorder profile aligned with the SDP returned to caller.
                    // This must happen before accept() activates the route.
                    if let (Some(leg), Some(answer)) =
                        (mb.leg(LegSide::A), caller_answer.as_deref())
                    {
                        leg.apply_profile_from_sdp(answer).await?;
                    }
                }

                // One-shot: only the first answer path (app answer or callee
                // answer) arms the relay-arm-failure monitor — a second
                // spawn would double the warn and the fallback command.
                let arm_relay_monitor = !self.meta.relay_arm_monitor_spawned;
                if arm_relay_monitor {
                    self.meta.relay_arm_monitor_spawned = true;
                }
                // Same one-shot rule for the media-health monitor: the answer
                // path can run more than once per session, and a second
                // watcher on the same bridge would duplicate every periodic
                // media_health trace and every proxy.media_stalled error.
                let arm_health_monitor = !self.meta.media_health_monitor_spawned;
                if arm_health_monitor {
                    self.meta.media_health_monitor_spawned = true;
                }
                let stall_detect_secs = self.context.dialplan.media.stall_detect_secs;
                let trace_interval_secs = self.context.dialplan.media.media_trace_interval_secs;
                let mb = self.bridge_mut().ok_or_else(|| anyhow!("No MediaBridge"))?;
                mb.accept(LegSide::B).await;
                mb.accept(LegSide::A).await;
                if !is_early_media {
                    Self::arm_bridged_rtp_timeouts(mb, rtp_timeout, cmd_tx.clone(), &session_id);
                }
                if arm_health_monitor {
                    Self::arm_media_health_monitor(
                        mb,
                        cmd_tx.clone(),
                        &session_id,
                        stall_detect_secs,
                        trace_interval_secs,
                    );
                }
                if arm_relay_monitor {
                    Self::arm_relay_arm_failure_monitor(mb, cmd_tx, &session_id);
                }

                // A real callee answered — any in-progress transfer is over.
                self.meta.transfer_in_progress = false;
                self.sync_rtp_timeout_pause();

                self.media.callee_answer_sdp = Some(callee_sdp_value.clone());
                return Ok(caller_answer);
            }
        }

        let Some(callee_sdp_value) = callee_sdp else {
            if callee_sdp_type == rustrtc::SdpType::Answer && self.media.early_media_sent {
                debug!(session_id = %self.id,
                    session_id = %self.context.session_id,
                    "Final 200 OK has no SDP; promoting the existing early-media descriptions to Answer"
                );

                let (caller_pc, callee_pc) = if self.media_profile.path == MediaPathMode::Anchored {
                    let caller_pc = self
                        .media_leg(&LegId::from("caller"))
                        .map(|peer| peer.pc().clone());
                    let callee_pc = self
                        .media_leg(&LegId::from("callee"))
                        .map(|peer| peer.pc().clone());
                    (caller_pc, callee_pc)
                } else {
                    (None, None)
                };

                if let Some(callee_pc) = callee_pc
                    && let Some(mut answer) = callee_pc.remote_description()
                    && answer.sdp_type == rustrtc::SdpType::Pranswer
                {
                    answer.sdp_type = rustrtc::SdpType::Answer;
                    if let Err(error) = callee_pc.set_remote_description(answer).await {
                        warn!(session_id = %self.id,
                            session_id = %self.context.session_id,
                            error = %error,
                            "Failed to promote callee remote pranswer"
                        );
                    }
                }

                if let Some(caller_pc) = caller_pc
                    && let Some(mut answer) = caller_pc.local_description()
                    && answer.sdp_type == rustrtc::SdpType::Pranswer
                {
                    answer.sdp_type = rustrtc::SdpType::Answer;
                    if let Err(error) = caller_pc.set_local_description(answer) {
                        warn!(session_id = %self.id,
                            session_id = %self.context.session_id,
                            error = %error,
                            "Failed to promote caller local pranswer"
                        );
                    }
                }
            }

            return Ok(if self.media.early_media_sent {
                self.media.answer.clone()
            } else {
                None
            });
        };

        let sdp_changed =
            self.media.callee_answer_sdp.as_deref() != Some(callee_sdp_value.as_str());

        if self
            .caller_dialog
            .as_ref()
            .is_some_and(|d| d.state().is_confirmed())
            && self.media.answer.is_some()
            && !sdp_changed
            && !force_regenerate
        {
            return Ok(self.media.answer.clone());
        }

        if self.media.callee_answer_sdp.is_some() && sdp_changed {
            debug!(session_id = %self.id,
                session_id = %self.context.session_id,
                "Callee SDP changed after early media; updating the existing media transport"
            );
        }

        let callee_sdp = Some(callee_sdp_value);
        let caller_answer = if self.media_profile.path == MediaPathMode::Anchored {
            if let Some(peer) = self.media_leg(&LegId::from("callee")) {
                peer.apply_sdp(callee_sdp.as_deref().unwrap(), callee_sdp_type)
                    .await?;
            }
            self.ensure_caller_leg().await?;
            self.media.answer.clone()
        } else {
            callee_sdp.clone()
        };

        self.media.callee_answer_sdp = callee_sdp.clone();
        self.media.answer = caller_answer.clone();

        Ok(caller_answer)
    }

    fn is_caller_webrtc(&self) -> bool {
        // Sniff the caller's SDP offer for WebRTC indicators (ICE + DTLS).
        // This is used during SDP bridge negotiation before leg_transport is populated.
        if let Some(ref offer) = self.media.caller_offer {
            offer.contains("a=ice-ufrag") && offer.contains("a=fingerprint")
        } else {
            self.legs.caller_is_webrtc()
        }
    }

    /// Classify a peer's media transport from its SDP:
    /// - `WebRtc` when it carries ICE + DTLS (`a=ice-ufrag` + `a=fingerprint`),
    /// - `Srtp` for SDES-SRTP (`RTP/SAVP` profile or an `a=crypto` line) without DTLS,
    /// - `Rtp` otherwise (plain `RTP/AVP`).
    fn sdp_transport_mode(sdp: &str) -> MediaTransport {
        if sdp.contains("a=ice-ufrag") && sdp.contains("a=fingerprint") {
            MediaTransport::WebRtc
        } else if sdp.contains("RTP/SAVP") || sdp.contains("a=crypto") {
            MediaTransport::Srtp
        } else {
            MediaTransport::Rtp
        }
    }

    /// Transport mode for the caller (UAS) leg, derived from the caller's offer
    /// so we answer with a matching media profile (e.g. answer an `RTP/SAVP`
    /// offer with `RTP/SAVP`, never downgrade SDES-SRTP to plain `RTP/AVP`).
    fn caller_transport_mode(&self) -> MediaTransport {
        if let Some(ref offer) = self.media.caller_offer {
            Self::sdp_transport_mode(offer)
        } else {
            self.legs
                .get_transport(&LegId::from("caller"))
                .unwrap_or(MediaTransport::Rtp)
        }
    }

    /// Transport mode for the callee (UAC) leg we generate an offer for. WebRTC
    /// callees are unchanged; for SIP callees we mirror SDES-SRTP from the caller
    /// leg ("secure in -> secure out") so anchored SIP<->SIP media stays
    /// encrypted end to end. Plain-RTP callers keep plain `RTP/AVP`.
    fn callee_transport_mode(&self, callee_is_webrtc: bool) -> MediaTransport {
        if callee_is_webrtc {
            MediaTransport::WebRtc
        } else if self.caller_transport_mode() == MediaTransport::Srtp {
            MediaTransport::Srtp
        } else {
            MediaTransport::Rtp
        }
    }

    fn callee_supports_webrtc(target: &Location) -> bool {
        if target.supports_webrtc {
            return true;
        }
        if matches!(
            target.destination.as_ref().and_then(|d| d.r#type),
            Some(Transport::Ws | Transport::Wss)
        ) {
            return true;
        }
        matches!(target.transport, Some(Transport::Ws | Transport::Wss))
    }

    /// Resolve bridge endpoint for a leg from leg_transport.

    pub(crate) async fn find_audio_receiver_track(
        pc: &rustrtc::PeerConnection,
    ) -> Option<Arc<dyn rustrtc::media::MediaStreamTrack>> {
        for transceiver in pc.get_transceivers() {
            if transceiver.kind() == rustrtc::MediaKind::Audio
                && let Some(receiver) = transceiver.receiver()
            {
                return Some(receiver.track());
            }
        }
        None
    }

    fn resolve_effective_codecs(&self) -> Vec<CodecType> {
        if !self.context.dialplan.allow_codecs.is_empty() {
            return self.context.dialplan.allow_codecs.clone();
        }

        if let Some(codecs) = self.match_destination_trunk_codecs() {
            return codecs;
        }

        if let Some(ref codecs) = self.server.proxy_config.load().audio_codecs {
            let parsed = parse_allowed_codecs(codecs);
            if !parsed.is_empty() {
                return parsed;
            }
        }

        vec![]
    }

    /// Try to find codecs by matching the callee URI host:port against trunk destinations.
    /// This covers both regular file-based trunks and DB-based (wholesale) trunks.
    fn match_destination_trunk_codecs(&self) -> Option<Vec<CodecType>> {
        let callee_uri = &self.context.dialplan.original.uri;
        let callee_host: String = callee_uri.host().to_string().to_lowercase();
        let callee_port: u16 = callee_uri.host_with_port.port.map(|p| p.0).unwrap_or(5060);

        let trunks = self.server.data_context.trunks_snapshot();
        for (_name, trunk) in trunks.iter() {
            if trunk.codec.is_empty() {
                continue;
            }
            if let Some((trunk_host, trunk_port)) = trunk_host_port(&trunk.dest) {
                if trunk_host.to_lowercase() == callee_host && trunk_port == callee_port {
                    let parsed = parse_allowed_codecs(&trunk.codec);
                    if !parsed.is_empty() {
                        return Some(parsed);
                    }
                }
            }
        }
        None
    }

    pub async fn create_callee_track(&mut self, callee_is_webrtc: bool) -> Result<String> {
        let id = LegId::from("callee");
        if !self.legs.contains_key(&id) {
            self.legs.insert(id.clone(), Leg::new(id));
        }
        let caller_mode = self.caller_transport_mode();
        let callee_mode = self.callee_transport_mode(callee_is_webrtc);
        self.legs
            .set_transport(LegId::from("caller"), caller_mode.clone());
        self.legs
            .set_transport(LegId::from("callee"), callee_mode.clone());

        if self.media_profile.path == MediaPathMode::Anchored {
            // Ensure caller leg exists
            self.ensure_caller_leg().await?;

            let (leg, mut sdp) = self
                .create_leg_peer(&LegId::from("callee"), callee_mode)
                .await?;
            self.attach_media_leg(&LegId::from("callee"), leg);

            // Rewrite codec list to respect allow/deny
            if let Some(ref caller_offer) = self.media.caller_offer {
                let allow_codecs = self.resolve_effective_codecs();
                let callee_offer_codecs = MediaNegotiator::build_callee_codec_offer_with_allow(
                    caller_offer,
                    &allow_codecs,
                );
                if !callee_offer_codecs.is_empty() {
                    if let Some(rewritten) =
                        MediaNegotiator::rewrite_sdp_codec_list(&sdp, &callee_offer_codecs)
                    {
                        sdp = rewritten;
                    }
                }
            }

            return Ok(sdp);
        }

        let (peer, sdp) = self
            .create_leg_peer(&LegId::from("callee"), callee_mode)
            .await?;
        self.attach_media_leg(&LegId::from("callee"), peer);
        Ok(sdp)
    }

    async fn ensure_caller_answer_sdp(&mut self) -> Option<String> {
        if let Some(answer) = self.media.answer.clone() {
            return Some(answer);
        }
        if self.bypasses_local_media() {
            if let Some(answer) = self.media.callee_answer_sdp.clone() {
                self.media.answer = Some(answer.clone());
                return Some(answer);
            }
        }
        if let Err(error) = self.ensure_caller_leg().await {
            warn!(session_id = %self.id, %error, "Failed to prepare caller media");
            return None;
        }
        self.media.answer.clone()
    }

    fn collect_replaced_recordings(&mut self) {
        if let Some(replaced) = self
            .context
            .dialplan
            .extensions
            .get::<crate::call::ReplacedSessionRecord>()
            && let Some((identity, segments)) = replaced.recordings.take()
        {
            self.completed_recording_segments.extend(segments);
            self.extensions.write().insert(identity);
        }
    }

    /// Whether THIS queue entry was reached through a transfer: the raw
    /// `transfer_source` stashed by the transfer flow (NOT
    /// `stashed_transfer_source`, whose agent-attribution fallback would
    /// misread a plain agent call as a transfer). A transfer-in entry
    /// inherits the transferrer's identity as caller ANI, so the queue's
    /// caller self-dispatch exclusion must stay off — a transfer back into
    /// the transferrer's own skill group dispatches to their device
    /// (production 2026-11-26).
    fn queue_entry_is_transfer_in(&self) -> bool {
        let Some(gw) = self.server.rwi_gateway.as_ref() else {
            return false;
        };
        let g = gw.read();
        g.meta_store
            .get_sync(&self.context.session_id.to_string())
            .is_some_and(|m| m.transfer_source.is_some())
    }

    pub async fn accept_call(&mut self, callee: Option<String>, sdp: Option<String>) -> Result<()> {
        // Agent-initiated calls (the agent's UA INVITEs the proxy directly):
        // the caller leg IS the agent leg — stamp its agent identity so every
        // leg-scoped RWI event for it carries `leg_role: "agent"`. Idempotent.
        self.stamp_caller_agent_identity().await;
        self.meta.connected_callee = callee.clone();
        // Outbound sessions may pin the originating agent. That pin belongs
        // to the caller leg and cannot stand in for the destination identity.
        let pinned_callee = self.pinned_agent_id().filter(|pinned| {
            self.legs
                .get(&LegId::from("caller"))
                .and_then(|leg| leg.agent_id.as_ref())
                != Some(pinned)
        });
        let callee_agent_id = match callee.as_deref() {
            Some(uri) => self.resolve_leg_agent_id(Some(uri), pinned_callee).await,
            None => None,
        };
        // PRD s25 S5（C2）：入呼应答腿盖章服务坐席身份 —— 直拨入呼不经
        // queue 派发的 LegConnected 盖章点，离场冻结
        //（`freeze_served_agent_attribution`）按腿自身身份定归属，缺章则
        // 完成转接后归因漂到转接目标（A 0 行 / B 双行）。
        //
        // OUTBOUND guard: on a direct softphone outbound the connected
        // callee leg is the CUSTOMER. The session pin names the ORIGINATING
        // agent (the A/caller leg). Stamping the customer leg would make its
        // BYE look like an agent hangup (`hangup_by=agent`) and emitting
        // a bogus `leg_role:"agent"` teardown for it. Only inbound/A2A shapes
        // have the served agent on the callee leg.
        if self.context.dialplan.direction != crate::call::DialDirection::Outbound
            && let Some(agent) = callee_agent_id.as_ref()
            && let Some(dialog_id) = self.meta.connected_callee_dialog_id.as_ref()
            && let Some(leg_id) = self.leg_id_for_dialog(&dialog_id.to_string())
            && let Some(leg) = self.legs.get_mut(&leg_id)
            && leg.agent_id.is_none()
        {
            info!(
                session_id = %self.id,
                leg_id = %leg_id,
                agent = %agent,
                "inbound answer: served agent stamped on the connected leg"
            );
            leg.agent_id = Some(agent.clone());
        }
        // Pin the session attribution too (not just the leg): the CC hook's
        // priority-1 read drives the end-of-call CDR. Direct inbound calls
        // used to lean on the parties-based fallback, which breaks once a
        // later transfer replaces the parties (prd 2026-11-10).
        if let Some(agent) = callee_agent_id
            && self.pinned_agent_id().is_none()
        {
            Self::set_pinned_agent_id(&self.extensions, &agent);
        }
        // A real callee/agent leg answered. Record this permanently so the
        // queue-abandon detector can tell "served then hung up" apart from
        // "hung up while still waiting" even after this leg terminates.
        if callee.is_some() {
            self.meta.ever_connected_callee = true;
        }

        let mut timer_headers = vec![];
        if self
            .server
            .proxy_config
            .load()
            .session_timer_mode()
            .is_enabled()
        {
            let default_expires = self
                .server
                .proxy_config
                .load()
                .session_expires
                .unwrap_or(DEFAULT_SESSION_EXPIRES);
            match self.init_server_timer(default_expires) {
                Ok(()) => {
                    let caller_dialog_id = self.caller_dialog_id();
                    if let Some(timer) = self.timers.get(&caller_dialog_id) {
                        if timer.enabled {
                            timer_headers.extend(build_session_timer_response_headers(timer));
                            debug!(session_id = %self.id,
                                session_expires = timer.session_interval.as_secs(),
                                refresher = ?timer.refresher,
                                "Session timer negotiated in 200 OK"
                            );
                        }
                    }
                }
                Err((code, text, reason)) => {
                    warn!(session_id = %self.id, code = %code, text = %text, ?reason, "Failed to initialize session timer");
                }
            }
        }

        let answer_sdp = if let Some(answer_sdp) = sdp {
            Some(answer_sdp)
        } else {
            self.ensure_caller_answer_sdp().await
        };

        // Caller media setup is complete and the final response is ready.
        // The answer timing installs its recorder immediately before 200 OK.
        self.set_auto_recorder_traced(Some(crate::config::RecordingAutoStartAt::Answer))
            .await;

        if let Some(answer_sdp) = answer_sdp {
            let mut headers = Self::sdp_headers();
            headers.extend(timer_headers);
            if let Some(focus) = self
                .context
                .dialplan
                .extensions
                .get::<crate::proxy::call::ConferenceFocusContext>()
            {
                headers.push(rsipstack::sip::Header::Contact(
                    format!("<{}>;isfocus", focus.uri).into(),
                ));
            }
            if let Some(dialog) = self.caller_dialog.as_ref() {
                if let Err(e) = dialog.accept(Some(headers), Some(answer_sdp.into_bytes())) {
                    if !self
                        .caller_dialog
                        .as_ref()
                        .is_some_and(|d| d.state().is_confirmed())
                    {
                        return Err(anyhow!("Failed to send answer: {}", e));
                    }
                }
            }
        }

        // A single-leg application does not arm the bridge RTP watchdog.
        if let Some(peer) = self.media_leg(&LegId::from("caller")) {
            peer.accept();
        }

        // PCM taps need the committed caller profile, not the provisional offer.
        self.maybe_autostart_live_quality(crate::call::quality::QualityStartWhen::Accepted).await;

        // A call has been answered (real callee or app) — any in-progress
        // blind transfer is over. Reconcile the watchdog: it is suppressed
        // again below only if an app is still driving the session.
        self.meta.transfer_in_progress = false;
        self.sync_rtp_timeout_pause();

        // Record the "Call answered" trace exactly once per logical answer.
        // A repeated self/app answer (no callee) — e.g. `auto_answer` on app
        // start combined with the app's own `ctrl.answer()` in `on_enter` —
        // must not append a duplicate event. A callee/agent answer always
        // records and carries agent detail so the trace shows who picked up.
        let answer_is_new = self.meta.answer_time.is_none() || callee.is_some();
        if answer_is_new {
            // Re-answering for an app must not reset the completed agent talk interval.
            self.meta.answer_time = Some(Instant::now());
            let mut ev = crate::call_errors::TraceEvent::new(
                crate::call_errors::TraceKind::Answer,
                "Call answered",
            )
            .severity(crate::call_errors::ErrSeverity::Info);
            if callee.is_some() {
                // Agent identity: prefer the routing-layer `resolved_agent_id`
                // (set by resolve_custom_targets / CC routing), otherwise fall
                // back to the connected callee's user part.
                let resolved_agent_id = self.pinned_agent_id().unwrap_or_default();
                let connected_callee = self.meta.connected_callee.clone();
                let agent_id = if !resolved_agent_id.is_empty() {
                    resolved_agent_id
                } else {
                    connected_callee
                        .as_deref()
                        .and_then(extract_sip_username)
                        .unwrap_or_else(|| connected_callee.clone().unwrap_or_default())
                };
                // Display name — only when the published `agent_id` extension
                // matches the resolved attribution (same guard as the
                // transfer-source snapshot), so an unrelated extension name is
                // never paired with a different agent.
                let agent_name = if !agent_id.is_empty()
                    && self.session_ext_get("agent_id").as_deref() == Some(agent_id.as_str())
                {
                    self.session_ext_get("agent_name").filter(|n| !n.is_empty())
                } else {
                    None
                };
                let mut detail = serde_json::json!({
                    "callee": connected_callee.clone().unwrap_or_default(),
                    "agent_id": agent_id,
                    "queue_name": self.meta.queue_name.clone().unwrap_or_default(),
                });
                if detail["agent_id"] == serde_json::Value::String(String::new()) {
                    detail.as_object_mut().map(|m| m.remove("agent_id"));
                }
                if let Some(name) = agent_name {
                    detail["agent_name"] = serde_json::Value::String(name);
                }
                if let Some(label) = self.meta.queue_label.clone().filter(|s| {
                    !s.is_empty() && self.meta.queue_name.as_deref() != Some(s.as_str())
                }) {
                    detail["queue_label"] = serde_json::Value::String(label);
                }
                if let Some(sg) = self.meta.skill_group_id.clone().filter(|s| !s.is_empty()) {
                    detail["skill_group"] = serde_json::Value::String(sg);
                }
                ev = ev.detail(detail);
            }
            self.record_trace(ev);
        }
        // The INVITE final status for an answered call is the 2xx that
        // established it (200 in practice). Lock it so later signaling (BYE,
        // re-INVITE failures, transfer failures) cannot change the CDR status.
        self.meta.invite_final_status.get_or_insert(200);

        let elapsed = self.context.start_time.elapsed().as_secs_f64();
        crate::metrics::sip::invite_latency_seconds(elapsed, "inbound");

        let session_id = self.id.to_string();
        let caller = self
            .meta
            .routed_caller
            .clone()
            .or_else(|| Some(self.context.original_caller.clone()));
        let callee = self
            .meta
            .connected_callee
            .clone()
            .or_else(|| self.meta.routed_callee.clone())
            .or_else(|| Some(self.context.original_callee.clone()));

        self.server
            .active_call_registry
            .update(&session_id, |entry| {
                entry.answered_at = Some(chrono::Utc::now());
                entry.status = crate::proxy::active_call_registry::ActiveProxyCallStatus::Talking;
                if entry.caller.is_none() {
                    entry.caller = caller.clone();
                }
                if entry.callee.is_none() {
                    entry.callee = callee.clone();
                }
            });

        // A caller-only answer (queue/IVR hold media) is not a two-leg
        // connection. Dynamic agent legs fire this hook at LegConnected.
        // Check the connected callee rather than app runtime state, which
        // can race with app startup and says nothing about agent answer.
        if self.meta.connected_callee.is_some() && !self.server.session_hooks.is_empty() {
            self.fire_on_call_connected_hooks(&LegId::from("callee")).await;
        }
        let replaced = if self.meta.connected_callee.is_some() {
            self.extensions
                .write()
                .remove::<crate::call::ReplacedSessionRecord>()
        } else {
            None
        };
        if let Some(replaced) = replaced {
            let (reply, completed) = tokio::sync::oneshot::channel();
            if let Err(error) = replaced
                .handle
                .send_command(CallCommand::SuppressCallRecord {
                    recordings: replaced.recordings.clone(),
                    reply,
                })
            {
                warn!(session_id = %self.id, old_session_id = %replaced.handle.session_id(), %error,
                        "Could not request replaced recording handoff; old record remains authoritative");
            } else if matches!(
                tokio::time::timeout(Duration::from_secs(5), completed).await,
                Ok(Ok(true))
            ) || replaced.recordings.committed_or_close()
            {
                self.collect_replaced_recordings();
            } else {
                warn!(session_id = %self.id, old_session_id = %replaced.handle.session_id(),
                        "Replaced recording handoff not confirmed; retaining the old record on failure");
            }
        }
        if !self.app_runtime.is_running() {
            self.emit_session_call_answered_once();
        }

        // This answer IS the "usable media arrives" event the deferred bridge
        // waits for: an app that issued `CallCommand::Bridge` while the final
        // answer's SDP was still landing left the pair deferred forever (the
        // negotiation handler's `is_bridged()` gate blocked the retry).
        self.retry_deferred_media_bridge().await;

        Ok(())
    }

    fn is_hold_direction(
        direction: rustrtc::Direction,
        offer: Option<&rustrtc::SessionDescription>,
    ) -> bool {
        if !matches!(direction, rustrtc::Direction::SendRecv) {
            return true;
        }
        // Per RFC 4317, c=IN IP4 0.0.0.0 also signals hold even when
        // direction is sendrecv (some endpoints use this convention). WebRTC
        // uses the same zero C-line with ICE for active media, so do not treat
        // an ICE media section as held.
        if let Some(offer) = offer {
            for section in offer
                .media_sections
                .iter()
                .filter(|section| section.kind == rustrtc::MediaKind::Audio)
            {
                if section.port == 0 {
                    return true;
                }
                if Self::section_has_zero_hold_connection(
                    section,
                    offer.session.connection.as_deref(),
                ) {
                    return true;
                }
            }
        }
        false
    }

    async fn get_local_reinvite_pc(&self, leg_id: &LegId) -> Option<rustrtc::PeerConnection> {
        self.media_leg(leg_id).map(|peer| peer.pc().clone())
    }

    async fn build_local_answer_from_pc(
        pc: &rustrtc::PeerConnection,
        offer_sdp: &str,
        video_caps: Option<&[rustrtc::VideoCapability]>,
    ) -> Result<String> {
        let offer = Self::parse_sdp(rustrtc::SdpType::Offer, offer_sdp, "re-INVITE offer")?;
        let has_video = offer
            .media_sections
            .iter()
            .any(|section| section.kind == rustrtc::MediaKind::Video);
        pc.set_remote_description(offer)
            .await
            .map_err(|e| anyhow!("Failed to apply re-INVITE offer: {}", e))?;

        if has_video && let Some(first_cap) = video_caps.and_then(|caps| caps.first()) {
            crate::media::leg::ensure_video_sender_for_pc(pc, first_cap)?;
        }

        let answer = pc
            .create_answer()
            .await
            .map_err(|e| anyhow!("Failed to create re-INVITE answer: {}", e))?;

        let answer = if let Some(caps) = video_caps {
            let rewritten = MediaNegotiator::rewrite_video_capabilities(
                rustrtc::SdpType::Answer,
                &answer.to_sdp_string(),
                caps,
            )
            .map_err(|error| anyhow!("failed to build re-INVITE video answer: {error}"))?;
            Self::parse_sdp(
                rustrtc::SdpType::Answer,
                &rewritten,
                "filtered re-INVITE answer",
            )?
        } else {
            answer
        };

        pc.set_local_description(answer)
            .map_err(|e| anyhow!("Failed to set re-INVITE local answer: {}", e))?;

        pc.local_description()
            .map(|desc| desc.to_sdp_string())
            .ok_or_else(|| anyhow!("PeerConnection has no local description after re-INVITE"))
    }

    /// Returns `true` when the connection C-line value represents a "zero" address,
    /// commonly used to signal media hold per RFC 4317.
    fn is_zero_connection(c: &str) -> bool {
        let trimmed = c.trim();
        trimmed == "IN IP4 0.0.0.0" || trimmed == "IN IP6 ::" || trimmed == "IN IP6 0:0:0:0:0:0:0:0"
    }

    fn section_has_zero_hold_connection(
        section: &rustrtc::MediaSection,
        session_connection: Option<&str>,
    ) -> bool {
        let uses_ice = section.protocol.contains("UDP/TLS")
            || section
                .attributes
                .iter()
                .any(|attribute| matches!(attribute.key.as_str(), "ice-ufrag" | "candidate"));
        !uses_ice
            && section
                .connection
                .as_deref()
                .or(session_connection)
                .is_some_and(Self::is_zero_connection)
    }

    /// Align the answer SDP direction per media section to the mirror of the
    /// offer direction per RFC 3264 §5.1:
    ///
    /// | Offer        | Answer       |
    /// |--------------|--------------|
    /// | `sendonly`   | `recvonly`   |
    /// | `recvonly`   | `sendonly`   |
    /// | `inactive`   | `inactive`   |
    /// | `sendrecv`   | `sendrecv`   |
    ///
    /// Also treats `port=0` and `c=IN IP4 0.0.0.0` (or `c=IN IP6 ::`)
    /// as equivalent to `inactive`.
    ///
    /// Sections are matched by index between offer and answer (the answer
    /// is expected to have the same number of `m=` lines).
    fn align_answer_direction_with_offer(offer_sdp: &str, answer_sdp: &str) -> String {
        let Ok(offer) = rustrtc::SessionDescription::parse(rustrtc::SdpType::Offer, offer_sdp)
        else {
            warn!("Failed to parse offer SDP, returning answer unchanged");
            return answer_sdp.to_string();
        };

        // Per offer-section: target answer direction string, or None to keep as-is.
        let target_dirs: Vec<Option<&'static str>> = offer
            .media_sections
            .iter()
            .map(|s| {
                if s.port == 0 {
                    return Some("inactive");
                }
                if Self::section_has_zero_hold_connection(s, offer.session.connection.as_deref()) {
                    return Some("inactive");
                }
                match s.direction {
                    rustrtc::Direction::SendOnly => Some("recvonly"),
                    rustrtc::Direction::RecvOnly => Some("sendonly"),
                    rustrtc::Direction::Inactive => Some("inactive"),
                    rustrtc::Direction::SendRecv => None,
                }
            })
            .collect();

        let mut out = String::with_capacity(answer_sdp.len() + 64);
        let mut section_idx = 0usize;
        let mut seen_m = false;

        for line in answer_sdp.lines() {
            let l = line.strip_suffix('\r').unwrap_or(line);
            if l.starts_with("m=") {
                section_idx = if seen_m { section_idx + 1 } else { 0 };
                seen_m = true;
                out.push_str(l);
                out.push_str("\r\n");
                continue;
            }
            if seen_m {
                if let Some(dir) = target_dirs.get(section_idx).copied().flatten() {
                    if matches!(l, "a=sendrecv" | "a=sendonly" | "a=recvonly" | "a=inactive") {
                        out.push_str("a=");
                        out.push_str(dir);
                        out.push_str("\r\n");
                        continue;
                    }
                }
            }
            out.push_str(l);
            out.push_str("\r\n");
        }

        out
    }

    async fn build_local_dialog_answer(
        &mut self,
        side: DialogSide,
        leg_id: &LegId,
        method: rsipstack::sip::Method,
        offer_sdp: &str,
    ) -> Result<String> {
        let parsed = Self::parse_sdp(rustrtc::SdpType::Offer, offer_sdp, "re-INVITE offer")?;

        // Determine hold state from audio direction (if present). If no audio
        // section (e.g. video-only re-INVITE), leave current leg state unchanged.
        let has_audio = parsed
            .media_sections
            .iter()
            .any(|s| s.kind == rustrtc::MediaKind::Audio);

        // Detect video addition: if the offer contains video but the current
        // session doesn't have video for this leg, dynamically add video tracks
        // to the bridge PCs.
        let offer_video_section = parsed
            .media_sections
            .iter()
            .find(|s| s.kind == rustrtc::MediaKind::Video);
        let offer_video_active = offer_video_section.is_some_and(|section| {
            section.port != 0 && section.direction != rustrtc::Direction::Inactive
        });
        let mut offered_video_caps = offer_video_active.then(|| {
            if self.video_relay_enabled() {
                self.video_caps_from_sdp(offer_sdp)
            } else {
                Vec::new()
            }
        });

        let had_video = self.legs.leg_has_video(leg_id);
        let peer_leg_id = self.bridged_peer_leg_id(leg_id);
        if offered_video_caps
            .as_ref()
            .is_some_and(|caps| !caps.is_empty())
        {
            let peer_key = peer_leg_id
                .as_ref()
                .ok_or_else(|| anyhow!("No bridged peer for re-INVITE leg {}", leg_id))?;
            if !self.legs.leg_has_video(peer_key) {
                let accepted_by_peer = self
                    .negotiate_added_video_with_peer(
                        leg_id,
                        peer_key,
                        method,
                        offered_video_caps.as_deref().unwrap_or_default(),
                    )
                    .await?;
                offered_video_caps = Some(accepted_by_peer);
            } else if let Some(peer_profile) = self
                .media
                .bridge
                .as_ref()
                .and_then(|_| self.media_leg(peer_key))
                .and_then(|leg| leg.negotiated())
            {
                let peer_video = peer_profile.video;
                if let Some(caps) = offered_video_caps.as_mut() {
                    caps.retain(|offered_cap| {
                        peer_video.iter().any(|peer_cap| {
                            offered_cap.codec_name.eq_ignore_ascii_case(&peer_cap.name)
                                && offered_cap.clock_rate == peer_cap.clock_rate
                        })
                    });
                }
            }
        }
        let accepted_video_active = offered_video_caps
            .as_ref()
            .is_some_and(|caps| !caps.is_empty());
        // Capture the active codec before applying the re-INVITE. If the new
        // offer still contains it, keep that codec instead of allowing a
        // reordered m-line to force an unnecessary transcode path.
        let previous_negotiated_codec = self
            .media
            .bridge
            .as_ref()
            .and_then(|_| self.media_leg(leg_id))
            .and_then(|leg| leg.negotiated())
            .and_then(|profile| profile.audio.map(|codec| codec.codec));

        // Track whether this leg accepted active video. A later re-INVITE may
        // transition the leg from audio-only to video and create the video
        // transceiver while building the local answer below.
        self.legs.set_video_state(leg_id, accepted_video_active);
        if accepted_video_active && !had_video {
            if let Some(video_codec) = offered_video_caps.as_ref().and_then(|caps| caps.first()) {
                info!(session_id = %self.id,
                    "Dynamically adding video m-line (codec={}, PT={}, clock={}) for leg {:?}",
                    video_codec.codec_name, video_codec.payload_type, video_codec.clock_rate, side
                );
            }
        }

        let pc = self
            .get_local_reinvite_pc(leg_id)
            .await
            .ok_or_else(|| anyhow!("No local PeerConnection available for {:?}", side))?;
        let mut answer_sdp =
            Self::build_local_answer_from_pc(&pc, offer_sdp, offered_video_caps.as_deref()).await?;
        if has_audio {
            let preferred_peer_sdp = peer_leg_id
                .as_ref()
                .and_then(|peer_id| self.legs.get_answer(peer_id))
                .or_else(|| match side {
                    DialogSide::Caller => self.media.callee_answer_sdp.as_deref(),
                    DialogSide::Callee => self.media.answer.as_deref(),
                });
            let context = match side {
                DialogSide::Caller => "caller re-INVITE answer",
                DialogSide::Callee => "callee re-INVITE answer",
            };
            answer_sdp = self.rewrite_answer_to_selected_audio_codecs(
                &answer_sdp,
                offer_sdp,
                preferred_peer_sdp,
                previous_negotiated_codec,
                context,
            );
        }

        // Align answer direction with offer per RFC 3264 §5.1
        answer_sdp = Self::align_answer_direction_with_offer(offer_sdp, &answer_sdp);

        // Refresh the peer's negotiated profile from the re-INVITE answer.
        // The session updates routing after applying the hold transition,
        // using the renegotiated codec instead of the call-setup profile.
        // Otherwise relay rules / RTCP relay generation can stay wrong (and
        // re-accumulate) after a mid-call codec change.
        if self.media.bridge.is_some() {
            let side_leg = self.media_leg(leg_id);
            if let Some(leg) = side_leg {
                leg.refresh_observer();
                if let Err(error) = leg.apply_profile_from_sdp(&answer_sdp).await {
                    warn!(
                        session_id = %self.id,
                        %error,
                        "Failed to synchronize MediaBridge leg codec after re-INVITE"
                    );
                }
            }
        }

        match side {
            DialogSide::Caller => {
                self.media.caller_offer = Some(offer_sdp.to_string());
                self.media.answer = Some(answer_sdp.clone());
            }
            DialogSide::Callee => {
                self.media.callee_offer = Some(answer_sdp.clone());
                self.media.callee_answer_sdp = Some(answer_sdp.clone());
            }
        }
        self.legs.set_answer(leg_id.clone(), answer_sdp.clone());
        self.update_snapshot_cache();
        Ok(answer_sdp)
    }

    // ── Hold/Unhold propagation helpers ──

    /// Propagate hold to the selected peer: updates leg state, sends a hold re-INVITE
    /// (media bypass) or starts hold music on its peer. `override_music`,
    /// if `Some`, is used instead of the normal header/extension/config chain.
    async fn propagate_hold_to_leg(
        &mut self,
        leg_id: &LegId,
        request_headers: &[rsipstack::sip::Header],
        override_music: Option<crate::call::domain::MediaSource>,
    ) -> Result<()> {
        info!(session_id = %self.id, %leg_id, "Propagating hold");

        self.update_leg_state(leg_id, LegState::Hold);

        let music = override_music.or_else(|| self.resolve_hold_music(request_headers));
        let session_id = self.id.clone();

        if let Some(peer) = self.media_leg(leg_id) {
            if self.media_side_for_leg(peer.id()).is_some() {
                if let Some(mb) = self.bridge_mut() {
                    mb.unbridge().await?;
                }
            }
            peer.pause_rtp_timeout();
            // The held peer legitimately stops sending — suppress stall edges.
            peer.set_ingress_quiet_expected(true);
            if let Some(music) = music {
                let path = match &music {
                    crate::call::domain::MediaSource::File { path } => path.clone(),
                    crate::call::domain::MediaSource::Url { url } => url.clone(),
                    _ => {
                        warn!(session_id = %session_id, "Unsupported hold music source type");
                        peer.set_egress_source(crate::media::egress::EgressSource::Silence)
                            .await?;
                        return Ok(());
                    }
                };
                let resolved = if path.starts_with("http://") || path.starts_with("https://") {
                    path
                } else {
                    Self::resolve_audio_file_path(&path)
                };
                match crate::media::audio_source::FileAudioSource::new(resolved.clone(), true).await
                {
                    Ok(audio) => {
                        peer.play_media(Box::new(audio), true).await?;
                        self.record_play_start(
                            format!("hold-music-{}", leg_id),
                            format!("hold music ({})", leg_id),
                        );
                    }
                    Err(e) => {
                        warn!(session_id = %session_id, %leg_id, path = %resolved, error = %e,
                            "Hold music failed to load, falling back to silence");
                        peer.set_egress_source(crate::media::egress::EgressSource::Silence)
                            .await?;
                    }
                }
            } else {
                peer.set_egress_source(crate::media::egress::EgressSource::Silence)
                    .await?;
            }
        } else {
            let hold_sdp = self.generate_sdp_for_side(leg_id, true)?;
            if leg_id.as_str() == "callee" && self.legs.get_dialog(leg_id).is_none() {
                if let Some(response_sdp) = self.send_reinvite_to_callee_dialogs(&hold_sdp).await? {
                    self.media.callee_answer_sdp = Some(response_sdp);
                }
            } else if let Err(e) = self.send_reinvite_to_leg(leg_id, hold_sdp).await {
                warn!(session_id = %self.context.session_id, %leg_id, error = %e, "Failed to send hold re-INVITE to peer");
            }
        }
        // Keep both parties' live mic audio in the recording while held.
        self.apply_hold_recording_routes();
        Ok(())
    }

    async fn propagate_unhold_to_leg(&mut self, leg_id: &LegId) -> Result<()> {
        info!(session_id = %self.id, %leg_id, "Propagating unhold");
        self.update_leg_state(leg_id, LegState::Connected);
        if let Some(peer) = self.media_leg(leg_id) {
            // Restoring the route replaces hold playback with live media.
            // A separate stop could silence a relay that is already active.
            peer.resume_rtp_timeout();
            peer.set_ingress_quiet_expected(false);
            // Same logical-pair recovery as handle_unhold: direct-dialed
            // calls never populate the logical bridge, and an app-exit
            // unhold is an explicit resume request.
            if self.bridge.legs.len() != 2
                && let Some(mb) = self.media.bridge.as_ref()
            {
                let pair: Vec<LegId> = [mb.leg(LegSide::A), mb.leg(LegSide::B)]
                    .into_iter()
                    .flatten()
                    .map(|leg| leg.id().clone())
                    .collect();
                if pair.len() == 2 {
                    info!(
                        session_id = %self.id,
                        leg_a = %pair[0], leg_b = %pair[1],
                        "Propagated unhold: logical bridge pair missing — recovered from media bridge"
                    );
                    self.bridge = BridgeConfig::bridge(pair[0].clone(), pair[1].clone());
                }
            }
            self.update_media_path().await;
        } else {
            let unhold_sdp = self.generate_sdp_for_side(leg_id, false)?;
            if leg_id.as_str() == "callee" && self.legs.get_dialog(leg_id).is_none() {
                if let Some(response_sdp) =
                    self.send_reinvite_to_callee_dialogs(&unhold_sdp).await?
                {
                    self.media.callee_answer_sdp = Some(response_sdp);
                }
            } else if let Err(e) = self.send_reinvite_to_leg(leg_id, unhold_sdp).await {
                warn!(session_id = %self.context.session_id, %leg_id, error = %e, "Failed to send unhold re-INVITE to peer");
            }
        }
        self.restore_recording_routes();
        Ok(())
    }
    /// Route hold/unhold for an attended-transfer room leg to the partner
    /// session. After the transferor departs, the in-session bridged peer is
    /// the retired consult dialog — the real peer leg lives in the partner
    /// session, which applies its own proven propagate path (hold re-INVITE
    /// + hold music) on it. The held side's mixer feed is paused by the
    /// partner's hold handler, so the hold music is the single egress writer
    /// (mixer + hold source on the same track would interleave garbage).
    async fn route_transfer_room_hold(
        &mut self,
        leg_id: &LegId,
        prev: Option<LegState>,
        new_state: LegState,
    ) {
        let Some(partner) = self.transfer_partner.clone() else {
            return;
        };
        if !matches!(
            (prev, new_state),
            (Some(LegState::Connected), LegState::Hold)
                | (Some(LegState::Hold), LegState::Connected)
        ) {
            return;
        }
        let cmd = if new_state == LegState::Hold {
            crate::call::domain::CallCommand::Hold {
                leg_id: partner.their_leg.clone(),
                music: None,
            }
        } else {
            crate::call::domain::CallCommand::Unhold {
                leg_id: partner.their_leg.clone(),
            }
        };
        info!(
            session_id = %self.id,
            leg = leg_id.as_str(),
            partner_session = %partner.partner_session,
            their_leg = %partner.their_leg,
            hold = new_state == LegState::Hold,
            "Transfer-room hold state routed to partner session"
        );
        if let Err(error) = partner.cmd_tx.send(cmd).await {
            warn!(
                session_id = %self.id,
                partner_session = %partner.partner_session,
                %error,
                "Failed to route transfer-room hold state to partner"
            );
        }
    }

    async fn apply_reinvite_hold_transition(
        &mut self,
        side: DialogSide,
        leg_id: &LegId,
        offer: &rustrtc::SessionDescription,
        request_headers: &[rsipstack::sip::Header],
    ) {
        let has_audio = offer
            .media_sections
            .iter()
            .any(|s| s.kind == rustrtc::MediaKind::Audio);
        if !has_audio {
            return;
        }

        let offer_direction = offer
            .media_sections
            .iter()
            .find(|s| s.kind == rustrtc::MediaKind::Audio)
            .map(|s| s.direction);

        let new_state = if Self::is_hold_direction(offer_direction.unwrap_or_default(), Some(offer))
        {
            LegState::Hold
        } else {
            LegState::Connected
        };

        let prev = self.leg_prev_state(&leg_id);
        self.update_leg_state(&leg_id, new_state);
        self.fire_hold_transition_hooks(&leg_id, prev, new_state)
            .await;

        // Only B's inbound consultation re-INVITE means a private-talk switch.
        // Initialization, C's offers and PBX/API media changes are not switches.
        // Once attached to a room (including attended transfer), stop inference.
        if matches!(side, DialogSide::Caller)
            && leg_id.as_str() == "caller"
            && self.meta.answer_time.is_some()
            && self
                .legs
                .get(&self.resolve_transfer_leg())
                .is_some_and(|leg| matches!(leg.state, LegState::Connected | LegState::Hold))
            && self.conference.is_none()
            && !self.meta.transferred
            && !self.meta.transfer_in_progress
            && self.pending_refers.is_empty()
            && matches!(
                (prev, new_state),
                (Some(LegState::Connected), LegState::Hold)
                    | (Some(LegState::Hold), LegState::Connected)
            )
        {
            let consultation = self
                .context
                .dialplan
                .extensions
                .get::<crate::proxy::call::TrunkReentryCorrelation>()
                .is_none()
                && self.extensions
                    .read()
                    .get::<crate::proxy::proxy_call::session_hooks::PeerDispatchSessionId>()
                    .is_none()
                && self.meta
                .root_session_id
                .as_deref()
                .is_some_and(|root| root != self.context.session_id)
                && self
                    .legs
                    .get(&leg_id)
                    .is_some_and(|leg| leg.agent_id.is_some())
                && self.pinned_agent_id().is_some();
            if consultation {
                self.emit_typed_rwi_event(&crate::rwi::ConsultSwitched {
                    call_id: self.root_session_id_str(),
                    transfer_id: self.context.session_id.clone(),
                    talking_to: if new_state == LegState::Hold {
                        "customer"
                    } else {
                        "consult"
                    }
                    .into(),
                });
            }
        }

        // Attended-transfer room: route the hold/unhold to the partner
        // session (the bridged peer is the retired consult dialog). The
        // partner applies the proven propagate path on the real peer leg.
        self.route_transfer_room_hold(leg_id, prev, new_state).await;
        if self.transfer_partner.is_some() {
            return;
        }

        // Cross-leg hold propagation only applies when the proxy anchors media
        // (a MediaBridge is present). In bypass mode the peer already received
        // the relayed offer — this hold UPDATE was forwarded to the callee
        // as-is and answered there — so propagating hold with a separate
        // re-INVITE would push a redundant/conflicting offer to the peer and
        // wait for an answer that may never come, hanging the dialog.
        if self.bypasses_local_media() {
            return;
        }

        // Own-side media restore: when this leg unholds while the bridge is
        // down, the media path must be rebuilt or hold music loops forever.
        if new_state == LegState::Connected
            && self.bridge.legs.len() == 2
            && !self.bridge().is_some_and(|mb| mb.is_bridged())
        {
            self.update_media_path().await;
        }

        let Some(peer_leg_id) = self.bridged_peer_leg_id(leg_id) else {
            return;
        };
        let peer_transition = match (self.leg_prev_state(&peer_leg_id), new_state) {
            (Some(LegState::Hold), LegState::Connected) => Some(false),
            (Some(LegState::Connected), LegState::Hold) => Some(true),
            _ => None,
        };
        if let Some(is_hold) = peer_transition {
            let result = if is_hold {
                self.propagate_hold_to_leg(&peer_leg_id, request_headers, None)
                    .await
            } else {
                self.propagate_unhold_to_leg(&peer_leg_id).await
            };
            if let Err(error) = result {
                warn!(session_id = %self.id, %peer_leg_id, %error, "Failed to propagate hold state to bridged peer");
            }
        }
    }

    /// Resolve hold music source by priority:
    /// 1. X-Hold-Music header in the re-INVITE request
    /// 2. X-Hold-Music in session extensions (from initial INVITE / CC addon,
    ///    e.g. skill-group `metadata.hold_music` injected by the CC hook)
    /// 3. PBX default from ProxyConfig (`[proxy].hold_music`)
    /// 4. Built-in default hold music (sounds/hold-music-8k.wav)
    pub(crate) fn resolve_hold_music(
        &self,
        request_headers: &[rsipstack::sip::Header],
    ) -> Option<crate::call::domain::MediaSource> {
        // 1. re-INVITE X-Hold-Music header
        if let Some(val) = request_headers
            .iter()
            .find(|h| h.name().eq_ignore_ascii_case("X-Hold-Music"))
            .map(|h| h.value().to_string())
        {
            return Some(Self::parse_hold_music_value(&val));
        }
        // 2. Session extensions (set by CC addon or from initial INVITE metadata)
        if let Some(val) = self.session_ext_get("X-Hold-Music") {
            return Some(Self::parse_hold_music_value(&val));
        }
        // 3. PBX default
        if let Some(path) = &self.server.proxy_config.load().hold_music {
            return Some(crate::call::domain::MediaSource::File { path: path.clone() });
        }
        // 4. Built-in default so the held party always hears hold audio
        //    (Chinese pentatonic loop, not the agent ringback).
        Some(crate::call::domain::MediaSource::File {
            path: crate::call::DEFAULT_HOLD_AUDIO.to_string(),
        })
    }

    fn parse_hold_music_value(value: &str) -> crate::call::domain::MediaSource {
        let trimmed = value.trim().to_string();
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            crate::call::domain::MediaSource::Url { url: trimmed }
        } else {
            crate::call::domain::MediaSource::File { path: trimmed }
        }
    }

    /// Generate hold (sendonly) / unhold (sendrecv) SDP for a side, reusing
    /// that side's last negotiated SDP (answer, else offer).
    fn generate_sdp_for_side(&self, side: &LegId, sendonly: bool) -> Result<String> {
        let direction = if sendonly { "sendonly" } else { "sendrecv" };
        self.sdp_for_side_with_direction(side, direction)
    }

    /// The side's last negotiated SDP (answer, else offer) rewritten to
    /// `direction`. Used when a relayed re-INVITE offer's transport style
    /// (RTP vs WebRTC) doesn't match what the target leg originally
    /// negotiated — the leg's own SDP is the only style it can process.
    fn sdp_for_side_with_direction(&self, side: &LegId, direction: &str) -> Result<String> {
        let sdp = if let Some(peer) = self.legs.media_leg(side) {
            if let Some(local) = peer.pc().local_description() {
                rustrtc::modify_sdp_direction(&local.to_sdp_string(), direction)
            } else {
                let base_sdp = self.side_base_sdp(side)?;
                rustrtc::modify_sdp_direction(&base_sdp, direction)
            }
        } else {
            let base_sdp = self.side_base_sdp(side)?;
            rustrtc::modify_sdp_direction(&base_sdp, direction)
        };
        Ok(self.pin_sdp_to_negotiated_codec(side, sdp))
    }

    /// The side's stored SDP fallback (answer, else offer) for hold/unhold.
    fn side_base_sdp(&self, side: &LegId) -> Result<String> {
        let base_sdp = if side.0 == "callee" {
            self.media
                .callee_answer_sdp
                .as_deref()
                .or(self.media.callee_offer.as_deref())
        } else {
            self.media
                .answer
                .as_ref()
                .or(self.media.caller_offer.as_ref())
                .map(|s| s.as_str())
        }
        .ok_or_else(|| anyhow!("No SDP available for {} hold/unhold", side.0))?;
        Ok(base_sdp.to_string())
    }

    /// Pin an outgoing hold/unhold offer to the codec the leg already
    /// negotiated.
    ///
    /// A hold/resume re-INVITE is a direction change, not a renegotiation:
    /// re-offering the full codec list lets the peer answer with a different
    /// codec, while the anchored media path (conference-room bridge encoder,
    /// transcoder profile) keeps the codec it armed at join/bridge time. The
    /// leg's egress sender then stamps the NEW payload type on the OLD
    /// codec's bytes and the peer decodes a foreign payload as its new codec
    /// — audible broadband noise right after hold/resume (production
    /// 2026-11-14, transfer-room cross-platform calls over TURN).
    ///
    /// RFC 3264 §8 permits re-offering a subset of the negotiated codecs, so
    /// pinning is protocol-clean. Falls back to the untouched SDP when the
    /// leg has no live profile or the rewrite fails.
    fn pin_sdp_to_negotiated_codec(&self, side: &LegId, sdp: String) -> String {
        let codec = self
            .legs
            .media_leg(side)
            .and_then(|leg| leg.negotiated())
            .and_then(|profile| profile.audio)
            .map(|audio| audio.codec);
        let pinned = pin_sdp_codec(sdp, codec);
        if let Some(codec) = codec {
            debug!(
                session_id = %self.id,
                %side,
                ?codec,
                "Hold/unhold offer pinned to the already-negotiated codec"
            );
        }
        pinned
    }

    /// RFC 3264 direction translation across the media anchor:
    /// the relaying leg's offer expresses its send/receive intent; the target
    /// leg's offer must express the complementary intent.
    fn cross_leg_direction(offer_sdp: &str) -> &'static str {
        let parsed = rustrtc::SessionDescription::parse(rustrtc::SdpType::Offer, offer_sdp).ok();
        let dir = parsed
            .as_ref()
            .and_then(|d| {
                d.media_sections
                    .iter()
                    .find(|s| s.kind == rustrtc::MediaKind::Audio)
            })
            .map(|s| s.direction);
        match dir {
            Some(rustrtc::Direction::SendOnly) => "recvonly",
            Some(rustrtc::Direction::RecvOnly) => "sendonly",
            Some(rustrtc::Direction::Inactive) => "inactive",
            _ => "sendrecv",
        }
    }

    /// WebRTC-style SDP (DTLS fingerprint / TLS-SRTP profile / setup attr).
    /// Bypass-mode relay assumes both legs speak the same style; a mismatch
    /// means the peer cannot process the offer verbatim.
    fn offer_is_webrtc(sdp: &str) -> bool {
        sdp.contains("a=fingerprint")
            || sdp.contains("UDP/TLS/RTP/SAVP")
            || sdp.contains("a=setup:")
    }
    async fn send_reinvite_to_callee_dialogs(&mut self, sdp: &str) -> Result<Option<String>> {
        let dialog_layer = self.server.dialog_layer.clone();
        let headers = Self::sdp_headers();
        let body = sdp.as_bytes().to_vec();

        let callee_ids: Vec<DialogId> = self
            .callee_dialogs
            .iter()
            .filter(|entry| {
                self.leg_id_for_dialog(&entry.key().to_string())
                    .is_some_and(|id| self.is_caller_peer(&id))
            })
            .map(|entry| entry.key().clone())
            .collect();

        let mut answer: Option<String> = None;
        for callee_dialog_id in callee_ids {
            if let Some(mut dialog) = dialog_layer.get_dialog(&callee_dialog_id) {
                let resp = match &mut dialog {
                    rsipstack::dialog::dialog::Dialog::Invite(d) => d
                        .reinvite(Some(headers.clone()), Some(body.clone()))
                        .await
                        .map_err(|e| anyhow!("re-INVITE to callee failed: {}", e))?,
                    _ => continue,
                };
                if let Some(response) = resp
                    && !response.body().is_empty()
                {
                    answer = Some(String::from_utf8_lossy(response.body()).to_string());
                }
            }
        }
        Ok(answer)
    }

    pub async fn handle_reinvite(
        &mut self,
        method: rsipstack::sip::Method,
        sdp: Option<String>,
    ) -> Result<Option<String>> {
        debug!(session_id = %self.id,
            ?method,
            sdp_present = sdp.is_some(),
            "Handling re-INVITE in B2BUA mode"
        );

        if method != rsipstack::sip::Method::Invite {
            return Err(anyhow!("Expected INVITE method, got {:?}", method));
        }

        let offer_sdp = match sdp {
            Some(s) => s,
            None => {
                return Ok(self.media.answer.clone());
            }
        };
        if !self.bypasses_local_media() {
            self.media.caller_offer = Some(offer_sdp.clone());
        }

        let callee_dialogs: Vec<DialogId> = self
            .callee_dialogs
            .iter()
            .map(|entry| entry.key().clone())
            .collect();

        if callee_dialogs.is_empty() {
            return Err(anyhow!("No callee dialogs available for B2BUA forwarding"));
        }

        let mut final_answer: Option<String> = None;
        let dialog_layer = self.server.dialog_layer.clone();

        for callee_dialog_id in callee_dialogs {
            if let Some(mut dialog) = dialog_layer.get_dialog(&callee_dialog_id) {
                let body = offer_sdp.clone().into_bytes();
                let headers = Self::sdp_headers();

                let resp: Option<rsipstack::sip::Response> = match &mut dialog {
                    Dialog::Invite(d) => d
                        .reinvite(Some(headers), Some(body))
                        .await
                        .map_err(|e| anyhow!("re-INVITE to callee failed: {}", e))?,
                    _ => continue,
                };

                if let Some(response) = resp
                    && !response.body().is_empty()
                {
                    let answer_sdp = String::from_utf8_lossy(response.body()).to_string();
                    // Keep the per-leg snapshots in sync with the forwarded
                    // re-INVITE so session refreshes reuse the latest
                    // negotiated SDP (same rationale as the bypass relay).
                    self.media.callee_offer = Some(offer_sdp.clone());
                    self.media.callee_answer_sdp = Some(answer_sdp.clone());
                    if self.media_profile.path == MediaPathMode::Anchored
                        || self.media.bridge.is_some()
                    {
                        final_answer = self
                            .prepare_caller_answer_from_callee_sdp(
                                Some(answer_sdp),
                                true,
                                rustrtc::SdpType::Answer,
                            )
                            .await?;
                    } else {
                        final_answer = Some(answer_sdp.clone());
                    }
                }
            }
        }

        if let Some(ref answer_sdp) = final_answer {
            let mut headers = Self::sdp_headers();
            let caller_dialog_id = self.caller_dialog_id();
            if let Some(timer_headers) = self.successful_refresh_response_headers(&caller_dialog_id)
            {
                headers.extend(timer_headers);
            }
            if let Some(dialog) = self.caller_dialog.as_ref() {
                dialog
                    .accept(Some(headers), Some(answer_sdp.clone().into_bytes()))
                    .map_err(|e| anyhow!("Failed to send 200 OK for re-INVITE: {}", e))?;
            }
        }

        Ok(final_answer)
    }

    /// Infer which leg this track_id belongs to from the canonical suffix.
    /// Returns (leg_label, Option<dynamic_leg_id>).
    pub(crate) fn resolve_audio_file_path(audio_file: &str) -> String {
        if audio_file.starts_with("http://") || audio_file.starts_with("https://") {
            return audio_file.to_string();
        }

        let path = Path::new(audio_file);
        if path.is_absolute() || path.exists() {
            return audio_file.to_string();
        }

        if audio_file.starts_with("config/") || audio_file.starts_with("./config/") {
            return audio_file.to_string();
        }

        let fallback = Path::new("config").join(audio_file);
        if fallback.exists() {
            fallback.to_string_lossy().to_string()
        } else {
            audio_file.to_string()
        }
    }

    /// Address advertised for a finished local recording in RWI events. The
    /// CDR pipeline archives pipeline-generated WAVs into
    /// `{root}/{YYYYMMDD}[/{HH}]/` right after teardown (before the CDR row
    /// is persisted), so events must carry the final archived location.
    /// Mirrors `RecordingUploadHook::archive_local_artifacts`: same root and
    /// daily/hourly layout, date from the call start time; custom paths
    /// outside the root stay untouched. Falls back to the original path when
    /// no policy is active, the media type never archives (`http`/`sipflow`),
    /// or the start time is unknown — the renamer also leaves the file in
    /// place in every fallback, so the address stays valid.
    pub(crate) fn predicted_recording_event_path(&self, path: &str) -> String {
        let policy_guard = self.server.recording_policy.load();
        let Some(policy) = policy_guard.as_ref() else {
            return path.to_string();
        };
        match policy.effective_recording_type() {
            crate::config::RecordingType::Local | crate::config::RecordingType::S3 => {}
            crate::config::RecordingType::Http | crate::config::RecordingType::Sipflow => {
                return path.to_string();
            }
        }
        let Ok(start) = chrono::DateTime::parse_from_rfc3339(&self.context.created_at)
            .map(|t| t.with_timezone(&chrono::Utc))
        else {
            return path.to_string();
        };
        let subdir = crate::callrecord::RecordingSubdir::parse(policy.subdir.as_deref());
        crate::callrecord::predicted_archive_path(
            &policy.recorder_path(),
            Path::new(path),
            subdir,
            start,
        )
    }

    /// Stop the active recorder and publish the completed segment (CDR +
    /// RWI events). Returns the finalized segment path, or `Ok(None)` when
    /// no recorder was armed; each caller keeps its own log/command-result
    /// policy for `Err`.
    async fn stop_and_publish_recording(&mut self) -> Result<Option<String>> {
        match self.media.recording.stop_recording().await {
            Ok(Some(result)) => {
                let path = result.path.clone();
                self.publish_recording_complete(result);
                Ok(Some(path))
            }
            Ok(None) => Ok(None),
            Err(e) => {
                // The CDR timeline must explain a missing/incomplete
                // recording — a failed stop often means the segment was not
                // finalized (no file, no upload, no CDR entry).
                self.record_trace(
                    crate::call_errors::TraceEvent::new(
                        crate::call_errors::TraceKind::Error,
                        format!("Recording failed to stop: {e}"),
                    )
                    .severity(crate::call_errors::ErrSeverity::Warn)
                    .code(crate::callrecord::recording_upload::recording_trace_codes::STOP_FAILED)
                    .detail(serde_json::json!({ "error": e.to_string() })),
                );
                Err(e)
            }
        }
    }

    pub(crate) fn publish_recording_complete(
        &mut self,
        result: crate::media::media_recorder::RecordingResult,
    ) {
        let (notify_app, unique_id) = match self.finalize_active_recording_segment(&result) {
            Some(pair) => pair,
            None => {
                // Discarded segment (e.g. outbound ringback slice on an
                // answered call): the file is already gone and no CDR entry
                // was registered — suppress every recording event.
                info!(
                    session_id = %self.id,
                    path = %result.path,
                    "Recording segment discarded; no events emitted"
                );
                return;
            }
        };
        let path = result.path;
        let duration = Duration::from_secs_f64(result.duration_secs);
        let file_size = result.file_size;
        info!(session_id = %self.id, path = %path, unique_id = ?unique_id, duration = ?duration, file_size, "Recording stopped");
        // Trace the finalized segment so the CDR timeline shows captured
        // media even when the upload pipeline fails later (missing
        // `recording.uploaded` next to this entry = upload-side problem).
        if let Some(segment) = self.completed_recording_segments.last() {
            self.record_trace(
                crate::call_errors::TraceEvent::new(
                    crate::call_errors::TraceKind::Recording,
                    format!("Recording stopped ({})", segment.segment_type),
                )
                .severity(crate::call_errors::ErrSeverity::Info)
                .code(crate::callrecord::recording_upload::recording_trace_codes::STOPPED)
                .duration((result.duration_secs * 1000.0) as i64)
                .detail(serde_json::json!({
                    "path": path,
                    "duration_secs": result.duration_secs,
                    "size_bytes": file_size,
                    "segment_type": segment.segment_type,
                    "unique_id": unique_id,
                })),
            );
        }
        let info = crate::call::app::RecordingInfo {
            path,
            duration,
            size_bytes: file_size,
        };
        if notify_app {
            let _ = self.app_event_bridge.send_app_event(
                crate::call::app::ControllerEvent::RecordingComplete(info.clone()),
            );
        }
        // UAC sessions (RWI originates) produce no session-path CDR — the
        // originate task builds the call record from the gateway state. Mirror
        // the completed segment into the call's user_data so that CDR carries
        // `recorder[]` + `recording_segments` exactly like every session-path
        // call (docs contract: every completed segment is written to the CDR).
        // Session-path calls are excluded: their reporter already consumes
        // `completed_recording_segments`.
        if self.reporter.is_none()
            && let Some(segment) = self.completed_recording_segments.last()
            && let Some(gateway) = self.server.rwi_gateway.as_ref()
        {
            let call_id = self.context.session_id.clone();
            match serde_json::to_value(segment) {
                Ok(entry) if !entry.is_null() => {
                    let mut data = gateway.read().get_user_data(&call_id);
                    let slots = data
                        .entry("completed_recording_segments".to_string())
                        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
                    if let serde_json::Value::Array(slots) = slots {
                        slots.push(entry);
                    }
                    if let Err(error) = gateway.write().set_user_data(&call_id, data) {
                        warn!(
                            session_id = %self.id,
                            path = %info.path,
                            %error,
                            "Failed to publish recording segment for the originate CDR"
                        );
                    }
                }
                _ => {
                    warn!(
                        session_id = %self.id,
                        path = %info.path,
                        "Failed to serialize recording segment for the originate CDR"
                    );
                }
            }
        }
        if let Some(gateway) = self.server.rwi_gateway.as_ref() {
            let call_id = self.context.session_id.clone();
            let meta = gateway.read().meta_store.get_sync(&call_id);
            let (caller_name, callee_name) = match meta {
                Some(ref meta) => (meta.caller_name.clone(), meta.callee_name.clone()),
                None => (None, None),
            };
            let reported_path = self.predicted_recording_event_path(&info.path);
            gateway.read().send_to_owner(&crate::rwi::RecordStopped {
                call_id: call_id.clone(),
                duration_secs: Some(info.duration.as_secs()),
                filename: Some(reported_path.clone()),
                unique_id,
                file_size: Some(info.size_bytes),
                download_url: Some(reported_path),
                caller_name,
                callee_name,
                called_phone: None,
                call_type: None,
                agent_id: None,
                agent_name: None,
                call_start_time: None,
                call_end_time: None,
                upload_time: None,
                switch_flag: None,
            });
        }
    }

    /// Called from the caller-hangup path: if an app is recording when the
    /// caller hangs up, finalize the recording and emit `RecordingComplete` so
    /// the running app's `on_record_complete` (e.g. voicemail message
    /// persistence) runs before the event loop is cancelled. Without this, a
    /// caller leaving a voicemail and hanging up would lose the message
    /// entirely — the primary voicemail use case.
    ///
    /// `on_record_complete` spawns its persistence work, so we only need to
    /// give the app event loop a brief, bounded window to execute it once.
    pub(crate) async fn finalize_recording_for_app_shutdown(&mut self) {
        if !self.media.recording.has_recorder_task() {
            return;
        }
        let completed = match self.stop_and_publish_recording().await {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(error) => {
                warn!(
                    session_id = %self.id,
                    %error,
                    "Failed to finalize recording on caller hangup"
                );
                return;
            }
        };
        // Only grant the event loop a grace when an app is actually running to
        // receive the RecordingComplete we just emitted. Call-level auto
        // recording has no app, so we must not delay session teardown (which
        // would also delay CDR generation) in that case.
        if completed && self.app_runtime.is_running() {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn cleanup(&mut self) {
        self.remember_ended_conference_agent();
        if let Some(jump) = self.pending_customer_transfer_release.take().and_then(|pending| pending.routed_jump) {
            self.release_routed_jump_hints(jump).await;
        }

        trace!(session_id = %self.context.session_id, "Cleaning up session");
        for (call_id, guard) in self.dialog_registry_guards.drain() {
            if let Err(error) = guard.release().await {
                warn!(session_id = %self.id, %call_id, %error, "Dialog owner removal failed");
            }
        }

        // Safety net for the session-level-only `call_answered` policy: a leg
        // reached Connected but the session-level event never fired.
        // App-answered sessions (IVR/queue) intentionally emit zero answered
        // events when the caller never reaches an agent, so those are excluded
        // via `has_started_app()`. Anything else is a call shape missing its
        // session-level emit site and must be investigated.
        if self.any_leg_reached_connected
            && !self
                .answered_event_emitted
                .load(std::sync::atomic::Ordering::Relaxed)
            && !self.app_runtime.has_started_app()
        {
            // Diagnostic shape fields: the reproduce requires knowing WHICH
            // flow reached Connected without the session-level emit — current
            // app, leg states and transfer progress narrow it down.
            let legs_summary = self
                .legs
                .iter()
                .map(|(id, leg)| format!("{}:{}", id, leg.state))
                .collect::<Vec<_>>()
                .join(",");
            warn!(
                session_id = %self.context.session_id,
                app = ?self.app_runtime.current_app(),
                transfer_in_progress = self.meta.transfer_in_progress,
                legs = %legs_summary,
                "session reached Connected but never emitted the session-level call_answered; \
                 a call shape may be missing its session-level emit site"
            );
            metrics::counter!("rwi_session_connected_without_answered_total").increment(1);
        }

        // Cancel the session's token FIRST so every child token (leg forwarders,
        // dialog monitors, conference bridges, DTMF forwarders, bridge loops)
        // is signalled to stop immediately. Otherwise those tasks keep running
        // until the session object is dropped — a leak window between cleanup
        // and Drop.
        self.cancel_token.cancel();

        // Stop inspection connections and emit transcript_ended.
        self.stop_live_quality("call_ended").await;

        // Flush any in-flight media plays that finished naturally (without an
        // explicit stop) so the trace shows their full duration + completion.
        let leftover: Vec<String> = self.active_plays.keys().cloned().collect();
        for track_id in leftover {
            self.record_play_end(&track_id, false);
        }

        // The call has entered terminal cleanup. Release tenant, carrier, and
        // trunk concurrent-call permits before any potentially slow cleanup.
        self.concurrent_call_lease.release_all();
        // Release leases acquired by routed app/transfer/originate legs.
        for lease in self.transient_leases.drain(..) {
            lease.release_all();
        }

        // Disarm any RTP inactivity timeouts on both legs.
        if let Some(mb) = self.media.bridge.as_mut() {
            mb.disarm_rtp_timeout(LegSide::A);
            mb.disarm_rtp_timeout(LegSide::B);
        }

        // Ensure the running app (IVR/voicemail/queue) is notified of session end.
        if self.app_runtime.is_running() {
            let _ = self.app_runtime.stop_app(None).await;
        }

        // Release any concurrency slots acquired by routing policy checks so
        // they don't permanently exhaust the configured budget. Uses
        // best-effort release (errors are logged inside the helper).
        let acquired_holds = std::mem::take(&mut *self.context.dialplan.concurrency_holds.lock());
        if !acquired_holds.is_empty() {
            if let Some(limiter) = self.server.frequency_limiter.as_ref() {
                crate::call::policy::PolicyGuard::release_concurrency_holds(
                    &acquired_holds,
                    limiter.as_ref(),
                )
                .await;
            }
        }

        self.callee_guards.clear();

        self.callee_event_tx = None;

        // Collect ALL active dialog IDs to hang up: pending set + caller dialog + callee dialogs.
        let mut dialogs_to_hangup = self.pending_hangup.clone();
        dialogs_to_hangup.insert(self.caller_dialog_id());
        for dialog_id in self.callee_dialogs.iter().map(|e| e.key().clone()) {
            dialogs_to_hangup.insert(dialog_id);
        }

        if !dialogs_to_hangup.is_empty() {
            let hangup_dialogs = dialogs_to_hangup
                .into_iter()
                .filter_map(|dialog_id| {
                    let (transfer_dialog, headers) = self.blind_release_byes.remove(&dialog_id).unzip();
                    transfer_dialog
                        .or_else(|| self.server.dialog_layer.get_dialog(&dialog_id))
                        .map(|dialog| (dialog, headers))
                })
                .filter(|(dialog, _)| !dialog.state().is_terminated())
                .collect::<Vec<_>>();
            let hangups: FuturesUnordered<_> = hangup_dialogs
                .into_iter()
                .map(|(dialog, headers)| async move {
                    dialog.hangup_with_headers(headers).await
                })
                .collect();

            if tokio::time::timeout(Duration::from_secs(2), hangups.collect::<Vec<_>>())
                .await
                .is_err()
            {
                warn!(session_id = %self.id,
                    session_id = %self.context.session_id,
                    "Timed out waiting for cleanup hangups"
                );
            }
        }

        self.callee_dialogs.clear();
        self.meta.connected_callee_dialog_id = None;
        self.timers.clear();
        self.update_refresh_disabled.clear();
        self.timer_queue.clear();
        self.timer_keys.clear();

        // Setup failures bypass the caller state receiver in run_main_loop.
        // Terminal cleanup must finish the unanswered UAS caller leg before
        // CDR publication and the existing CC-role teardown cascade.
        if self.caller_dialog.is_some() && self.meta.answer_time.is_none() {
            self.update_leg_state(&LegId::from("caller"), LegState::Ended);
        }

        // Resolve the final hangup reason BEFORE the CDR snapshot is reported:
        // enrich with IVR end reason and queue abandon detection so the call
        // record (trace + hangup reason), session hooks and RWI webhook all
        // carry the same, accurate terminal outcome.
        self.resolve_final_hangup_reason().await;

        // Finalize any in-flight recording before the CDR snapshot: flush the
        // WAV file and emit RecordStopped. Explicit `record.stop` paths come
        // here as a harmless no-op (stop_recording on an already-stopped
        // bridge returns Ok(None)). This covers sessions whose hangup never
        // runs the dialog-terminated finalize path — notably RWI-originated
        // (UAC) calls, whose caller dialog state channel is not wired into the
        // main loop.
        if self.media.recording.has_recorder_task() {
            if let Err(e) = self.stop_and_publish_recording().await {
                warn!(session_id = %self.id, error = %e, "Failed to finalize recording on cleanup");
            }
        }

        // Hold this session's own handle on the RWI cleanup guard across the
        // final event emission.  `report_with_rwi_guard` moves the sibling
        // clone into the CDR record; the call-record channel is bounded, so on
        // `Full`/`Closed` that record drops SYNCHRONOUSLY — without this
        // clone the guard cleanup (user_data / CallMeta / ownership wipe)
        // would run right here, BEFORE the `call_hangup` below is dispatched,
        // silently stripping `user_data` and call context from it.
        //
        // UAC (reporter-less) sessions must NOT hold this guard: their CDR is
        // built by the originate task AFTER this cleanup, using the gateway
        // state (user_data incl. the completed-recording-segment mirror,
        // CallMeta). A session-side guard would drop here and wipe that state
        // before the originate CDR could read it — the originate task's own
        // `RwiCallRecordGuard` owns the gateway lifecycle for UAC sessions.
        let rwi_state_guard = if self.reporter.is_some() {
            self.server
                .rwi_gateway
                .as_ref()
                .map(|gw| {
                    crate::rwi::RwiCallRecordGuard::for_session(
                        gw,
                        self.context.session_id.clone(),
                        &self.server.active_call_registry,
                        self.registry_instance,
                        !self.shares_root_session_key(&self.context.session_id),
                    )
                })
        } else {
            None
        };

        // Flush actor-owned partial PCM before the synchronous CDR snapshot.
        // Missing media evidence must never prevent hangup or CDR publication.
        for id in [LegId::from("caller"), self.resolve_transfer_leg()] {
            if let Some(peer) = self.media_leg(&id) {
                if let Err(error) = peer.finalize_volume().await {
                    warn!(session_id = %self.context.session_id, leg_id = %id, %error,
                        "Failed to finalize PCM volume before CDR");
                }
            }
        }

        // Normalize the terminal initiator ONCE for every consumer surface
        // (RWI `call_hangup`, CDR `metadata.hangup_by`, CC `cc_calls`). The
        // FIRST-BYE side stamp is final by now; computing before the ended
        // hooks also hands them a `NormalizedHangupBy` extension so the CC
        // hook persists exactly this value instead of re-deriving the
        // CC-centric `initiator()`.
        let hangup_by = self.session_hangup_by();
        if let Some(ref normalized) = hangup_by {
            self.extensions.write().insert(
                crate::proxy::proxy_call::session_hooks::NormalizedHangupBy(normalized.clone()),
            );
        }

        self.collect_replaced_recordings();
        if !self.cdr_sent.load(std::sync::atomic::Ordering::Relaxed)
            && let Some(reporter) = &self.reporter
        {
            let snapshot = self.record_snapshot();
            reporter.report_with_rwi_guard(snapshot, rwi_state_guard.clone());
            self.cdr_sent
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }

        // Fire on_call_ended hooks.
        let ended_duration_secs = if !self.server.session_hooks.is_empty() {
            let duration_secs = self
                .meta
                .answer_time
                .map(|t| t.elapsed().as_secs())
                .unwrap_or(0);
            let mut ctx = self.session_hook_ctx();
            let ended_agent = self.extensions.read().get::<EndedConferenceAgent>().cloned();
            if let Some((agent_id, generation)) = self
                .transfer_partner
                .as_ref()
                .and_then(|partner| partner.retained_agent.as_ref())
                .or_else(|| ended_agent.as_ref().map(|ended| &ended.0))
            {
                ctx.leg_agent_id = Some(agent_id.clone());
                ctx.leg_generation = Some(*generation);
            }
            let reason = self.meta.hangup_reason.clone();
            for hook in self.server.session_hooks.iter() {
                hook.on_call_ended(&ctx, reason.as_ref(), duration_secs)
                    .await;
            }
            // Hooks may have published the agent attribution — make it
            // visible to event enrichment before `call_hangup` is emitted.
            self.sync_agent_context_to_rwi_meta();
            duration_secs
        } else {
            self.meta
                .answer_time
                .map(|t| t.elapsed().as_secs())
                .unwrap_or(0)
        };

        // Keep liveness until ended hooks release their bindings; removing it earlier
        // lets recovery mistake normal teardown for a dead call.
        self.server
            .active_call_registry
            .remove_if_current(&self.context.session_id, self.registry_instance);

        // Emit hangup webhook with Display (lowercase) reason and actual SIP status.
        let hangup_reason_str = self.meta.hangup_reason.clone().map(|r| r.to_string());
        let sip_status = self.meta.last_error.as_ref().map(|(sc, _)| sc.code());
        let consultation_origin_owns_caller = self.routed_consultation_origin.is_some();
        self.release_consultation_origin(hangup_reason_str.as_deref(), hangup_by.as_deref());

        // Teardown-cascade leg events: attribution duplicates of the session
        // event for the CC-role legs still registered when the session ends.
        //
        // Mid-session leg exits already emitted their own leg-scoped hangup
        // (`emit_rwi_leg_hangup`) and removed the leg from the registry, so
        // what remains here are legs whose terminal transition never produced
        // an event — notably the agent bridge leg of a CTI click-to-dial /
        // queue call when the CUSTOMER hung up first (dialog dies in the
        // cascade), and the tracked-callee leg marked Ended by
        // `handle_callee_state` without removal (its death is reported by
        // nobody else). Without this, consumers filtering
        // `leg_role == "agent"` never see the agent leg's teardown at all
        // (the historical gate suppressed every cascade leg; only the session
        // event fired — the reported gap where an agent-outbound call that
        // ends after connect produced a single call_hangup with no leg_role).
        // Plain caller/callee legs stay silent: the session
        // event is their teardown record, and emitting for them would
        // duplicate every simple two-party hangup.
        //
        // Lifecycle invariant (no latches needed): every leg-scoped emission
        // site completes the terminal transition by REMOVING the leg, so a
        // leg present in the registry here has NOT been reported yet — this
        // cascade IS its terminal transition. Ended-but-registered legs are
        // exactly the tracked-callee-slot terminations described above.
        // Cluster child-leg sessions are skipped: their session event already
        // carries the dispatcher-declared `leg_role` (gated the same way
        // below), and a second leg-level event would double-report the same
        // teardown.
        if self.meta.child_leg_role.is_none() {
            for (leg_id, leg_role) in self.cc_leg_teardowns() {
                // The dedicated consultation release already identifies A.
                // Generic enrichment would attribute A's caller leg to B.
                if consultation_origin_owns_caller && leg_id == "caller" {
                    continue;
                }
                info!(
                    session_id = %self.id,
                    %leg_id,
                    %leg_role,
                    "Emitting leg-scoped call_hangup for established CC leg at session teardown"
                );
                self.emit_typed_rwi_event(&crate::rwi::CallHangup {
                    scope: crate::rwi::CallHangupScope::Leg,
                    leg_id: Some(leg_id),
                    leg_role: Some(leg_role),
                    call_id: self.context.session_id.clone(),
                    // Same story as the session event below — the leg-level
                    // event only ADDS the leg identity, so consumers never see
                    // contradictory duplicates racing the authoritative event.
                    reason: hangup_reason_str.clone(),
                    hangup_by: hangup_by.clone(),
                    sip_status,
                    duration_secs: Some(ended_duration_secs),
                });
            }
        }

        self.end_local_three_way(false);

        let hangup = crate::rwi::CallHangup {
            scope: if self.meta.child_leg_role.is_some() {
                crate::rwi::CallHangupScope::Leg
            } else {
                crate::rwi::CallHangupScope::Call
            },
            leg_id: None,
            // A child-leg session (cluster-dispatched queue agent / consult /
            // transfer) stamps the role the dispatcher declared — unless a
            // leg-scoped `call_hangup` already reported this dialog's
            // teardown (the emitter latches `child_role_hangup_reported` and
            // REMOVES the leg). Latch-based, NOT leg-state-based: a
            // ring-timeout teardown has no leg-scoped report and its legs
            // never reached Connected — the agent machine must still emit its
            // attributed `call_hangup` (prd contract).
            leg_role: self.meta.child_leg_role.clone().filter(|_| {
                !self
                    .child_role_hangup_reported
                    .load(std::sync::atomic::Ordering::Relaxed)
            }),
            call_id: self.context.session_id.clone(),
            reason: hangup_reason_str,
            hangup_by,
            sip_status,
            duration_secs: Some(ended_duration_secs),
        };
        let jump_result = self.extensions.read().get::<crate::rwi::event::IvrJumpResult>().cloned();
        if self.meta.child_leg_role.is_none()
            && let Some(ivr_jump_result) = jump_result
        {
            self.emit_typed_rwi_event(&crate::rwi::event::RootHangupWithIvrJump {
                hangup,
                ivr_jump_result,
            });
        } else if hangup.leg_role.as_deref() == Some("agent")
            && let Some(blind_transfer_release) = self.remote_blind_release()
        {
            self.emit_typed_rwi_event(&crate::rwi::event::BlindTransferLegHangup {
                hangup,
                blind_transfer_release,
            });
        } else if hangup.leg_role.as_deref() == Some("agent")
            && let Some(seat_transfer_release) = self.remote_seat_release()
        {
            self.emit_typed_rwi_event(&crate::rwi::event::SeatTransferLegHangup {
                hangup,
                seat_transfer_release,
            });
        } else {
            self.emit_typed_rwi_event(&hangup);
        }

        // Tear down the transport-level RTP rewrite bridge (fast-path relay)
        // on both legs BEFORE destroying the engine session / closing the
        // PeerConnections. The fast-path relay runs inline on the media worker
        // (RtpTransport::receive → RewriteBridge → peer IceConn). If it is still
        // armed when the peer PeerConnection is torn down, the relay can race
        // with PC close and dereference cleared/freed state, causing a media-
        // worker segfault (observed "media-worker segfault at 3 ip 0x3" under
        // sustained ~900-concurrent load after ~35min). Clearing is idempotent.
        for id in self.legs.keys() {
            if let Some(peer) = self.media_leg(id) {
                peer.pc().clear_rtp_rewrite_bridge();
            }
        }

        // De-register any legs that joined a conference. The ConferenceManager
        // retains participant state (leg_to_conference, mixer participant,
        // channels) keyed by leg; without an explicit removal a leg that hangs
        // up without a `conference_remove` command leaks that state (and keeps
        // the audio-mixer task alive) until the conference is destroyed.
        let conference_leg_ids: Vec<LegId> = self.legs.keys().cloned().collect();
        for leg_id in conference_leg_ids {
            if let Err(error) = self
                .server
                .conference_manager
                .remove_leg_from_all(&leg_id)
                .await
            {
                debug!(
                    session_id = %self.context.session_id,
                    %leg_id,
                    error = %error,
                    "Conference participant cleanup failed"
                );
            }
        }
        if let Some(join) = self.routed_consultation_data_join.take() {
            // The actor can no longer process a BindTransferPartner command.
            // Revoke any tentative room member before closing the data join.
            if let Some(leg) = self.conference.as_ref().map(|room| room.leg_id.clone()) {
                if let Err(error) = self.leave_conference_leg(&leg, None).await {
                    warn!(session_id = %self.id, %leg, %error,
                          "Cannot close consultation data join after room detach failed");
                } else {
                    self.emit_consultation_outcome(&join, None);
                }
            } else {
                self.emit_consultation_outcome(&join, None);
            }
        }
        // Failed setup can leave a factory-created room without participants.
        if let Some(focus) = self
            .context
            .dialplan
            .extensions
            .get::<crate::proxy::call::ConferenceFocusContext>()
        {
            if self
                .server
                .conference_server
                .get_conference(&focus.room)
                .await
                .is_some_and(|room| room.participant_count() == 0)
            {
                self.server
                    .conference_server
                    .destroy_conference(&focus.room)
                    .await
                    .ok();
            }
        }

        // MediaBridge teardown is handled by the session Drop / cleanup path.
        // Close it eagerly so per-leg wire_leg monitor tasks and the DTMF
        // forwarder stop now, not only when the session object drops.
        if let Some(mut mb) = self.media.bridge.take() {
            mb.close();
        }

        // RWI ownership and CallMeta are released by the guard carried in the
        // CallRecord, after every asynchronous completion hook has finished.
    }

    /// Enrich `meta.hangup_reason` with higher-level context before emitting
    /// the `call_hangup` webhook.
    ///
    /// This bridges two dimensions that the raw SIP-layer reason cannot express:
    ///
    /// 1. **Queue abandon** — if the caller hung up while queued and no agent
    ///    ever connected, the reason is refined from `ByCaller`/`Canceled` to
    ///    `Abandoned`. This covers both the SIP-layer `execute_queue` path and
    ///    the CallApp-based queue path.
    ///
    /// 2. **IVR end reason** — if an IVR app was the last thing controlling
    ///    the call (terminal exit: hangup, user_hangup, timeout, error), the
    ///    IVR dimension overrides the SIP reason so consumers can tell *why*
    ///    the IVR ended the call.
    pub(crate) async fn resolve_final_hangup_reason(&mut self) {
        // ── 1. Queue abandon catch-all ──────────────────────────────
        // Covers the CallApp-based queue path (where execute_queue is not
        // called and meta.queue_name may not be set via the SIP layer).
        // EXCLUDED: sessions already dispatched to an agent via the
        // transfer/bridge path (`MarkTransferred` marks the surviving caller
        // session there). The agent leg lives in another session, so this
        // session's `ever_connected_callee` stays false — without the
        // exclusion the caller-side teardown after a served call (including
        // the post-call CSAT survey's system hangup) would be misclassified
        // as a queue abandon. `resolved_agent_id` cannot be used here: it is
        // planted at TARGET RESOLUTION time, before the agent ever connects,
        // so genuine abandons during agent ringing carry it too.
        let in_queue = crate::proxy::proxy_call::call_meta::has_queue_name(&self.meta);
        if in_queue
            && !self.meta.transferred
            && !self.meta.ever_connected_callee
            && self.meta.connected_callee.is_none()
            && matches!(
                self.meta.hangup_reason,
                Some(CallRecordHangupReason::ByCaller)
                    | Some(CallRecordHangupReason::Canceled)
                    | Some(CallRecordHangupReason::Abandoned)
                    | None
            )
        {
            self.meta.hangup_reason = Some(CallRecordHangupReason::Abandoned);
            self.meta.error_code = Some(&crate::proxy::proxy_call::error_catalog::QUEUE_ABANDONED);
            let queue_name = crate::proxy::proxy_call::call_meta::effective_queue_name(&self.meta)
                .unwrap_or_default();
            let msg = if queue_name.is_empty() {
                "Caller abandoned the queue".to_string()
            } else {
                format!("Caller abandoned queue '{}'", queue_name)
            };
            let mut ev =
                crate::call_errors::TraceEvent::new(crate::call_errors::TraceKind::Queue, msg)
                    .severity(crate::call_errors::ErrSeverity::Warn)
                    .code(crate::proxy::proxy_call::error_catalog::QUEUE_ABANDONED.code);
            let mut detail = serde_json::json!({});
            if !queue_name.is_empty() {
                detail["queue_name"] = serde_json::Value::String(queue_name);
            }
            let resolved_agent_id = self.pinned_agent_id().unwrap_or_default();
            if !resolved_agent_id.is_empty() {
                detail["agent"] = serde_json::Value::String(resolved_agent_id);
            }
            if let Some(sg) = self.meta.skill_group_id.clone().filter(|s| !s.is_empty()) {
                detail["skill_group"] = serde_json::Value::String(sg);
            }
            ev = ev.detail(detail);
            self.record_trace(ev);
        }

        // ── 2. IVR end reason bridge ────────────────────────────────
        // Read ivr_end_reason from the shared session variables (written by
        // StepIvrApp::on_exit). Only terminal IVR reasons override — transfer
        // reasons are skipped because the call continued past the IVR.
        // If the RTP-inactivity watchdog fired it is the authoritative teardown
        // cause: keep `RtpTimeout` (recorded by `handle_hangup`) and skip the
        // IVR override so the RTP timeout is never masked.
        if self.meta.rtp_timeout_fired {
            return;
        }
        // A queue abandon classified above must not be reclassified by a stale
        // IVR end reason left by the IVR flow that handed the call off to the
        // queue (e.g. `ivr_end_reason = "user_hangup"`).
        if self.meta.error_code.map(|info| info.code)
            == Some(crate::proxy::proxy_call::error_catalog::QUEUE_ABANDONED.code)
        {
            return;
        }
        if let Some(ctx) = self.app_runtime.app_context() {
            let ivr_end = ctx.get_var("ivr_end_reason");
            let ivr_error = ctx.get_var("ivr_last_error");

            let ivr_override = match ivr_end.as_deref() {
                Some("normal") => {
                    self.meta.error_code = Some(&crate::call::app::error_catalog::IVR_NORMAL);
                    Some(CallRecordHangupReason::BySystem)
                }
                Some("hangup") => {
                    self.meta.error_code = Some(&crate::call::app::error_catalog::IVR_HANGUP);
                    Some(CallRecordHangupReason::BySystem)
                }
                // NOTE: SessionEndTag::UserHangup serializes as "user_hangup";
                // "remote_hangup" is a legacy value kept for compatibility.
                Some("user_hangup") | Some("remote_hangup") => {
                    self.meta.error_code = Some(&crate::call::app::error_catalog::IVR_USER_HANGUP);
                    Some(CallRecordHangupReason::ByCaller)
                }
                Some("timeout") => {
                    self.meta.error_code = Some(&crate::call::app::error_catalog::IVR_TIMEOUT);
                    Some(CallRecordHangupReason::Autohangup)
                }
                Some("error") => {
                    let msg = ivr_error.unwrap_or_else(|| "unknown ivr error".to_string());
                    self.meta.error_code =
                        Some(&crate::call::app::error_catalog::IVR_EXECUTE_ERROR);
                    Some(CallRecordHangupReason::Other(format!("ivr_error: {}", msg)))
                }
                // transfer / transfer_to_queue / transfer_to_ivr / chained /
                // cancelled — call continued; keep the SIP-layer reason.
                _ => None,
            };

            // Only record "IVR ended" for a terminal IVR outcome. For
            // continuation values (transfer/chained/cancelled) the error code
            // (if any) is stale state from earlier in the call and must not be
            // attributed to the IVR's ending.
            if let Some(reason) = ivr_override {
                if let Some(info) = self.meta.error_code {
                    self.record_trace(
                        crate::call_errors::TraceEvent::new(
                            crate::call_errors::TraceKind::Ivr,
                            format!("IVR ended: {}", info.message),
                        )
                        .severity(info.severity)
                        .code(info.code),
                    );
                }
                self.meta.hangup_reason = Some(reason);
            }
        }
    }

    pub fn init_server_timer(&mut self, default_expires: u64) -> Result<(), CalleeError> {
        let Some(server_dialog) = self.caller_dialog.as_ref() else {
            // UAC mode: no inbound caller dialog, so no session timer negotiation
            // against a caller.
            return Ok(());
        };
        let request = server_dialog.initial_request();
        let headers = &request.headers;
        let dialog_id = self.caller_dialog_id();
        let session_timer_mode = self.server.proxy_config.load().session_timer_mode();

        let supported = has_timer_support(headers);
        let session_expires_value = get_header_value(headers, HEADER_SESSION_EXPIRES);
        let mut timer = SessionTimerState::default();
        timer.mode = session_timer_mode;

        if let Some(min_se) = get_header_value(headers, HEADER_MIN_SE)
            .as_deref()
            .and_then(parse_min_se)
        {
            if timer.min_se < min_se {
                timer.min_se = min_se;
            }
        }

        if let Some(value) = session_expires_value {
            if let Some(session_expires) = SessionExpires::parse(&value) {
                if session_expires.interval < timer.min_se {
                    return Err(into_callee_err(
                        &StatusCode::SessionIntervalTooSmall,
                        Some(timer.min_se.as_secs().to_string()),
                    ));
                }

                timer.enabled = true;
                timer.session_interval = session_expires.interval;
                timer.active = true;
                timer.refresher =
                    select_server_timer_refresher(supported, true, session_expires.refresher);
            }
        } else if session_timer_mode.is_always() {
            timer.enabled = true;
            timer.session_interval = Duration::from_secs(default_expires).max(timer.min_se);
            timer.active = true;
            timer.refresher = select_server_timer_refresher(supported, false, None);
        }

        self.timers.insert(dialog_id.clone(), timer);
        self.schedule_timer(dialog_id);

        Ok(())
    }

    fn init_callee_timer(
        &mut self,
        dialog_id: DialogId,
        response: &rsipstack::sip::Response,
        requested_session_interval: Duration,
    ) {
        let headers = &response.headers;
        let session_expires_value = get_header_value(headers, HEADER_SESSION_EXPIRES);

        let mut timer = SessionTimerState::default();
        timer.mode = self.server.proxy_config.load().session_timer_mode();
        if let Some(session_expires) = session_expires_value
            .as_deref()
            .and_then(SessionExpires::parse)
        {
            timer.enabled = true;
            timer.active = true;
            timer.last_refresh = Instant::now();
            timer.session_interval = session_expires.interval;
            timer.refresher = select_client_timer_refresher(session_expires.refresher);
        } else if timer.mode.is_always() {
            timer.enabled = true;
            timer.active = true;
            timer.last_refresh = Instant::now();
            timer.session_interval = requested_session_interval;
            timer.refresher = SessionRefresher::Local;
        } else {
            timer.session_interval = requested_session_interval;
        }

        self.timers.insert(dialog_id.clone(), timer);
        self.schedule_timer(dialog_id);
    }

    pub(crate) fn caller_dialog_id(&self) -> DialogId {
        // In UAC mode there is no inbound caller dialog; the callee (B leg)
        // dialog is the only real dialog, so treat it as the primary.
        if let Some(d) = self.caller_dialog.as_ref() {
            return d.id();
        }
        if let Some(entry) = self.callee_dialogs.iter().next() {
            return entry.key().clone();
        }
        // No dialogs at all (early UAC stage): synthesize a placeholder.
        rsipstack::dialog::DialogId {
            call_id: format!("uac-{}", self.id.0),
            local_tag: "local".into(),
            remote_tag: "remote".into(),
        }
    }

    fn is_uac_dialog(&self, dialog_id: &DialogId) -> bool {
        // Determine UAC role from the dialog's actual type: a Client dialog
        // is UAC (we initiated), a Server dialog is UAS (we received).
        self.server
            .dialog_layer
            .get_dialog(dialog_id)
            .map(|d| {
                matches!(
                    d,
                    rsipstack::dialog::dialog::Dialog::Invite(invite)
                        if invite.role() == rsipstack::transaction::key::TransactionRole::Client
                )
            })
            .unwrap_or(false)
    }

    fn schedule_timer(&mut self, dialog_id: DialogId) {
        let timeout = self
            .timers
            .get(&dialog_id)
            .and_then(SessionTimerState::next_timeout);
        self.schedule_timer_with_timeout(dialog_id, timeout);
    }

    fn schedule_expiration_timer(&mut self, dialog_id: DialogId) {
        let timeout = self
            .timers
            .get(&dialog_id)
            .and_then(SessionTimerState::time_until_expiration);
        self.schedule_timer_with_timeout(dialog_id, timeout);
    }

    fn schedule_timer_with_timeout(&mut self, dialog_id: DialogId, timeout: Option<Duration>) {
        match timeout {
            Some(timeout) => {
                let current_key = self.timer_keys.get(&dialog_id).copied();
                let queue_key = if let Some(key) = current_key {
                    self.timer_queue.reset(&key, timeout);
                    key
                } else {
                    self.timer_queue.insert(dialog_id.clone(), timeout)
                };
                self.timer_keys.insert(dialog_id, queue_key);
            }
            None => self.unschedule_timer(&dialog_id),
        }
    }

    fn unschedule_timer(&mut self, dialog_id: &DialogId) {
        if let Some(key) = self.timer_keys.remove(dialog_id) {
            self.timer_queue.remove(&key);
        }
    }

    fn disable_update_refresh(&mut self, dialog_id: &DialogId) {
        self.update_refresh_disabled.insert(dialog_id.clone());
    }

    fn successful_refresh_response_headers(
        &self,
        dialog_id: &DialogId,
    ) -> Option<Vec<rsipstack::sip::Header>> {
        let timer = self.timers.get(dialog_id)?;
        if !timer.enabled || !timer.active {
            return None;
        }

        Some(build_session_timer_response_headers(timer))
    }

    fn should_fallback_to_reinvite(status: StatusCode) -> bool {
        matches!(
            status,
            StatusCode::MethodNotAllowed | StatusCode::NotImplemented
        )
    }

    fn should_try_update_refresh(&self, dialog_id: &DialogId) -> bool {
        !self.update_refresh_disabled.contains(dialog_id)
    }

    fn apply_refresh_min_se(
        &mut self,
        dialog_id: &DialogId,
        headers: &rsipstack::sip::Headers,
    ) -> Result<bool> {
        let Some(min_se_value) = get_header_value(headers, HEADER_MIN_SE) else {
            return Ok(false);
        };
        let Some(min_se) = parse_min_se(&min_se_value) else {
            return Ok(false);
        };

        let timer = self
            .timers
            .get_mut(dialog_id)
            .ok_or_else(|| anyhow!("No session timer for dialog {}", dialog_id))?;
        if timer.min_se < min_se {
            timer.min_se = min_se;
        }
        if timer.session_interval < min_se {
            timer.session_interval = min_se;
        }

        Ok(true)
    }

    fn complete_refresh_from_response(
        &mut self,
        dialog_id: &DialogId,
        response: &rsipstack::sip::Response,
    ) -> Result<()> {
        if let Some(timer) = self.timers.get_mut(dialog_id) {
            apply_refresh_response(timer, &response.headers)?;
        }
        Ok(())
    }

    fn fail_refresh_if_pending(&mut self, dialog_id: &DialogId) {
        if let Some(timer) = self.timers.get_mut(dialog_id)
            && timer.refreshing
        {
            timer.fail_refresh();
        }
    }

    fn build_refresh_headers(
        &self,
        dialog_id: &DialogId,
        include_content_type: bool,
    ) -> Result<Vec<rsipstack::sip::Header>> {
        let timer = self
            .timers
            .get(dialog_id)
            .ok_or_else(|| anyhow!("No session timer for dialog {}", dialog_id))?;
        Ok(build_session_timer_headers(timer, include_content_type))
    }

    async fn send_update_refresh_request(
        &mut self,
        dialog_id: &DialogId,
        headers: Vec<rsipstack::sip::Header>,
    ) -> Result<Option<rsipstack::sip::Response>> {
        if self.is_uac_dialog(dialog_id) {
            let Some(mut dialog) = self.server.dialog_layer.get_dialog(dialog_id) else {
                return Err(anyhow!("No callee dialog found for {}", dialog_id));
            };

            match &mut dialog {
                Dialog::Invite(invite_dialog) => invite_dialog
                    .update(Some(headers), None)
                    .await
                    .map_err(|e| anyhow!("UPDATE failed: {}", e)),
                _ => Err(anyhow!(
                    "Dialog {} is not a client INVITE dialog",
                    dialog_id
                )),
            }
        } else if let Some(dialog) = self.caller_dialog.as_ref() {
            dialog
                .update(Some(headers), None)
                .await
                .map_err(|e| anyhow!("UPDATE failed: {}", e))
        } else {
            // UAC mode: no inbound caller dialog to refresh.
            Ok(None)
        }
    }

    fn handle_update_refresh_response(
        &mut self,
        dialog_id: &DialogId,
        response: Option<rsipstack::sip::Response>,
        allow_retry: bool,
    ) -> UpdateRefreshOutcome {
        match response {
            Some(resp)
                if resp.status_code.kind()
                    == rsipstack::sip::status_code::StatusCodeKind::Successful =>
            {
                match self.complete_refresh_from_response(dialog_id, &resp) {
                    Ok(()) => UpdateRefreshOutcome::Refreshed,
                    Err(e) => UpdateRefreshOutcome::Failed(e),
                }
            }
            Some(resp) if resp.status_code == StatusCode::SessionIntervalTooSmall => {
                if !allow_retry {
                    return UpdateRefreshOutcome::Failed(anyhow!(
                        "UPDATE rejected with status {}",
                        resp.status_code
                    ));
                }

                match self.apply_refresh_min_se(dialog_id, &resp.headers) {
                    Ok(true) => UpdateRefreshOutcome::Retry,
                    Ok(false) => UpdateRefreshOutcome::Failed(anyhow!(
                        "UPDATE rejected with status {}",
                        resp.status_code
                    )),
                    Err(e) => UpdateRefreshOutcome::Failed(e),
                }
            }
            Some(resp) => {
                if Self::should_fallback_to_reinvite(resp.status_code.clone()) {
                    self.disable_update_refresh(dialog_id);
                    UpdateRefreshOutcome::FallbackToReinvite
                } else {
                    UpdateRefreshOutcome::Failed(anyhow!(
                        "UPDATE rejected with status {}",
                        resp.status_code
                    ))
                }
            }
            None => UpdateRefreshOutcome::Failed(anyhow!("UPDATE timed out")),
        }
    }

    async fn try_update_refresh(&mut self, dialog_id: &DialogId) -> UpdateRefreshOutcome {
        let headers = match self.build_refresh_headers(dialog_id, false) {
            Ok(headers) => headers,
            Err(e) => return UpdateRefreshOutcome::Failed(e),
        };

        let response = match self.send_update_refresh_request(dialog_id, headers).await {
            Ok(response) => response,
            Err(e) => return UpdateRefreshOutcome::Failed(e),
        };

        match self.handle_update_refresh_response(dialog_id, response, true) {
            UpdateRefreshOutcome::Retry => {
                let retry_headers = match self.build_refresh_headers(dialog_id, false) {
                    Ok(headers) => headers,
                    Err(e) => return UpdateRefreshOutcome::Failed(e),
                };
                let retry_response = match self
                    .send_update_refresh_request(dialog_id, retry_headers)
                    .await
                {
                    Ok(response) => response,
                    Err(e) => return UpdateRefreshOutcome::Failed(e),
                };
                self.handle_update_refresh_response(dialog_id, retry_response, false)
            }
            outcome => outcome,
        }
    }

    async fn send_reinvite_refresh_request(
        &mut self,
        dialog_id: &DialogId,
        headers: Vec<rsipstack::sip::Header>,
        body: Option<Vec<u8>>,
    ) -> Result<Option<rsipstack::sip::Response>> {
        if self.is_uac_dialog(dialog_id) {
            let Some(mut dialog) = self.server.dialog_layer.get_dialog(dialog_id) else {
                return Err(anyhow!("No callee dialog found for {}", dialog_id));
            };

            match &mut dialog {
                Dialog::Invite(invite_dialog) => invite_dialog
                    .reinvite(Some(headers), body)
                    .await
                    .map_err(|e| anyhow!("re-INVITE failed: {}", e)),
                _ => Err(anyhow!(
                    "Dialog {} is not a client INVITE dialog",
                    dialog_id
                )),
            }
        } else if let Some(dialog) = self.caller_dialog.as_ref() {
            dialog
                .reinvite(Some(headers), body)
                .await
                .map_err(|e| anyhow!("re-INVITE failed: {}", e))
        } else {
            // UAC mode: no inbound caller dialog for mid-dialog request.
            Ok(None)
        }
    }

    async fn try_reinvite_refresh(
        &mut self,
        dialog_id: &DialogId,
        body: Option<Vec<u8>>,
    ) -> Result<()> {
        let headers = self.build_refresh_headers(dialog_id, body.is_some())?;
        let response = self
            .send_reinvite_refresh_request(dialog_id, headers, body.clone())
            .await;

        match response {
            Ok(Some(resp))
                if resp.status_code.kind()
                    == rsipstack::sip::status_code::StatusCodeKind::Successful =>
            {
                self.complete_refresh_from_response(dialog_id, &resp)
            }
            Ok(Some(resp))
                if resp.status_code == StatusCode::SessionIntervalTooSmall
                    && self.apply_refresh_min_se(dialog_id, &resp.headers)? =>
            {
                let retry_headers = self.build_refresh_headers(dialog_id, body.is_some())?;
                match self
                    .send_reinvite_refresh_request(dialog_id, retry_headers, body)
                    .await
                {
                    Ok(Some(retry_resp))
                        if retry_resp.status_code.kind()
                            == rsipstack::sip::status_code::StatusCodeKind::Successful =>
                    {
                        self.complete_refresh_from_response(dialog_id, &retry_resp)
                    }
                    Ok(Some(retry_resp)) => {
                        self.fail_refresh_if_pending(dialog_id);
                        Err(anyhow!(
                            "re-INVITE rejected with status {}",
                            retry_resp.status_code
                        ))
                    }
                    Ok(None) => {
                        self.fail_refresh_if_pending(dialog_id);
                        Err(anyhow!("re-INVITE timed out"))
                    }
                    Err(e) => {
                        self.fail_refresh_if_pending(dialog_id);
                        Err(e)
                    }
                }
            }
            Ok(Some(resp)) => {
                self.fail_refresh_if_pending(dialog_id);
                Err(anyhow!(
                    "re-INVITE rejected with status {}",
                    resp.status_code
                ))
            }
            Ok(None) => {
                self.fail_refresh_if_pending(dialog_id);
                Err(anyhow!("re-INVITE timed out"))
            }
            Err(e) => {
                self.fail_refresh_if_pending(dialog_id);
                Err(e)
            }
        }
    }

    async fn send_dialog_session_refresh(
        &mut self,
        dialog_id: &DialogId,
        body: Option<Vec<u8>>,
    ) -> Result<()> {
        if self.should_try_update_refresh(dialog_id) {
            match self.try_update_refresh(dialog_id).await {
                UpdateRefreshOutcome::Refreshed => return Ok(()),
                UpdateRefreshOutcome::Retry => {
                    return Err(anyhow!(
                        "UPDATE refresh retry state should be resolved internally"
                    ));
                }
                UpdateRefreshOutcome::FallbackToReinvite => {}
                UpdateRefreshOutcome::Failed(e) => {
                    self.fail_refresh_if_pending(dialog_id);
                    return Err(e);
                }
            }
        }

        self.try_reinvite_refresh(dialog_id, body).await
    }

    async fn send_server_session_refresh(&mut self) -> Result<()> {
        let dialog_id = self.caller_dialog_id();
        let body = self.media.answer.clone().map(|sdp| sdp.into_bytes());
        self.send_dialog_session_refresh(&dialog_id, body).await
    }

    async fn send_callee_session_refresh(&mut self, dialog_id: &DialogId) -> Result<()> {
        let body = self.media.callee_offer.clone().map(|sdp| sdp.into_bytes());
        self.send_dialog_session_refresh(dialog_id, body).await
    }

    fn update_dialog_timer_from_headers(
        &mut self,
        dialog_id: &DialogId,
        headers: &rsipstack::sip::Headers,
    ) -> Result<()> {
        if let Some(timer) = self.timers.get_mut(dialog_id) {
            apply_session_timer_headers(timer, headers)?;
            if timer.active {
                timer.update_refresh();
            }

            self.schedule_timer(dialog_id.clone());
        }
        Ok(())
    }

    /// Append an event to the session's diagnostic trace timeline. `ts` is
    /// computed as milliseconds since the session started.
    pub fn record_trace(&mut self, event: crate::call_errors::TraceEvent) {
        let mut ev = event;
        ev.ts = self.context.start_time.elapsed().as_millis() as i64;
        self.meta.trace.push(ev);
    }

    /// Record the start of a media playback for the trace. The `track_id` is
    /// later passed to [`Self::record_play_end`] to emit a `Play` event with
    /// duration and interruption status.
    pub fn record_play_start(&mut self, track_id: impl Into<String>, source: impl Into<String>) {
        self.active_plays.insert(
            track_id.into(),
            crate::proxy::proxy_call::state::ActivePlay {
                source: source.into(),
                started_at: std::time::Instant::now(),
            },
        );
    }

    /// Record the end of a media playback: emits a `Play` trace event carrying
    /// the played duration and whether it was interrupted. Idempotent — a
    /// second call for the same `track_id` is a no-op.
    pub fn record_play_end(&mut self, track_id: &str, interrupted: bool) {
        let Some(play) = self.active_plays.remove(track_id) else {
            return;
        };
        let duration_ms = play.started_at.elapsed().as_millis() as i64;
        let message = format!(
            "Played {} · {} · {}",
            play.source,
            format_duration_ms(duration_ms),
            if interrupted {
                "interrupted"
            } else {
                "completed"
            }
        );
        self.record_trace(
            crate::call_errors::TraceEvent::new(crate::call_errors::TraceKind::Play, message)
                .duration(duration_ms)
                .interrupted(interrupted)
                .detail(serde_json::json!({ "source": play.source })),
        );
    }

    /// Record a leg lifecycle event into the CDR leg timeline (bounded —
    /// see [`LegTimeline::MAX_EVENTS`]).
    pub(crate) fn record_leg_event(
        &mut self,
        leg_id: &str,
        event_type: crate::callrecord::LegTimelineEventType,
        peer_leg_id: Option<String>,
        details: Option<serde_json::Value>,
    ) {
        self.meta
            .leg_timeline
            .add_event(leg_id.to_string(), event_type, peer_leg_id, details);
    }

    /// Mark the call as transferred away and stamp the timeline. Sticky —
    /// repeats (e.g. blind transfer then consult merge) append events but
    /// never reset the flag.
    pub(crate) fn mark_transferred_with(&mut self, details: Option<serde_json::Value>) {
        self.meta.transferred = true;
        self.record_leg_event(
            "caller",
            crate::callrecord::LegTimelineEventType::Transferred,
            None,
            details,
        );
    }

    pub fn record_snapshot(&self) -> CallSessionRecordSnapshot {
        // Merge agent + routing data into a JSON map so the reporter picks it up.
        // Agent info was written into session extensions by CcCallSessionHook
        // (as a HashMap<String, String>). Routing metadata comes from the
        // dialplan extensions (also HashMap<String, String>). Values are JSON
        // so structured entries (e.g. the `trace` array) persist cleanly.
        let mut extensions = self.context.dialplan.extensions.clone();
        let transferred_identity = self
            .extensions
            .read()
            .get::<crate::call::TransferredRecordIdentity>()
            .cloned();
        if let Some(identity) = transferred_identity.clone() {
            extensions.insert(identity);
        }
        // One node writes the `call_id` row: the session that minted the id
        // (`owns_statistics`, stamped at birth). The one exception inherits
        // the id — a REFER-Replaces successor — yet carries the record of the
        // transferred call once the replaced session is suppressed, so it
        // keeps writing. A split delivery mints a distinct CDR call ID even
        // though the dispatcher still owns its CC statistics.
        let split_delivery = self
            .extensions
            .read()
            .get::<crate::proxy::proxy_call::session_hooks::PeerDispatchSessionId>()
            .is_some();
        extensions.insert(crate::callrecord::CdrRowOwner(
            self.owns_statistics || transferred_identity.is_some() || split_delivery,
        ));
        // Per-leg media counters, captured once: they feed both the CDR
        // `media_quality` metadata and the answered-but-silent-leg detection
        // below. Empty when no bridge legs exist.
        let legs: Vec<_> = [
            ("A", LegId::from("caller")),
            ("B", self.resolve_transfer_leg()),
        ]
        .into_iter()
        .filter_map(|(side, id)| {
            let peer = self.media_leg(&id)?;
            Some(peer.quality_report(side))
        })
        .collect();
        // Relay reconciliation: packets received on one leg but never emitted
        // on the peer leg. Only meaningful on same-codec relays (mirrors the
        // bridge monitor's `relay_mode` guard — transcode paths run at
        // different packet rates). `relay_drop == 0` on both legs is the
        // per-call "nothing dropped inside the bridge" receipt.
        let mut legs = legs;
        if legs.len() == 2 {
            let same_codec = match (legs[0].codec.as_ref(), legs[1].codec.as_ref()) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            };
            if same_codec {
                let pick = |side: &str| {
                    legs.iter()
                        .find(|l| l.side == side)
                        .map(|l| (l.ingress_packets, l.egress_packets))
                        .unwrap_or((0, 0))
                };
                let (a_ing, a_eg) = pick("A");
                let (b_ing, b_eg) = pick("B");
                for leg in legs.iter_mut() {
                    leg.relay_drop = Some(if leg.side == "A" {
                        a_ing.saturating_sub(b_eg)
                    } else {
                        b_ing.saturating_sub(a_eg)
                    });
                }
            }
        }
        // Answered but a leg never delivered a single media packet — the
        // "silent leg" (browser ICE/DTLS never completed, one-way NAT/UDP
        // filtering, muted softphone, carrier answering without media).
        // Diagnostic only: never changes the hangup outcome; logged once and
        // annotated into the CDR (error chip + trace) so recordings without
        // audio are explainable. Skipped when a more specific error already
        // claimed the call (e.g. the RTP watchdog's `proxy.rtp_timeout`).
        // The callee side is only checked when a real remote callee leg
        // answered (`ever_connected_callee`): IVR/app playback legs never
        // receive remote RTP, so flagging them would be noise.
        let leg_silent = |side: &str| {
            legs.iter().any(|leg| {
                leg.side == side && leg.transport_rx_packets == 0 && leg.ingress_packets == 0
            })
        };
        let caller_silent = leg_silent("A");
        let callee_silent = self.meta.ever_connected_callee && leg_silent("B");
        let media_issue_legs = match (caller_silent, callee_silent) {
            (true, true) => Some("caller+callee"),
            (true, false) => Some("caller"),
            (false, true) => Some("callee"),
            (false, false) => None,
        };
        let media_issue = self.meta.answer_time.is_some()
            && self.meta.error_code.is_none()
            && media_issue_legs.is_some();
        if media_issue {
            let legs_str = media_issue_legs.unwrap_or_default();
            let callee_rx = legs
                .iter()
                .find(|leg| leg.side == "B")
                .map(|leg| leg.transport_rx_packets);
            warn!(
                session_id = %self.context.session_id,
                call_id = %self.context.session_id,
                legs = legs_str,
                caller_rx_packets = 0u64,
                callee_rx_packets = callee_rx.unwrap_or(0),
                "answered call ended with no media on leg(s); recording will have no audio from the affected side(s) (code=proxy.leg_media_incomplete)"
            );
        }
        // The effective error code: the detected leg-media issue applies only
        // when no more specific error already claimed the call.
        let effective_error_code = if media_issue {
            Some(&crate::proxy::proxy_call::error_catalog::LEG_MEDIA_INCOMPLETE)
        } else {
            self.meta.error_code
        };
        let metadata = {
            // Start with session extensions (CC agent info)
            let mut meta: std::collections::HashMap<String, serde_json::Value> = self
                .extensions
                .read()
                .get::<std::collections::HashMap<String, String>>()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|(k, v)| (k, serde_json::Value::String(v)))
                .collect();
            // Merge in dialplan extensions (routing metadata)
            if let Some(route_meta) = extensions
                .get::<std::collections::HashMap<String, String>>()
                .cloned()
            {
                for (k, v) in route_meta {
                    meta.entry(k)
                        .or_insert_with(|| serde_json::Value::String(v));
                }
            }
            if let Some(ref qn) = self.meta.queue_name {
                meta.insert(
                    "queue_name".to_string(),
                    serde_json::Value::String(qn.clone()),
                );
            }
            if let Some(info) = effective_error_code {
                meta.insert(
                    "error_code".to_string(),
                    serde_json::Value::String(info.code.to_string()),
                );
                if let Some(app) = info.code.split('.').next() {
                    meta.insert(
                        "error_app".to_string(),
                        serde_json::Value::String(app.to_string()),
                    );
                }
            }
            // Which leg(s) lacked media + a human-readable detail line. The
            // reporter's error enrichment prefers `error_detail` over the
            // catalog's generic message, so the UI chip names the side too;
            // `mediaIssueLegs` stays a flat string for queryability.
            if media_issue {
                if let Some(legs_str) = media_issue_legs {
                    meta.insert(
                        "mediaIssueLegs".to_string(),
                        serde_json::Value::String(legs_str.to_string()),
                    );
                }
                let detail = match media_issue_legs {
                    Some("caller+callee") => "no media from the caller and callee legs",
                    Some("callee") => "no media from the callee leg",
                    _ => "no media from the caller leg",
                };
                meta.insert(
                    "error_detail".to_string(),
                    serde_json::Value::String(detail.to_string()),
                );
            }
            if let Some(ref app) = self.meta.app_name {
                meta.insert(
                    "app_name".to_string(),
                    serde_json::Value::String(app.clone()),
                );
            }
            if let Some(ref ql) = self.meta.queue_label {
                meta.insert(
                    "queue_label".to_string(),
                    serde_json::Value::String(ql.clone()),
                );
            }
            if let Some(sg) = self.meta.skill_group_id.as_ref().filter(|s| !s.is_empty()) {
                meta.insert(
                    "skill_group_id".to_string(),
                    serde_json::Value::String(sg.clone()),
                );
            }
            if let Some(ref callee) = self.meta.connected_callee {
                meta.insert(
                    "connected_callee".to_string(),
                    serde_json::Value::String(callee.clone()),
                );
            }
            if let Some(side) = self.meta.rtp_timeout_side {
                let side_str = match side {
                    crate::call::domain::RtpTimeoutSide::Caller => "caller",
                    crate::call::domain::RtpTimeoutSide::Callee => "callee",
                };
                meta.insert(
                    "rtpTimeoutSide".to_string(),
                    serde_json::Value::String(side_str.to_string()),
                );
            }
            if let Some(leg) = self.meta.rtp_timeout_leg.clone() {
                meta.insert("rtpTimeoutLeg".to_string(), serde_json::Value::String(leg));
            }
            // Call trace: ordered timeline of transitions + media plays +
            // terminal outcome. Stored as a real JSON array under `trace`.
            let mut trace: Vec<crate::call_errors::TraceEvent> = self.meta.trace.clone();
            // One-shot media-issue event so the timeline explains the missing
            // audio next to the terminal outcome.
            if media_issue {
                let detail = serde_json::json!({ "legs": media_issue_legs });
                let mut ev = crate::call_errors::TraceEvent::new(
                    crate::call_errors::TraceKind::MediaIssue,
                    "No media received on leg(s) of an answered call (0 RTP packets)",
                )
                .severity(crate::call_errors::ErrSeverity::Warn)
                .code(crate::proxy::proxy_call::error_catalog::LEG_MEDIA_INCOMPLETE.code)
                .detail(detail);
                ev.ts = self.context.start_time.elapsed().as_millis() as i64;
                trace.push(ev);
            }
            // Terminal End event — carries the hangup initiator and any
            // standardized error code so "why did the call end" is visible.
            {
                let queue_ctx =
                    crate::proxy::proxy_call::call_meta::effective_queue_name(&self.meta)
                        .map(|q| format!(" (queue '{}')", q));
                let (severity, code, msg) = if let Some(info) = effective_error_code {
                    let base = format!("Call ended: {}", info.message);
                    (
                        info.severity,
                        Some(info.code.to_string()),
                        match &queue_ctx {
                            Some(ctx) => format!("{base}{ctx}"),
                            None => base,
                        },
                    )
                } else {
                    let reason = self
                        .meta
                        .hangup_reason
                        .as_ref()
                        .map(|r| r.to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    let base = format!("Call ended: {}", reason);
                    (
                        crate::call_errors::ErrSeverity::Info,
                        None,
                        match &queue_ctx {
                            Some(ctx) => format!("{base}{ctx}"),
                            None => base,
                        },
                    )
                };
                let end =
                    crate::call_errors::TraceEvent::new(crate::call_errors::TraceKind::End, msg)
                        .severity(severity);
                let end = match code {
                    Some(c) => end.code(&c),
                    None => end,
                };
                // The End event is pushed directly (not via record_trace), so
                // stamp its timestamp explicitly or it would render as "+0ms".
                let mut end = end;
                end.detail = self.meta.hangup_trace_detail.clone();
                end.ts = self.context.start_time.elapsed().as_millis() as i64;
                trace.push(end);
            }
            if !trace.is_empty() {
                if let Ok(arr) = serde_json::to_value(&trace) {
                    meta.insert("trace".to_string(), arr);
                }
            }
            // Effective dialplan parameters (media/RTP/WebRTC/recording
            // config) so the CDR explains which setup governed the call.
            // Complements the `dialplan` timeline entry seeded at session
            // construction.
            meta.insert(
                "dialplan".to_string(),
                self.context.dialplan.snapshot_json(),
            );
            // Transfer marker: lets consumers (CSAT suppression, reports)
            // spot transferred calls without parsing the leg timeline.
            if self.meta.transferred {
                meta.insert("transferred".to_string(), serde_json::Value::Bool(true));
            }
            // Who hung up + the normalized hangup reason, so the CC call-history
            // UI can display and filter by them. `hangup_by` goes through the
            // same FIRST-BYE leg-role normalization as the RWI `call_hangup`
            // and `cc_calls` surfaces — the raw `initiator()` mapping alone
            // mislabels an outbound customer hangup as "agent".
            match self.meta.hangup_reason.as_ref() {
                Some(reason) => {
                    meta.insert(
                        "hangup_reason".to_string(),
                        serde_json::Value::String(reason.to_string()),
                    );
                    let hangup_by = self
                        .session_hangup_by()
                        .unwrap_or_else(|| "unknown".to_string());
                    meta.insert(
                        "hangup_by".to_string(),
                        serde_json::Value::String(hangup_by),
                    );
                }
                None => {
                    meta.insert(
                        "hangup_reason".to_string(),
                        serde_json::Value::String("unknown".to_string()),
                    );
                    meta.insert(
                        "hangup_by".to_string(),
                        serde_json::Value::String("unknown".to_string()),
                    );
                }
            }
            if let Some(parent) = self.meta.consult_parent_session_id.as_ref() {
                meta.insert("consult_parent_session_id".into(), serde_json::json!(parent));
            }
            // Session user data (set via REST `PUT .../userdata` or the RWI
            // `call.set_userdata` command) rides into the CDR under a
            // namespaced `user_data` key so it cannot collide with the flat
            // system keys above. Safe to read here: the RwiCallRecordGuard
            // keeps gateway state alive until the record has been built.
            if let Some(ref gw) = self.server.rwi_gateway {
                let data = gw.read().get_user_data(&self.context.session_id);
                if !data.is_empty() {
                    meta.insert("user_data".to_string(), serde_json::Value::Object(data));
                }
            }
            meta
        };

        let media_quality = if legs.is_empty() {
            None
        } else {
            serde_json::to_value(&legs).ok()
        };

        CallSessionRecordSnapshot {
            ring_time: self.meta.ring_time,
            answer_time: self.meta.answer_time,
            last_error: self.meta.last_error.clone(),
            root_session_id: self
                .meta
                .consult_parent_session_id
                .clone()
                .or_else(|| self.meta.root_session_id.clone()),
            invite_final_status: self.meta.invite_final_status,
            hangup_reason: self.meta.hangup_reason.clone(),
            hangup_messages: self.recorded_hangup_messages(),
            original_caller: Some(self.context.original_caller.clone()),
            original_callee: Some(self.context.original_callee.clone()),
            routed_caller: self.meta.routed_caller.clone(),
            routed_callee: self.meta.routed_callee.clone(),
            connected_callee: self.meta.connected_callee.clone(),
            routed_contact: self.meta.routed_contact.clone(),
            routed_destination: self.meta.routed_destination.clone(),
            callee_peer: self.meta.callee_peer.clone(),
            last_queue_name: self.meta.queue_name.clone(),
            callee_call_ids: self.meta.callee_call_ids.iter().cloned().collect(),
            server_dialog_id: self.caller_dialog_id(),
            transferred: self.meta.transferred,
            leg_timeline: self.meta.leg_timeline.clone(),
            metadata,
            media_quality,
            recording_segments: self.completed_recording_segments.clone(),
            extensions,
        }
    }

    fn recorded_hangup_messages(&self) -> Vec<CallRecordHangupMessage> {
        self.meta
            .hangup_messages
            .iter()
            .map(CallRecordHangupMessage::from)
            .collect()
    }
}

impl SipSession {
    async fn register_caller_dialog_owner(&mut self) {
        if let Some(dialog) = &self.caller_dialog {
            self.register_dialog_owner(&dialog.id().call_id).await;
        }
    }

    /// Publish the same dialog identity used by local CTI lookup before sending INVITE.
    async fn register_dialog_owner(&mut self, call_id: &str) {
        if call_id == self.id.0.as_str() || self.dialog_registry_guards.contains_key(call_id) {
            return;
        }
        let node_id = self
            .server
            .cluster_self_addr
            .as_ref()
            .map(|address| address.to_string())
            .unwrap_or_else(|| "local".into());
        let alias =
            crate::call::runtime::SessionInfo::dialog_alias(call_id, self.id.to_string(), node_id);
        match crate::call::runtime::SessionGuard::register(
            self.server.session_registry.clone(),
            alias,
        )
        .await
        {
            Ok(guard) => {
                self.dialog_registry_guards
                    .insert(call_id.to_string(), guard);
            }
            Err(error) => {
                crate::db_report::report_db_write_failure_with_detail(
                    "cluster_sessions",
                    "upsert",
                    None,
                    &error,
                    Some(serde_json::json!({
                        "stage": "dialog_alias", "dialog_call_id": call_id,
                        "target_session_id": self.id.to_string(),
                    })),
                    crate::db_report::THROTTLE_COOLDOWN,
                );
            }
        }
    }

    /// Retire a dialog identity locally and on peers without removing the live session.
    async fn unregister_dialog_owner(&mut self, dialog_id: &rsipstack::dialog::DialogId) {
        self.server
            .active_call_registry
            .unregister_dialog_identity(dialog_id);
        if let Some(guard) = self.dialog_registry_guards.remove(&dialog_id.call_id) {
            if let Err(error) = guard.release().await {
                warn!(session_id = %self.id, call_id = %dialog_id.call_id, %error,
                    "Dialog owner removal failed; stale alias awaits registry expiry");
            }
        }
    }

    /// Register this session in the cluster-wide session registry (which node
    /// owns this call). Called once after the local handle registration; the
    /// RAII [`SessionGuard`] unregisters on drop. Failure is non-fatal — the
    /// registry is a routing aid, not a call-state store.
    pub async fn register_in_session_registry(&mut self) {
        if self.session_registry_guard.is_some() {
            return;
        }
        let claimed = self.context.dialplan.extensions
            .get::<Arc<crate::proxy::call::TrunkPrimaryRegistration>>()
            .filter(|registration| registration.call_id == self.id.0)
            .and_then(|registration| registration.owner.lock().take());
        if let Some((_local, guard)) = claimed {
            self.session_registry_guard = Some(guard);
            self.register_caller_dialog_owner().await;
            return;
        }
        let node_id = self
            .server
            .cluster_self_addr
            .as_ref()
            .map(|a| a.to_string())
            .unwrap_or_else(|| "local".to_string());
        let info = crate::call::runtime::SessionInfo {
            call_id: self.id.to_string(),
            node_id,
            caller: self.context.original_caller.clone(),
            callee: self.context.original_callee.clone(),
            direction: self.context.dialplan.direction.to_string(),
            target_session_id: None,
            started_at: chrono::Utc::now(),
        };
        // A missing registry row silently breaks every cross-node operation
        // for this call (owner-routed userdata, hangup forwarding, …) — the
        // session keeps running but peers can no longer locate it.  Retry a
        // couple of times before degrading: transient DB hiccups must not
        // permanently orphan the call's owner record.
        const RETRY_DELAYS_MS: [u64; 2] = [200, 500];
        let mut result: Result<
            crate::call::runtime::SessionGuard,
            crate::call::runtime::RegistryError,
        > = Err(crate::call::runtime::RegistryError::Unavailable(
            "unreached".to_string(),
        ));
        for attempt in 0..=RETRY_DELAYS_MS.len() {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt - 1])).await;
                info!(
                    session_id = %self.id,
                    attempt = attempt,
                    "retrying session registry registration"
                );
            }
            result = crate::call::runtime::SessionGuard::register(
                self.server.session_registry.clone(),
                info.clone(),
            )
            .await;
            if result.is_ok() {
                break;
            }
        }
        match result {
            Ok(guard) => {
                self.session_registry_guard = Some(guard);
                self.register_caller_dialog_owner().await;
            }
            Err(e) => {
                crate::db_report::report_db_write_failure(
                    "cluster_sessions",
                    "insert",
                    Some(self.id.0.as_str()),
                    &e,
                );
                self.record_trace(
                    crate::call_errors::TraceEvent::new(
                        crate::call_errors::TraceKind::Error,
                        "Session registry registration failed (cluster routing degraded)",
                    )
                    .severity(crate::call_errors::ErrSeverity::Error)
                    .detail(serde_json::json!({ "error": e.to_string() })),
                );
            }
        }
    }

    pub async fn execute_command(
        &mut self,
        mut command: CallCommand,
        callee_state_rx: Option<&mut mpsc::UnboundedReceiver<DialogState>>,
    ) -> CommandResult {
        let completion = match &mut command {
            CallCommand::BlindTransferCustomer { completion, .. } => completion.take(),
            _ => None,
        };
        // A caller that timed out before dispatch must not trigger a late handoff.
        if completion.as_ref().is_some_and(|sender| sender.is_closed()) {
            return CommandResult::failure("Transfer request cancelled");
        }
        let result = self.execute_command_inner(command, callee_state_rx).await;
        if let Some(completion) = completion {
            let _ = completion.send(result.clone());
        }
        result
    }

    async fn execute_command_inner(
        &mut self,
        mut command: CallCommand,
        callee_state_rx: Option<&mut mpsc::UnboundedReceiver<DialogState>>,
    ) -> CommandResult {
        let application_source = matches!(&command, CallCommand::FromApplication { .. });
        if let CallCommand::FromApplication { command: inner } = command {
            command = *inner;
        }
        if let CallCommand::QueueRecoveryDial { request_id, app_execution_id, deadline, command: inner } = command {
            return self
                .execute_queue_recovery_dial(request_id, app_execution_id, deadline, *inner)
                .await;
        }
        let capability_check = self.check_capability(&command);

        match capability_check {
            MediaCapabilityCheck::Denied { reason } => {
                warn!(session_id = %self.id, reason = %reason, "Media capability denied");
                return CommandResult::failure_with_kind(
                    format!("media capability denied: {reason}"),
                    CommandFailureKind::MediaDenied,
                );
            }
            MediaCapabilityCheck::Degraded { reason } => {
                warn!(session_id = %self.id, reason = %reason, "Executing in degraded mode");
            }
            MediaCapabilityCheck::Allowed => {}
        }

        // Outbound agent app hand-off (`app_media_leg` set): the successor app
        // addresses the self-service party as the "caller" leg, but on an
        // agent-dialed call that party is the customer on the "callee" leg.
        // Redirect the app's caller-scoped leg targets to the customer before
        // the standard callee resolution below.
        let application_leg = application_source
            .then(|| self.app_media_leg.read().clone())
            .flatten();
        if let Some(customer_leg) = application_leg {
            let remap = |id: &mut LegId| {
                if id.as_str() == "caller" {
                    *id = customer_leg.clone();
                }
            };
            match &mut command {
                CallCommand::Answer { leg_id }
                | CallCommand::Reject { leg_id, .. }
                | CallCommand::Ring { leg_id, .. }
                | CallCommand::Unbridge { leg_id }
                | CallCommand::Transfer { leg_id, .. }
                | CallCommand::TransferWithCompletion { leg_id, .. }
                | CallCommand::TransferAwaitResult { leg_id, .. }
                | CallCommand::Hold { leg_id, .. }
                | CallCommand::Unhold { leg_id }
                | CallCommand::JoinMixerLeg { leg_id, .. } => remap(leg_id),
                CallCommand::Bridge { leg_a, leg_b, .. } => {
                    remap(leg_a);
                    remap(leg_b);
                }
                CallCommand::Play { leg_id, .. } | CallCommand::StopPlayback { leg_id } => {
                    if let Some(id) = leg_id {
                        remap(id);
                    } else {
                        *leg_id = Some(customer_leg.clone());
                    }
                }
                _ => {}
            }
        }

        match &mut command {
            CallCommand::Bridge { leg_a, leg_b, .. } => {
                if leg_a.as_str() == "callee" {
                    *leg_a = self.resolve_transfer_leg();
                }
                if leg_b.as_str() == "callee" {
                    *leg_b = self.resolve_transfer_leg();
                }
            }
            CallCommand::Play {
                leg_id: Some(id), ..
            }
            | CallCommand::StopPlayback { leg_id: Some(id) }
            | CallCommand::Hold { leg_id: id, .. }
            | CallCommand::Unhold { leg_id: id }
            | CallCommand::JoinMixerLeg { leg_id: id, .. } => {
                if id.as_str() == "callee" {
                    *id = self.resolve_transfer_leg();
                }
            }
            CallCommand::LegRemove { leg_id, .. } => {
                // After bridging A to C, an explicit removal of the retained
                // B leg must not resolve to the newly selected C leg.
                if leg_id.as_str() == "callee" && !self.legs.contains_key(leg_id) {
                    *leg_id = self.resolve_transfer_leg();
                }
            }
            _ => {}
        }

        self.process_command(command, callee_state_rx).await
    }

    async fn execute_queue_recovery_dial(
        &mut self,
        request_id: String,
        app_execution_id: u64,
        deadline: tokio::time::Instant,
        command: CallCommand,
    ) -> CommandResult {
        let capability_check = self.check_capability(&command);
        let CallCommand::LegAdd {
            target,
            leg_id: Some(leg_id),
            headers,
            source_leg,
            purpose: Some(crate::call::domain::LegPurpose::Agent),
        } = command
        else {
            return CommandResult::failure("invalid_recovery_command");
        };
        let rejection = if tokio::time::Instant::now() >= deadline {
            Some("request_expired")
        } else {
            self.queue_recovery_guard(Some(app_execution_id))
                .await
                .err()
        };
        let result = if let Some(reason) = rejection {
            CommandResult::failure(reason)
        } else if let MediaCapabilityCheck::Denied { reason } = capability_check {
            CommandResult::failure_with_kind(
                format!("media capability denied: {reason}"),
                CommandFailureKind::MediaDenied,
            )
        } else {
            let headers = headers
                .into_iter()
                .map(|(name, value)| rsipstack::sip::headers::make_header(&name, value))
                .collect();
            let source_leg = source_leg.map(|id| {
                if id.as_str() == "callee" {
                    self.resolve_transfer_leg()
                } else {
                    id
                }
            });
            // Bound locator, route and media waits too; an accepted queue command
            // is not permission to originate after its diagnostic request expires.
            let provisional_leg = self.legs.get(&leg_id).is_none();
            let outcome = tokio::time::timeout_at(
                deadline,
                self.add_leg_body(
                    target,
                    Some(leg_id.clone()),
                    headers,
                    source_leg,
                    Some(crate::call::domain::LegPurpose::Agent),
                    None,
                    Some(deadline),
                ),
            )
            .await;
            match outcome {
                Ok(Ok(id)) => CommandResult::success_with_leg(id),
                failed => {
                    // Removing the provisional leg also stops media and aborts
                    // its INVITE task before the queue can release the reservation.
                    if provisional_leg && self.legs.remove(&leg_id).is_some() {
                        self.record_leg_event(
                            &leg_id.0,
                            crate::callrecord::LegTimelineEventType::Removed,
                            None,
                            Some(serde_json::json!({ "reason": "recovery_dial_canceled" })),
                        );
                    }
                    match failed {
                        Ok(Err(error)) => CommandResult::failure(error.to_string()),
                        Err(_) => CommandResult::failure("request_expired"),
                        Ok(Ok(_)) => unreachable!(),
                    }
                }
            }
        };
        if !result.success {
            let reason = result.message.as_deref().unwrap_or("recovery_dial_failed");
            warn!(session_id = %self.id, %request_id, %leg_id, app_execution_id, reason,
                leg = "agent", direction = "outbound", "Queue: guarded recovery dial rejected before SIP origination");
            self.app_event_bridge.send_app_event(crate::call::app::ControllerEvent::Custom(
                "queue_recovery_dial_failed".into(),
                serde_json::json!({"request_id": request_id, "leg_id": leg_id.0, "reason": reason}),
            ));
        }
        result
    }

    async fn accept_leg_answer(peer: &crate::media::leg::Leg, sdp: &str) -> Result<()> {
        match peer.pc().signaling_state() {
            rustrtc::SignalingState::HaveLocalOffer => {
                peer.apply_sdp(sdp, rustrtc::SdpType::Answer).await?;
            }
            // The dial task applies the final answer before publishing
            // LegConnected so an immediate re-INVITE sees Stable state.
            rustrtc::SignalingState::Stable => {}
            state => return Err(anyhow!("Cannot apply leg SDP in signaling state {state:?}")),
        }
        peer.accept();
        Ok(())
    }

    pub(super) fn mark_leg_connected_if_not_held(&mut self, leg_id: &LegId) {
        // An in-dialog hold may be processed after ACK but before the queued
        // LegConnected command; the older connect event must not undo it.
        if !self
            .legs
            .get(leg_id)
            .is_some_and(|leg| leg.state == LegState::Hold)
        {
            self.update_leg_state(leg_id, LegState::Connected);
        }
    }

    fn check_capability(&self, command: &CallCommand) -> MediaCapabilityCheck {
        crate::call::runtime::check_media_capability(&self.media_profile, command)
    }

    async fn process_start_app_command(
        &mut self,
        app_name: String,
        params: Option<serde_json::Value>,
        auto_answer: bool,
        route_context: Option<crate::call::app::AppRouteContext>,
    ) -> CommandResult {
        // A new app replaces any active realtime bridge (one media-driving app per session).
        self.teardown_realtime_bridge("app replaced");
        // Command-path queue start: RWI `app.start` / outbound `on_answer: enqueue`
        // carry the queue target in params instead of a dialplan-resolved plan.
        if app_name == "queue"
            && params
                .as_ref()
                .is_some_and(|value| value.get("queue").is_some())
        {
            return match self.start_queue_app_from_params(params.as_ref()).await {
                Ok(()) => {
                    self.sync_rtp_timeout_pause();
                    CommandResult::success()
                }
                Err(error) => CommandResult::failure(error.to_string()),
            };
        }
        let result = if let Some(context) = route_context {
            self.app_runtime
                .start_app_with_route_context(&app_name, params, auto_answer, context)
                .await
        } else {
            self.app_runtime
                .start_app(&app_name, params, auto_answer)
                .await
        };
        match result {
            Ok(()) => {
                self.bind_suspended_ivr_exec_to_current_app().await;
                self.sync_rtp_timeout_pause();
                CommandResult::success()
            }
            Err(error) => {
                let reason = error.to_string();
                self.fail_ivr_exec_start(reason.clone()).await;
                CommandResult::failure(reason)
            }
        }
    }

    fn queue_live_agent_legs(&self) -> usize {
        self.legs.iter().filter(|(id, leg)| {
            if id.as_str() == "caller" || leg.state == LegState::Ended {
                return false;
            }
            // Session construction reserves a blank callee slot for media wiring.
            // It is not a dial; every other initializing or attached leg blocks recovery.
            !(id.as_str() == "callee" && leg.state == LegState::Initializing
                && leg.endpoint.is_none() && leg.agent_id.is_none() && leg.purpose.is_none()
                && self.legs.get_dialog(id).is_none())
        }).count()
    }

    async fn queue_recovery_guard(&self, expected_generation: Option<u64>) -> Result<u64, &'static str> {
        if self.app_runtime.current_app().as_deref() != Some("queue") {
            return Err("not_queue");
        }
        if self.meta.transfer_in_progress {
            return Err("transfer_in_progress");
        }
        if !self.legs.get(&LegId::from("caller"))
            .is_some_and(|leg| matches!(leg.state, LegState::Connected | LegState::Hold)) {
            return Err("caller_not_connected");
        }
        if self.queue_live_agent_legs() > 0 {
            return Err("active_agent_leg");
        }
        let generation = self.app_runtime.current_app_invocation().await
            .ok_or("queue_generation_unavailable")?.app_execution_id;
        if expected_generation.is_some_and(|expected| expected != generation) {
            return Err("queue_generation_changed");
        }
        Ok(generation)
    }

    async fn process_command(
        &mut self,
        command: CallCommand,
        mut callee_state_rx: Option<&mut mpsc::UnboundedReceiver<DialogState>>,
    ) -> CommandResult {
        match command {
            CallCommand::Answer { leg_id } => {
                if leg_id.0 == "caller" {
                    let answer_sdp = if self.app_runtime.is_running() {
                        self.prepare_app_caller_media_bridge().await
                    } else {
                        None
                    };
                    match self.accept_call(None, answer_sdp).await {
                        Ok(()) => {
                            self.update_leg_state(&leg_id, LegState::Connected);
                            self.update_media_path().await;
                            CommandResult::success()
                        }
                        Err(e) => CommandResult::failure(e.to_string()),
                    }
                } else if self.update_leg_state(&leg_id, LegState::Connected) {
                    CommandResult::success()
                } else {
                    CommandResult::failure(format!("Leg not found: {}", leg_id))
                }
            }

            CallCommand::Hangup(cmd) => self.handle_hangup(&cmd).await,

            CallCommand::Bridge {
                leg_a,
                leg_b,
                mode: _,
            } => {
                // Selecting a pair must preserve negotiated hold; the owning
                // transfer or queue flow requests unhold explicitly.
                if self.setup_bridge(leg_a.clone(), leg_b.clone()).await {
                    // The IVR already answered the SIP caller for prompts.
                    // Only selection of a connected queue agent completes consultation setup.
                    if leg_a.as_str() == "caller"
                        && self.meta.queue_name.is_some()
                        && let Some(origin) = self.routed_consultation_origin.as_ref()
                        && !origin.connected
                        && self.legs.get(&leg_b).is_some_and(|leg| {
                            leg.agent_id.as_ref().is_some_and(|agent| agent != &origin.agent_id)
                                && matches!(leg.state, LegState::Connected | LegState::Hold)
                        })
                    {
                        self.emit_consultation_origin(
                            &origin.agent_id,
                            &origin.root_session_id,
                            "connected",
                            None,
                            None,
                        );
                        if let Some(origin) = self.routed_consultation_origin.as_mut() {
                            origin.connected = true;
                        }
                    }
                    CommandResult::success()
                } else {
                    CommandResult::failure("Cannot bridge: one or both legs not found")
                }
            }

            CallCommand::Unbridge { .. } => {
                // An explicit unbridge wins over any pending playback restore.
                if let Some(mb) = self.bridge_mut() {
                    mb.clear_detached_for_playback();
                }
                self.clear_bridge().await;
                CommandResult::success()
            }

            CallCommand::MarkTransferred => {
                if !self.meta.transferred {
                    info!(session_id = %self.id,
                        "Call marked as transferred (post-call survey suppressed)"
                    );
                }
                self.mark_transferred_with(None);
                CommandResult::success()
            }

            CallCommand::HangupAgentLeg => {
                // Resolve the original queue/direct agent, excluding added dial targets.
                let agent = self.resolve_transfer_leg();
                if !self
                    .legs
                    .get(&agent)
                    .is_some_and(|leg| matches!(leg.state, LegState::Connected | LegState::Hold))
                {
                    return CommandResult::success();
                }
                let mut ctx = self.session_hook_ctx();
                if let Err(error) = self.handle_remove_leg(agent, None).await {
                    return CommandResult::failure(error.to_string());
                }
                self.mark_transferred_with(None);
                ctx.transferred = true;
                for hook in self.server.session_hooks.iter() {
                    hook.on_agent_disconnected(&ctx, &*self.app_runtime).await;
                }
                CommandResult::success()
            }

            CallCommand::ResumeMedia => {
                // `self.bridge.legs` can be empty for bridges established via
                // direct media-pair selection, so recover the pair from the
                // MediaBridge — but ONLY when playback itself tore down an
                // active route (`detached_for_playback`): an explicit `Unbridge`
                // must stay unbridged.
                if self.bridge.legs.is_empty() && self.media.bridge.is_some() {
                    let (recoverable, pair): (bool, Vec<LegId>) = {
                        let mb = self.media.bridge.as_ref().unwrap();
                        let pair: Vec<LegId> = [mb.leg(LegSide::A), mb.leg(LegSide::B)]
                            .into_iter()
                            .flatten()
                            .map(|leg| leg.id().clone())
                            .collect();
                        (mb.detached_for_playback() && pair.len() == 2, pair)
                    };
                    if recoverable {
                        info!(
                            session_id = %self.id,
                            leg_a = %pair[0], leg_b = %pair[1],
                            "ResumeMedia: logical bridge pair missing — recovered from media bridge selection"
                        );
                        self.bridge = BridgeConfig::bridge(pair[0].clone(), pair[1].clone());
                    }
                }
                // Diagnosability: a restore that cannot re-bridge leaves the
                // call deaf until hangup. Surface it instead of failing
                // silently.
                let requested = self.bridge.legs.clone();
                let bridgeable = requested.len() == 2
                    && requested.iter().all(|id| {
                        self.legs.get(id).is_some_and(|leg| {
                            !matches!(leg.state, LegState::Ending | LegState::Ended)
                        })
                    });
                if !bridgeable && !requested.is_empty() && self.media.bridge.is_some() {
                    warn!(
                        session_id = %self.id,
                        requested = ?requested,
                        "ResumeMedia cannot restore the media route: no bridgeable leg pair configured (call stays unbridged)"
                    );
                }
                self.update_media_path().await;
                CommandResult::success()
            }

            CallCommand::RelayArmFailure => {
                // One-shot: the bridge latch is sticky and duplicate monitors
                // may each deliver the command — the first handling forces
                // transcode mode permanently, repeats are no-ops.
                if self.meta.relay_arm_failure_handled {
                    debug!(session_id = %self.id, "relay arm failure already handled; ignoring duplicate");
                    return CommandResult::success();
                }
                self.meta.relay_arm_failure_handled = true;
                info!(session_id = %self.id, "fast-path relay arming failed — falling back to transcoding");
                Self::ok_or_failure(self.handle_relay_arm_failure().await)
            }

            CallCommand::Hold { leg_id, music } => {
                Self::ok_or_failure(self.handle_hold(leg_id, music).await)
            }

            CallCommand::Unhold { leg_id } => Self::ok_or_failure(self.handle_unhold(leg_id).await),

            CallCommand::StartApp {
                app_name,
                params,
                auto_answer,
            } => {
                self.process_start_app_command(app_name, params, auto_answer, None)
                    .await
            }

            CallCommand::StartAppWithRouteContext {
                app_name,
                params,
                auto_answer,
                route_context,
            } => {
                self.process_start_app_command(app_name, params, auto_answer, Some(route_context))
                    .await
            }

            CallCommand::StopApp { reason } => {
                self.teardown_realtime_bridge("app stopped");
                match self.app_runtime.stop_app(reason).await {
                    Ok(()) => {
                        self.sync_rtp_timeout_pause();
                        CommandResult::success()
                    }
                    Err(e) => CommandResult::failure(e.to_string()),
                }
            }

            CallCommand::RealtimeStart { params } => {
                Self::ok_or_failure(self.handle_realtime_start(params).await)
            }

            CallCommand::RealtimeStop { reason } => {
                Self::ok_or_failure(self.handle_realtime_stop(reason).await)
            }

            CallCommand::QueueDispatchDiagnostic { mut request } => {
                let rejection = if request.expired() {
                    Some("request_expired")
                } else if self.app_runtime.current_app().as_deref() != Some("queue") {
                    Some("not_queue")
                } else if request.recover {
                    match self.queue_recovery_guard(None).await {
                        Ok(generation) => {
                            request.expected_app_execution_id = Some(generation);
                            None
                        }
                        Err(reason) => Some(reason),
                    }
                } else {
                    request.expected_app_execution_id = self.app_runtime.current_app_invocation().await
                        .map(|invocation| invocation.app_execution_id);
                    None
                };
                if let Some(reason) = rejection {
                    info!(session_id = %self.id, request_id = %request.request_id,
                        recover = request.recover, reason,
                        "Queue: live session diagnostic guard rejected request");
                    request.respond(Err(reason.into()));
                } else {
                    // These are owner-loop observations at this timestamp, not
                    // proof that a subsequently queued dial has reached SIP.
                    request.live_agent_legs = Some(self.queue_live_agent_legs());
                    request.live_transfer_in_progress = Some(self.meta.transfer_in_progress);
                    request.live_caller_connected = Some(self.legs.get(&LegId::from("caller"))
                        .is_some_and(|leg| matches!(leg.state, LegState::Connected | LegState::Hold)));
                    request.live_session_observed_at_ms = Some(chrono::Utc::now().timestamp_millis());
                    if !self.app_event_bridge.send_app_event(
                        crate::call::app::ControllerEvent::QueueDiagnostic(request.clone()),
                    ) {
                        request.respond(Err("queue_actor_unavailable".into()));
                    }
                }
                CommandResult::success()
            }

            CallCommand::InjectAppEvent { event } => {
                let event_value = serde_json::to_value(&event).unwrap_or(serde_json::Value::Null);
                match self.app_runtime.inject_event(event_value) {
                    Ok(()) => CommandResult::success(),
                    Err(e) => CommandResult::failure(e.to_string()),
                }
            }

            CallCommand::Play {
                leg_id,
                source,
                options,
            } => {
                let plays_to_caller = leg_id
                    .as_ref()
                    .is_none_or(|leg| leg == &LegId::from("caller") || leg == &LegId::from("both"));
                let caller_dialog_ready = self
                    .caller_dialog
                    .as_ref()
                    .is_some_and(|d| d.state().is_confirmed() || d.state().waiting_ack());
                if plays_to_caller
                    && self.app_runtime.current_app().as_deref() == Some("queue")
                    && (!caller_dialog_ready || self.media_leg(&LegId::from("caller")).is_none())
                {
                    self.prepare_queue_playback_media().await;
                    let caller_dialog_ready = self
                        .caller_dialog
                        .as_ref()
                        .is_some_and(|d| d.state().is_confirmed() || d.state().waiting_ack());
                    if !caller_dialog_ready || self.media_leg(&LegId::from("caller")).is_none() {
                        return CommandResult::failure(
                            "Queue playback could not establish caller media".to_string(),
                        );
                    }
                    self.update_leg_state(&LegId::from("caller"), LegState::Connected);
                    self.update_media_path().await;
                }
                let play_result = self.handle_play(leg_id, source, options).await;
                if play_result.is_err() {
                    // B2BUA: a failed play must notify the app — the IVR/
                    // queue flow awaits AudioComplete to advance (timeout,
                    // next prompt, DTMF collection). Without this the app
                    // hangs forever on media-less sessions and the call
                    // never terminates (no CDR).
                    let error = play_result.as_ref().err().unwrap();
                    warn!(
                        session_id = %self.id,
                        error = %error,
                        "media.play failed; dispatching synthetic AudioComplete to unblock the app"
                    );
                    self.app_event_bridge.send_app_event(
                        crate::call::app::ControllerEvent::AudioComplete {
                            track_id: uuid::Uuid::new_v4().to_string(),
                            // interrupted=true is DROPPED by the app event
                            // loop (it skips on_audio_complete for interrupted
                            // events). Use false so the app processes the
                            // completion normally and advances its flow
                            // (IVR: PlayingGreeting → WaitingDtmf → timeout).
                            interrupted: false,
                        },
                    );
                }
                Self::ok_or_failure(play_result)
            }

            CallCommand::StopPlayback { leg_id } => {
                Self::ok_or_failure(self.handle_stop_playback(leg_id).await)
            }

            CallCommand::StartRecording { config } => {
                let result = async {
                    // Capture is attached when the caller peer is built,
                    // so recording can be activated on demand at any
                    // stage (IVR node, agent connect, API command) regardless
                    // of the routing-time recording policy.
                    let segment_type = config
                        .segment_type
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "segment".to_string());
                    let segment_id = config
                        .segment_id
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()[..8].to_string());
                    let label = self.recording_label(config.label.as_deref(), &segment_type);
                    // Every start is a new segment in the logical call; the
                    // auto-generated name additionally bumps past any file
                    // collision left by segments of other legs (transfers).
                    self.recording_seq = self.recording_seq.saturating_add(1);
                    let mut seq = self.recording_seq;
                    let path = if config.path.trim().is_empty() {
                        let mut file_session_id = self.root_session_id_str();
                        if self.context.dialplan.extensions
                            .get::<crate::proxy::call::TrunkReentryCorrelation>()
                            .is_some()
                        {
                            file_session_id.push('_');
                            file_session_id.push_str(&self.context.session_id);
                        }
                        // Separate nodes cannot detect each other's files; supplied
                        // recording identities must also distinguish their artifacts.
                        if let Some(id) =
                            config.unique_id.as_ref().filter(|id| !id.trim().is_empty())
                        {
                            file_session_id.push('_');
                            file_session_id.push_str(id);
                        }
                        let (resolved_seq, resolved_path) = crate::callrecord::segmented_wav_path(
                            &self.recording_root_dir(),
                            &file_session_id,
                            seq,
                            &label,
                        );
                        seq = resolved_seq;
                        self.recording_seq = resolved_seq;
                        resolved_path.to_string_lossy().into_owned()
                    } else {
                        config.path.clone()
                    };
                    if let Some(parent) = std::path::Path::new(&path).parent() {
                        let _ = tokio::fs::create_dir_all(parent).await;
                    }
                    let notify_app = config.notify_app.unwrap_or(true);
                    // The recorder is single-tenant: an app-driven recording
                    // (`notify_app = true` — the flow's deliverable) must
                    // supersede the auto full-call recorder, or it would fail
                    // with `recording_already_active` and the message would
                    // be lost. Stop the auto segment (compliance keeps its
                    // portion) before starting the app's recording.
                    if notify_app
                        && self.active_recording.as_ref().is_some_and(|r| {
                            !r.notify_app && r.source == crate::callrecord::RecordingSource::Full
                        })
                    {
                        info!(
                            session_id = %self.id,
                            "App recording supersedes the auto full-call recorder"
                        );
                        let _ = self.stop_and_publish_recording().await;
                    }
                    // Honor a caller-minted id (RWI `record.start` replies with
                    // it immediately) or mint one here for the auto paths.
                    let unique_id = config
                        .unique_id
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                    let profile = self
                        .media_leg(&LegId::from("caller"))
                        .and_then(|peer| peer.negotiated())
                        .ok_or_else(|| anyhow!("No caller media profile for recording"))?;
                    let option = self.recorder_option(path.clone());
                    self.media
                        .recording
                        .start_recording(
                            profile,
                            option,
                            config.channels.unwrap_or(2),
                            config.mono_caller_only.unwrap_or(false),
                            config
                                .max_duration_secs
                                .map(|seconds| Duration::from_secs(seconds as u64)),
                        )
                        .await?;
                    self.active_recording = Some(crate::callrecord::ActiveRecording {
                        path,
                        segment_type: segment_type.clone(),
                        source: crate::callrecord::RecordingSource::classify(&segment_type),
                        segment_id,
                        seq,
                        label,
                        started_at: chrono::Utc::now(),
                        notify_app,
                        unique_id: unique_id.clone(),
                        discard: config.discard.unwrap_or(false),
                        metadata: self.extensions.read()
                            .get::<std::collections::HashMap<String, String>>()
                            .cloned().unwrap_or_default(),
                    });
                    if config.beep {
                        self.handle_play(
                            None,
                            crate::call::domain::MediaSource::file("beep.wav"),
                            None,
                        )
                        .await?;
                    }
                    Ok(unique_id)
                }
                .await;
                let result: anyhow::Result<String> = result;
                match result {
                    Ok(unique_id) => {
                        if let Some(active) = self.active_recording.as_ref() {
                            self.record_trace(
                                crate::call_errors::TraceEvent::new(
                                    crate::call_errors::TraceKind::Recording,
                                    format!("Recording started ({})", active.segment_type),
                                )
                                .severity(crate::call_errors::ErrSeverity::Info)
                                .code(crate::callrecord::recording_upload::recording_trace_codes::STARTED)
                                .detail(serde_json::json!({
                                    "backend": "file",
                                    "path": active.path,
                                    "segment_type": active.segment_type,
                                    "unique_id": active.unique_id,
                                })),
                            );
                        }
                        CommandResult {
                            success: true,
                            message: None,
                            affected_leg: None,
                            data: Some(serde_json::json!({ "unique_id": unique_id })),
                            failure_kind: None,
                        }
                    }
                    Err(e) => {
                        self.record_trace(
                            crate::call_errors::TraceEvent::new(
                                crate::call_errors::TraceKind::Error,
                                format!("Recording failed to start: {e}"),
                            )
                            .severity(crate::call_errors::ErrSeverity::Warn)
                            .code(crate::callrecord::recording_upload::recording_trace_codes::START_FAILED)
                            .detail(serde_json::json!({ "error": e.to_string() })),
                        );
                        CommandResult::failure(e.to_string())
                    }
                }
            }

            CallCommand::StopRecording => match self.stop_and_publish_recording().await {
                Ok(_) => CommandResult::success(),
                Err(error) => CommandResult::failure(error.to_string()),
            },

            CallCommand::StopRecordingSegment { label } => {
                // Ownership check runs HERE, inside the session loop — the
                // sender (CC hook, inline in `on_agent_disconnected`) cannot
                // probe first without deadlocking against this very loop.
                // Only the agent segment we started ourselves
                // (`segment_type = "agent"`, label = agent id) is stopped; a
                // foreign recorder that happens to be active (policy
                // full-call recording, manual RWI record, survey segment)
                // is never touched. The core hangup finalize remains the
                // backstop when this hook never fires.
                let ours = self
                    .active_recording
                    .as_ref()
                    .is_some_and(|active| active.segment_type == "agent" && active.label == label);
                if !ours {
                    debug!(session_id = %self.id, %label,
                        "StopRecordingSegment: active recorder is not our agent segment — leaving it alone");
                    return CommandResult::success();
                }
                match self.stop_and_publish_recording().await {
                    Ok(_) => CommandResult::success(),
                    Err(error) => CommandResult::failure(error.to_string()),
                }
            }

            CallCommand::StopPeerRecordingSegment { label, unique_id } => {
                let Some(dialog) = self.caller_dialog.clone() else {
                    return CommandResult::failure("No upstream dialog for recording stop");
                };
                let cancel = self.cancel_token.clone();
                let session_id = self.context.session_id.clone();
                let root_session_id = self.root_session_id_str();
                // Trace failures back into this session's CDR timeline: the
                // loop is not serviceable from the spawned task, so route the
                // event through the command channel instead.
                let cmd_tx = self.cmd_tx.clone();
                // SIP response processing needs this loop; never await the peer here.
                crate::utils::spawn(async move {
                    tokio::select! {
                        _ = cancel.cancelled() => {}
                        result = Self::request_recording_segment_stop(&dialog, &label, &unique_id) => {
                            if let Err(error) = result {
                                warn!(%session_id, %root_session_id, leg_id = "caller", direction = "upstream", %unique_id, %error,
                                    "Upstream recording segment stop failed");
                                if let Some(tx) = cmd_tx {
                                    let _ = tx.try_send(CallCommand::Trace {
                                        event: crate::call_errors::TraceEvent::new(
                                            crate::call_errors::TraceKind::Recording,
                                            "Upstream recording segment stop failed",
                                        )
                                        .severity(crate::call_errors::ErrSeverity::Warn)
                                        .code(crate::callrecord::recording_upload::recording_trace_codes::PEER_SEGMENT_STOP_FAILED)
                                        .detail(serde_json::json!({
                                            "label": label,
                                            "unique_id": unique_id,
                                            "error": error.to_string(),
                                        })),
                                    });
                                }
                            }
                        }
                    }
                });
                CommandResult::success()
            }

            CallCommand::QueryRecorderStatus { reply } => {
                tracing::debug!(session_id = %self.id, "QueryRecorderStatus: handler entered");
                let result = self.media.recording.recorder_status().await;
                tracing::debug!(session_id = %self.id, ok = ?result.as_ref().map(|s| s.active), "QueryRecorderStatus: handler done");
                let command_result = match &result {
                    Ok(_) => CommandResult::success(),
                    Err(error) => CommandResult::failure(error.to_string()),
                };
                let _ = reply.send(result);
                command_result
            }

            CallCommand::QueryLegByDialog { dialog_id, reply } => {
                let leg = self.leg_id_for_dialog(&dialog_id);
                let _ = reply.send(leg);
                CommandResult::success()
            }

            CallCommand::QueryPeerDialog { reply } => {
                let upstream = self.meta.child_leg_role.as_ref()
                    .filter(|_| self.meta.queue_name.is_none() && self.meta.skill_group_id.is_none())
                    .and_then(|role| {
                        let dialog = self.caller_dialog.as_ref()?;
                        let peer = self.context.cookie
                            .get_extension::<crate::call::CallerPeerContext>()?.0.parse().ok()?;
                        Some((dialog.id().call_id, peer, role.clone()))
                    });
                let _ = reply.send(upstream);
                CommandResult::success()
            }

            CallCommand::Trace { event } => {
                self.record_trace(event);
                CommandResult::success()
            }

            CallCommand::ReportCallError {
                stage,
                app,
                code,
                severity,
                message,
                sip_status,
                detail,
            } => {
                let call_id = self.context.session_id.clone();
                match severity {
                    crate::call_errors::ErrSeverity::Info => tracing::info!(
                        call_id = %call_id, stage = %stage, app = %app, code = %code,
                        detail = ?detail, "{}", message
                    ),
                    crate::call_errors::ErrSeverity::Warn => tracing::warn!(
                        call_id = %call_id, stage = %stage, app = %app, code = %code,
                        detail = ?detail, "{}", message
                    ),
                    crate::call_errors::ErrSeverity::Error => tracing::error!(
                        call_id = %call_id, stage = %stage, app = %app, code = %code,
                        detail = ?detail, "{}", message
                    ),
                }
                let mut trace = crate::call_errors::TraceEvent::new(
                    crate::call_errors::TraceKind::Error,
                    message.clone(),
                )
                .severity(severity)
                .code(&code);
                if let Some(detail) = detail.clone() {
                    trace = trace.detail(detail.clone());
                }
                self.record_trace(trace);
                self.emit_typed_rwi_event(&crate::rwi::CallError {
                    call_id: call_id.clone(),
                    session_id: Some(call_id),
                    stage,
                    app,
                    code,
                    severity: severity.as_str().to_string(),
                    message,
                    sip_status,
                    detail,
                });
                CommandResult::success()
            }

            CallCommand::PinAgentMeta {
                agent_id,
                agent_name,
            } => {
                // Pre-dial agent attribution (see the variant docs): write the
                // session extensions and push them into the RWI CallMeta
                // immediately, so the agent leg's `call_ringing` — which can
                // dispatch before the CC session hook runs — is enriched with
                // the agent context.
                if agent_id.is_some() || agent_name.is_some() {
                    if let Some(id) = agent_id.clone() {
                        self.session_ext_set("agent_id", &id);
                        // Plant the canonical key the CC hook resolves, so
                        // ring-time registry/DB confirmation is bypassed.
                        Self::set_pinned_agent_id(&self.extensions, &id);
                    }
                    if let Some(name) = agent_name.clone() {
                        self.session_ext_set("agent_name", &name);
                    }
                    self.sync_agent_context_to_rwi_meta();
                }
                CommandResult::success()
            }
            CallCommand::UpdateQueueMeta {
                queue_name,
                queue_label,
                skill_group_id,
            } => {
                if let Some(q) = queue_name.clone().filter(|s| !s.is_empty()) {
                    self.meta.queue_name = Some(q);
                }
                if let Some(label) = queue_label.clone().filter(|s| !s.is_empty()) {
                    self.meta.queue_label = Some(label);
                }
                if let Some(sg) = skill_group_id.clone().filter(|s| !s.is_empty()) {
                    self.meta.skill_group_id = Some(sg);
                }
                // Merge into ActiveCallContextMeta: only the queue fields are
                // overwritten; ivr_node_id / ticket_id / customer_id must
                // survive the overflow switch.
                let registry = self.server.active_call_registry.clone();
                let session_id = self.context.session_id.clone();
                let mut ctx = registry.get_context_meta(&session_id).unwrap_or_default();
                if let Some(q) = queue_name.clone().filter(|s| !s.is_empty()) {
                    ctx.queue_id = Some(q);
                    if let Some(label) = queue_label.clone().filter(|s| !s.is_empty()) {
                        ctx.queue_name = Some(label);
                    }
                }
                if let Some(sg) = skill_group_id.clone().filter(|s| !s.is_empty()) {
                    ctx.skill_group_id = Some(sg);
                }
                registry.set_context_meta(session_id, ctx);
                CommandResult::success()
            }

            CallCommand::PauseRecording => {
                Self::ok_or_failure(self.media.recording.pause_recording())
            }

            CallCommand::ResumeRecording => {
                Self::ok_or_failure(self.media.recording.resume_recording())
            }

            CallCommand::StartQualityCheck => {
                if self.live_quality.is_some() { return CommandResult::success(); }
                match self.start_live_quality().await {
                    Ok(_) => CommandResult::success(),
                    Err(e) => {
                        // Surface the failure to subscribers (SSE / webhook).
                        self.emit_transcript_rwi_event(&crate::rwi::TranscriptError {
                            call_id: self.context.session_id.clone(),
                            side: None,
                            error: e.to_string(),
                        });
                        CommandResult::failure(e.to_string())
                    }
                }
            }

            CallCommand::StopQualityCheck => {
                self.stop_live_quality("stopped").await;
                CommandResult::success()
            }

            CallCommand::QualitySwitchSides { sides } => {
                match self.switch_quality_sides(sides).await {
                    Ok(()) => CommandResult::success(),
                    Err(e) => CommandResult::failure(e.to_string()),
                }
            }

            CallCommand::Transfer {
                leg_id,
                target,
                attended,
            } => {
                let Some(callee_state_rx) = callee_state_rx.as_deref_mut() else {
                    return CommandResult::failure(
                        "No callee state receiver available for transfer".to_string(),
                    );
                };
                Self::ok_or_failure(
                    self.handle_transfer(
                        leg_id,
                        target,
                        attended,
                        transfer::TransferDisposition::Detach,
                        callee_state_rx,
                        HashMap::new(),
                    )
                    .await,
                )
            }

            CallCommand::TransferWithCompletion {
                leg_id,
                target,
                headers,
                completion,
            } => {
                let result = if let Some(callee_state_rx) = callee_state_rx.as_deref_mut() {
                    self.handle_transfer(
                        leg_id,
                        target,
                        false,
                        transfer::TransferDisposition::Detach,
                        callee_state_rx,
                        headers,
                    )
                    .await
                } else {
                    Err(anyhow::anyhow!(
                        "No callee state receiver available for transfer"
                    ))
                };
                if let Some(completion) = completion {
                    let completion_result =
                        result.as_ref().map(|_| ()).map_err(ToString::to_string);
                    let _ = completion.send(completion_result);
                }
                Self::ok_or_failure(result)
            }

            CallCommand::TransferAwaitResult {
                leg_id,
                target,
                headers,
                timeouts,
            } => {
                let Some(callee_state_rx) = callee_state_rx.as_deref_mut() else {
                    self.meta.set_transfer_outcome(crate::call::domain::TransferOutcome::NotConnected);
                    self.deliver_pending_transfer_result();
                    return CommandResult::failure(
                        "No callee state receiver available for transfer".to_string(),
                    );
                };
                let result = self
                    .handle_transfer_with_timeouts(
                        leg_id,
                        target,
                        false,
                        transfer::TransferDisposition::AwaitResult,
                        callee_state_rx,
                        headers,
                        timeouts,
                    )
                    .await;
                Self::ok_or_failure(result)
            }

            CallCommand::BlindTransferCustomer {
                target,
                headers,
                application_only,
                operator_agent,
                operator_leg_hint,
                ..
            } => {
                let Some(callee_state_rx) = callee_state_rx.as_deref_mut() else {
                    return CommandResult::failure(
                        "No callee state receiver available for transfer".to_string(),
                    );
                };
                let Some(agent_leg) =
                    self.resolve_cc_agent_leg(operator_agent.as_deref(), operator_leg_hint.as_deref())
                else {
                    return CommandResult::failure(
                        "No agent leg for a customer-anchored transfer".to_string(),
                    );
                };
                // Body lives in `transfer.rs` (`run_customer_blind_transfer`)
                // so the outbound role-aware `CallCommand::Transfer` intercept
                // shares the exact same customer-anchored strategy.
                self.run_customer_blind_transfer(
                    agent_leg,
                    target,
                    headers,
                    application_only,
                    callee_state_rx,
                )
                .await
            }

            CallCommand::TransferComplete { consult_leg } => {
                Self::ok_or_failure(self.handle_transfer_complete(consult_leg).await)
            }

            CallCommand::TransferCancel { consult_leg } => {
                Self::ok_or_failure(self.handle_transfer_cancel(consult_leg).await)
            }

            CallCommand::TransferCompleteCrossSession {
                from_session,
                leg_id,
                into_conference,
            } => Self::ok_or_failure(
                self.handle_transfer_complete_cross_session(from_session, leg_id, into_conference)
                    .await,
            ),

            CallCommand::BridgeCrossSession {
                session_a,
                leg_a,
                session_b,
                leg_b,
            } => Self::ok_or_failure(
                self.handle_bridge_cross_session(session_a, leg_a, session_b, leg_b)
                    .await,
            ),

            other => self.process_supervisor_conference_commands(other).await,
        }
    }

    /// Handles supervisor, conference, queue, leg, and miscellaneous call commands.
    /// Delegated from `process_command` to keep that function at a manageable size.
    async fn process_supervisor_conference_commands(
        &mut self,
        command: CallCommand,
    ) -> CommandResult {
        match command {
            CallCommand::SupervisorListen {
                supervisor_leg,
                target_leg,
                supervisor_session_id,
            } => Self::ok_or_failure(
                self.handle_supervisor_monitor(
                    SupervisorMode::Listen,
                    supervisor_leg,
                    target_leg,
                    supervisor_session_id,
                )
                .await,
            ),

            CallCommand::SupervisorWhisper {
                supervisor_leg,
                target_leg,
                supervisor_session_id,
            } => Self::ok_or_failure(
                self.handle_supervisor_monitor(
                    SupervisorMode::Whisper,
                    supervisor_leg,
                    target_leg,
                    supervisor_session_id,
                )
                .await,
            ),

            CallCommand::SupervisorBarge {
                supervisor_leg,
                target_leg,
                supervisor_session_id,
            } => Self::ok_or_failure(
                self.handle_supervisor_barge(supervisor_leg, target_leg, supervisor_session_id)
                    .await,
            ),

            CallCommand::SupervisorTakeover {
                supervisor_leg,
                target_leg,
                supervisor_session_id,
            } => Self::ok_or_failure(
                self.handle_supervisor_takeover(supervisor_leg, target_leg, supervisor_session_id)
                    .await,
            ),

            CallCommand::SupervisorStop { supervisor_leg } => {
                Self::ok_or_failure(self.handle_supervisor_stop(supervisor_leg).await)
            }

            CallCommand::Reject { leg_id, reason } => {
                Self::ok_or_failure(self.handle_reject(leg_id, reason).await)
            }

            CallCommand::Ring { leg_id, ringback } => {
                Self::ok_or_failure(self.handle_ring(leg_id, ringback).await)
            }

            CallCommand::SendDtmf { leg_id, digits } => {
                Self::ok_or_failure(self.handle_send_dtmf(leg_id, digits).await)
            }

            CallCommand::HandleReInvite { leg_id, sdp } => {
                Self::ok_or_failure(self.handle_reinvite_command(leg_id, sdp).await)
            }

            CallCommand::MuteTrack { track_id } => {
                Self::ok_or_failure(self.handle_mute_track(track_id).await)
            }

            CallCommand::UnmuteTrack { track_id } => {
                Self::ok_or_failure(self.handle_unmute_track(track_id).await)
            }

            CallCommand::SendSipMessage { content_type, body } => {
                Self::ok_or_failure(self.handle_send_sip_message(content_type, body).await)
            }

            CallCommand::SendSipNotify {
                event,
                content_type,
                body,
            } => Self::ok_or_failure(self.handle_send_sip_notify(event, content_type, body).await),

            CallCommand::SendSipOptionsPing => {
                Self::ok_or_failure(self.handle_send_sip_options_ping().await)
            }

            CallCommand::JoinMixer { mixer_id } => {
                Self::ok_or_failure(self.handle_join_mixer(mixer_id).await)
            }

            CallCommand::JoinMixerLeg { mixer_id, leg_id } => {
                Self::ok_or_failure(self.handle_join_mixer_leg(mixer_id, leg_id).await)
            }

            CallCommand::JoinConferencePeer {
                conference_id,
                dialog_id,
                reply,
            } => {
                if reply.is_closed() {
                    return CommandResult::success();
                }
                let result = self
                    .handle_join_conference_peer(conference_id, dialog_id)
                    .await
                    .map_err(|error| error.to_string());
                let _ = reply.send(result);
                CommandResult::success()
            }

            CallCommand::BindTransferPartner {
                cmd_tx,
                partner_session,
                root_session_id,
                direction,
                transferor_agent,
                original_parties,
                their_leg,
                execute_commit,
                mut completion,
            } => {
                info!(
                    session_id = %self.id,
                    partner_session = %partner_session,
                    %their_leg,
                    "Transfer partner bound — hold/unhold routes cross-session"
                );
                self.bind_transfer_partner(cmd_tx, partner_session, their_leg);
                self.set_root_session_id(root_session_id.clone());
                if let Some(leg) = self.conference.as_ref().map(|room| room.leg_id.clone()) {
                    if execute_commit {
                        // This session's room leg is the retained (consult
                        // target) leg — the sender decided so from the
                        // consult-session identity (see
                        // run_transfer_room_fallback). The commit duty must
                        // not ride a binding that landed on the
                        // customer-side leg (production 2026-11-26).
                        self.run_retained_commit(
                            &leg, root_session_id, direction,
                            transferor_agent, original_parties,
                        );
                    }
                    // The local room binding completes REFER regardless of
                    // which side runs the commit duty. Peer delivery only
                    // propagates attribution and the handset marker.
                    if let Some(reply) = completion.take() {
                        let _ = reply.send(Ok(()));
                    }
                }
                if let Some(reply) = completion {
                    let _ = reply.send(Err("The retained participant is no longer attached".into()));
                }
                CommandResult::success()
            }

            CallCommand::SuppressCallRecord { recordings, reply } => {
                // Finalize and transfer frozen segments BEFORE suppressing the
                // old CDR. A failed/closed receiver leaves the old report intact.
                self.collect_replaced_recordings();
                let finalized = if !self.media.recording.has_recorder_task() {
                    true
                } else {
                    match self.stop_and_publish_recording().await {
                        Ok(_) => true,
                        Err(error) => {
                            warn!(session_id = %self.id, %error, "Replaces recording handoff could not finalize the old recorder");
                            false
                        }
                    }
                };
                let transferred = if finalized {
                    let identity = self
                        .extensions
                        .read()
                        .get::<crate::call::TransferredRecordIdentity>()
                        .cloned()
                        .unwrap_or_else(|| {
                            crate::call::TransferredRecordIdentity(self.context.session_id.clone())
                        });
                    recordings.deliver(identity, &mut self.completed_recording_segments, reply)
                } else {
                    let _ = reply.send(false);
                    false
                };
                if transferred {
                    self.cdr_sent.store(true, std::sync::atomic::Ordering::Relaxed);
                    self.extensions.write().insert(crate::call::CdrSuppressedMarker);
                    info!(session_id = %self.id, "Replaced call record transferred to its successor");
                }
                // The successor is already answered. Failure retains this
                // physical record, but must still release the replaced dialog.
                self.handle_hangup(&HangupCommand::local(
                    "replaced_by_replaces", Some(CallRecordHangupReason::BySystem), Some(200),
                )).await
            }

            CallCommand::QueryTransferTargetDialog { target_user, reply } => {
                // REFER-Replaces takeover: the replaced session's leg toward
                // the transfer target — the dialog the target UA will match
                // the RFC 3891 Replaces header against. Prefer the leg whose
                // endpoint user matches the dialed target; fall back to the
                // callee leg (classic consult shape). `remote_registered`
                // marks a cluster hop: the dialog the TARGET UA holds lives
                // on the peer node, so this value can only be used for the
                // cross-node query, never stamped verbatim.
                let mut fallback = None;
                let mut resolved = None;
                for (leg_id, leg) in self.legs.iter() {
                    if *leg_id == LegId::from("caller") {
                        continue;
                    }
                    if !matches!(leg.state, LegState::Connected | LegState::Hold) {
                        continue;
                    }
                    let Some(dialog) = self.legs.get_dialog(leg_id) else {
                        continue;
                    };
                    let id = dialog.id();
                    if let Some(endpoint) = leg.endpoint.as_deref() {
                        let user = endpoint
                            .split('@')
                            .next()
                            .unwrap_or(endpoint)
                            .trim_start_matches("sip:")
                            .trim_start_matches("sips:");
                        if user == target_user {
                            resolved = Some(crate::call::domain::TransferTargetDialog::from_dialog_id(
                                &id,
                                leg.remote_registered,
                                self.root_session_id_str(),
                            )
                            .endpoint_matched());
                            break;
                        }
                    }
                    if fallback.is_none() && *leg_id == LegId::from("callee") {
                        fallback = Some(crate::call::domain::TransferTargetDialog::from_dialog_id(
                            &id,
                            leg.remote_registered,
                            self.root_session_id_str(),
                        ));
                    }
                }
                let answer = resolved.or(fallback);
                let _ = reply.send(answer.clone());
                debug!(
                    session_id = %self.id,
                    %target_user,
                    resolved = ?answer.as_ref().map(|i| (&i.call_id, i.remote_registered, i.endpoint_matched)),
                    legs = ?self.legs.iter().map(|(id, leg)| (
                        id.to_string(),
                        leg.endpoint.clone(),
                        matches!(leg.state, LegState::Connected | LegState::Hold),
                    )).collect::<Vec<_>>(),
                    "QueryTransferTargetDialog resolved"
                );
                CommandResult::success()
            }

            CallCommand::QueryAnsweredConsultTarget { reply } => {
                // Attended-REFER gate: the party that already ANSWERED this
                // (consult) session — the first CONNECTED|HOLD leg that is
                // not the transferor's own caller leg. Classic consults keep
                // it in the `callee` slot; queue/IVR dispatched legs hang off
                // dynamic leg ids with the dialed party as `endpoint`.
                // Application-target consults (IVR prompt playing) surface
                // the app leg's endpoint — the caller discriminates via the
                // agent registry.
                let mut candidates: Vec<_> = self
                    .legs
                    .iter()
                    .filter(|(id, leg)| {
                        id.as_str() != "caller"
                            && matches!(leg.state, LegState::Connected | LegState::Hold)
                    })
                    .collect();
                // Classic callee shape first, then dynamic legs in leg order.
                candidates.sort_by_key(|(id, _)| if id.as_str() == "callee" { 0 } else { 1 });
                let answer = candidates.into_iter().find_map(|(_, leg)| {
                    let endpoint = leg.endpoint.as_deref().unwrap_or_default();
                    if endpoint.is_empty() {
                        return None;
                    }
                    let user = endpoint
                        .split('@')
                        .next()
                        .unwrap_or(endpoint)
                        .trim_start_matches("sip:")
                        .trim_start_matches("sips:");
                    Some(crate::call::domain::AnsweredConsultTarget {
                        endpoint_user: user.to_string(),
                        endpoint: endpoint.to_string(),
                    })
                });
                let _ = reply.send(answer);
                CommandResult::success()
            }

            CallCommand::RetainedCommitRejected { leg } => {
                self.close_rejected_retained_commit(&leg);
                CommandResult::success()
            }

            CallCommand::ConferenceEnded {
                conference_id,
                transfer_committed,
                hangup_reason,
            } => {
                if self
                    .conference
                    .as_ref()
                    .is_none_or(|attachment| attachment.conference_id.0 != conference_id)
                {
                    return CommandResult::success();
                }
                let room = crate::call::runtime::ConferenceId::from(conference_id.as_str());
                if !transfer_committed && self.rollback_attended_room(&room).await {
                    return CommandResult::success();
                }
                self.remember_ended_conference_agent();
                let attachment = self.conference.take().unwrap();
                drop(
                    self.legs
                        .remove_conference_bridge_handle(&attachment.leg_id),
                );
                self.conference_bridge.conf_id = None;
                // A transfer peer's departure asks the owner to end the call.
                // If the room was already destroyed this is an idempotent no-op.
                self.server
                    .conference_server
                    .manager_raw()
                    .destroy_conference(&room)
                    .await
                    .ok();
                info!(session_id = %self.id, %conference_id, leg = %attachment.leg_id,
                    "Conference ended; hanging up participant");
                self.handle_hangup(&HangupCommand::local("conference ended", hangup_reason, None))
                    .await
            }

            CallCommand::JoinConference { conf_id } => {
                // Room dial-in: by command-ordering, the Answer command that
                // preceded this one has completed, so the caller leg is
                // Connected and its media tracks exist — the join below will
                // find real senders/receivers (unlike joining immediately
                // after ctrl.answer() merely *initiates* the answer).
                self.join_conference_mixer(&conf_id).await;
                CommandResult::success()
            }

            CallCommand::LeaveMixer => Self::ok_or_failure(self.handle_leave_mixer().await),

            CallCommand::LegAdd {
                source_leg,

                target,
                leg_id,
                headers,
                purpose,
            } => {
                let headers: Vec<rsipstack::sip::Header> = headers
                    .into_iter()
                    .map(|(name, value)| rsipstack::sip::headers::make_header(&name, value))
                    .collect();
                let source_leg = source_leg.map(|id| {
                    if id.as_str() == "callee" {
                        self.resolve_transfer_leg()
                    } else {
                        id
                    }
                });
                // A consult-purpose leg dial IS a transfer flow start (CTI
                // consult: hold customer + LegAdd expert). Stash the origin
                // before the dial mutates the session so the consult leg's
                // ringing/answered events carry `transfer_source`. Keep-first:
                // paths that already captured an origin pre-mutation win.
                if purpose == Some(crate::call::domain::LegPurpose::Consult)
                    && let Some(ref transferor) = source_leg
                {
                    let source = self.transfer_source_snapshot(transferor).await;
                    self.stash_transfer_source_if_unset(source);
                }
                match self
                    .handle_add_leg(target, leg_id, headers, source_leg, purpose)
                    .await
                {
                    Ok(new_leg_id) => CommandResult::success_with_leg(new_leg_id),
                    Err(e) => CommandResult::failure(e.to_string()),
                }
            }

            CallCommand::LegRemove { leg_id, reason } => {
                Self::ok_or_failure(self.handle_remove_leg(leg_id, reason).await)
            }

            CallCommand::LegRinging { leg_id } => {
                info!(session_id = %self.id, %leg_id, "Leg ringing async notification");
                // The agent leg is ringing — fire on_call_ringing session hooks
                // so the CC addon publishes the agent attribution (agent Idle
                // → Ringing) before the enriched `call_ringing` is emitted.
                let early_media = self
                    .media_leg(&leg_id)
                    .is_some_and(|peer| peer.negotiated().is_some());
                let dial_source = self
                    .legs
                    .get(&leg_id)
                    .and_then(|leg| leg.source_leg.clone());
                // Customer-anchored blind-transfer targets (`transfer-*`,
                // anchored on the customer leg) MUST reach the ring hook: an
                // ACW/wrapup agent's RINGING-phase admission happens there
                // (`Wrapup → Ringing{this}`), and a connect that arrives
                // without that ring binding is deliberately dropped by the
                // connect-time gating ("Wrapup is not admitted at connect").
                // Consult legs (dial source = the main leg) stay excluded.
                let is_transfer_target = leg_id.0.starts_with("transfer-");
                if self.legs.contains_key(&leg_id)
                    && !self.pending_refers.contains_key(&leg_id)
                    && (dial_source.is_none() || is_transfer_target)
                    && leg_id.as_str() != "consult"
                {
                    let ctx = self.session_hook_ctx_for_leg(&leg_id);
                    for hook in self.server.session_hooks.iter() {
                        hook.on_call_ringing(&ctx, false).await;
                    }
                    self.sync_agent_context_to_rwi_meta();
                }
                self.update_leg_state(
                    &leg_id,
                    if early_media {
                        LegState::EarlyMedia
                    } else {
                        LegState::Ringing
                    },
                );
                if !self.legs.contains_key(&leg_id) {
                    return CommandResult::success();
                }
                // Preserve the original conversation/hold source while a
                // REFER target rings; it is not the selected media partner yet.
                if self.pending_refers.contains_key(&leg_id) {
                    return CommandResult::success();
                }
                if dial_source.is_some() || leg_id.as_str() == "consult" {
                    if early_media {
                        self.update_media_path().await;
                    } else {
                        let recipient = dial_source.unwrap_or_else(|| self.resolve_transfer_leg());
                        if let Some(peer) = self.bridge().and_then(|mb| mb.leg_for_id(&recipient)).or_else(|| self.media_leg(&recipient)) {
                            let configured = self
                                .context
                                .dialplan
                                .audio_profile
                                .as_ref()
                                .and_then(|p| p.ring.clone());
                            if let Some(path) = configured {
                                match crate::media::audio_source::FileAudioSource::new(
                                    Self::resolve_audio_file_path(&path),
                                    true,
                                )
                                .await
                                {
                                    Ok(source) => {
                                        let playback = if let Some((mb, side)) = self.bridge_mut().and_then(|mb| {
                                            mb.side_for_leg(&recipient).map(|side| (mb, side))
                                        }) {
                                            mb.play_side_only(side, Box::new(source), true).await
                                        } else {
                                            peer.play_media(Box::new(source), true).await
                                        };
                                        if let Err(error) = playback {
                                            warn!(session_id = %self.id, leg = %recipient, %error, "Could not play dial ringback");
                                        }
                                    }
                                    Err(error) => {
                                        warn!(%recipient, %path, %error, "Could not load dial ringback");
                                    }
                                }
                            }
                        }
                    }
                    self.emit_call_ringing(None, early_media, None);
                    return CommandResult::success();
                }
                // Notify the running queue app that the agent is ringing so
                // it can track per-leg state and emit QueueAgentOffered.
                let agent_uri = self.legs.get(&leg_id).and_then(|l| l.endpoint.clone());
                if let Some(ref agent_uri) = agent_uri {
                    // Agent from THIS leg first — see `leg_agent_id`.
                    let agent_id = self.leg_agent_id(Some(agent_uri)).await;
                    let signal = QueueSignal::AgentRinging {
                        leg_id: leg_id.0.clone(),
                        agent_uri: agent_uri.clone(),
                        agent_id,
                    };
                    let (name, data) = signal.to_custom();
                    self.app_event_bridge
                        .send_app_event(crate::call::app::ControllerEvent::Custom(name, data));
                }
                // Session-level ringing: agent context rides call-meta enrichment.
                self.emit_call_ringing(None, false, None);
                CommandResult::success()
            }

            CallCommand::LegConnected {
                leg_id,
                answer_sdp,
                dialog_id,
            } => {
                if let Some(notifications) = self
                    .extensions
                    .write()
                    .get_mut::<RingTimeoutNotifications>()
                {
                    notifications.0.remove(&leg_id);
                }
                info!(session_id = %self.id, %leg_id, "Leg connected async notification");
                if !self.legs.contains_key(&leg_id) {
                    eprintln!("DEBUG legconnected-orphan leg={leg_id} dialog={dialog_id:?}");
                    // The dial task can receive 200 OK and queue LegConnected
                    // behind a Cancel/LegRemove command. That command removes
                    // the leg before this notification is handled, but the
                    // answered SIP dialog still needs BYE. Do not reattach it.
                    // Retain a guard so session teardown also cleans it up if
                    // the queued hangup has not run yet.
                    if let Some(call_id) = dialog_id.as_deref() {
                        for dialog in self
                            .server
                            .dialog_layer
                            .get_client_dialog_by_call_id(call_id)
                        {
                            let dialog_id = dialog.id();
                            self.pending_dynamic_dialogs.remove(&dialog_id);
                            self.unregister_dialog_owner(&dialog_id).await;
                            self.pending_hangup.insert(dialog_id.clone());
                            self.callee_guards.push(ClientDialogGuard::new(
                                self.server.dialog_layer.clone(),
                                dialog_id,
                            ));
                        }
                    }
                    return CommandResult::success();
                }

                if let Some(call_id) = &dialog_id {
                    self.register_dialog_owner(call_id).await;
                }

                // In UAC mode, a leg added via `leg_add` with leg_id="callee"
                // should attach its answered dialog + SDP onto the MediaBridge
                // B side so it can be bridged with the A (caller) leg.
                if leg_id == LegId::from("callee") && self.legs.media_leg(&leg_id).is_none() {
                    if let Some(call_id) = dialog_id {
                        if let Some(invite) = self
                            .server
                            .dialog_layer
                            .get_client_dialog_by_call_id(&call_id)
                            .into_iter()
                            .next()
                        {
                            self.attach_callee_dialog(invite, answer_sdp.clone()).await;
                        }
                    }
                } else if let Some(ref call_id) = dialog_id {
                    // Dynamic legs (queue agents): store the INVITE dialog on the leg.
                    // The dial task in `initiate_sip_leg` already owns the
                    // ClientDialogGuard for this dialog (taken before it sent
                    // LegConnected) and drops it on session cancel or leg removal;
                    // a second guard here raced it and sent a duplicate BYE.
                    if let Some(invite) = self
                        .server
                        .dialog_layer
                        .get_client_dialog_by_call_id(call_id)
                        .into_iter()
                        .next()
                    {
                        let dlg_id = invite.id();
                        let registry = &self.server.active_call_registry;
                        if let Some(handle) = registry.get_handle(&self.context.session_id) {
                            registry.register_dialog_identity(&dlg_id, handle);
                        }
                        self.legs.set_dialog(
                            leg_id.clone(),
                            rsipstack::dialog::dialog::Dialog::Invite(invite),
                        );
                        self.pending_dynamic_dialogs.remove(&dlg_id);
                    }
                }

                if self.pending_customer_transfer_release.as_ref().is_some_and(|pending| {
                    pending.target_leg == leg_id && pending.routed_jump.is_some()
                }) {
                    let pending = self.take_pending_customer_transfer_for(&leg_id).expect("IVR jump target");
                    let result = self.complete_routed_jump(pending, answer_sdp).await;
                    return Self::ok_or_failure(result);
                }

                if self.pending_refers.contains_key(&leg_id) {
                    let result: Result<()> = async {
                        let peer = self
                            .legs
                            .media_leg(&leg_id)
                            .ok_or_else(|| anyhow!("Missing transfer target media"))?;
                        let sdp = answer_sdp
                            .as_deref()
                            .ok_or_else(|| anyhow!("Missing transfer target SDP"))?;
                        Self::accept_leg_answer(&peer, sdp).await?;
                        self.legs.set_answer(leg_id.clone(), sdp.to_string());
                        self.mark_leg_connected_if_not_held(&leg_id);
                        let caller = LegId::from("caller");
                        if self.media_leg(&caller).is_none() {
                            // A bypass call must negotiate its own PBX peer
                            // before it can join the independent target leg.
                            let mode = self.caller_transport_mode();
                            let (caller_peer, offer) =
                                self.create_leg_peer(&caller, mode.clone()).await?;
                            let caller_dialog = self
                                .caller_dialog
                                .as_ref()
                                .ok_or_else(|| anyhow!("Missing caller dialog"))?;
                            let response = caller_dialog
                                .reinvite(Some(Self::sdp_headers()), Some(offer.into_bytes()))
                                .await?
                                .ok_or_else(|| anyhow!("Caller media anchoring timed out"))?;
                            if response.status_code.kind()
                                != rsipstack::sip::StatusCodeKind::Successful
                            {
                                caller_peer.stop();
                                return Err(anyhow!(
                                    "Caller media anchoring rejected: {}",
                                    response.status_code
                                ));
                            }
                            caller_peer
                                .apply_sdp(
                                    &String::from_utf8_lossy(response.body()),
                                    rustrtc::SdpType::Answer,
                                )
                                .await?;
                            caller_peer.accept();
                            self.attach_media_leg(&caller, caller_peer);
                            self.legs.set_transport(caller.clone(), mode);
                        }
                        // B held A locally at the PBX. Select C before resuming
                        // A's media, so no automatic restore can reconnect B.
                        let previous_bridge = self.bridge.clone();
                        let previous_state = self.legs.get(&caller).map(|l| l.state.clone());
                        self.update_leg_state(&caller, LegState::Connected);
                        if !self.setup_bridge(caller.clone(), leg_id.clone()).await {
                            self.bridge = previous_bridge;
                            if let Some(state) = previous_state {
                                self.update_leg_state(&caller, state);
                            }
                            self.update_media_path().await;
                            return Err(anyhow!("Failed to connect REFER target media"));
                        }
                        if let Some(leg) = self.legs.get_mut(&leg_id) {
                            leg.source_leg = None;
                        }
                        if let Some(peer) = self.media_leg(&caller) {
                            peer.resume_rtp_timeout();
                            peer.set_ingress_quiet_expected(false);
                        }
                        self.meta.connected_callee_dialog_id =
                            self.legs.get_dialog(&leg_id).map(|d| d.id());
                        self.meta.connected_callee =
                            self.legs.get(&leg_id).and_then(|l| l.endpoint.clone());
                        self.meta.ever_connected_callee = true;
                        Ok(())
                    }
                    .await;
                    self.finish_pending_refer(&leg_id, if result.is_ok() { 200 } else { 500 })
                        .await;
                    return Self::ok_or_failure(result);
                }

                // Forward to running app before processing so the app can react
                let agent_uri = self.legs.get(&leg_id).and_then(|l| l.endpoint.clone());
                if let Some(ref agent_uri) = agent_uri {
                    // The leg that actually answered identifies the agent.
                    // Overwrite the session-level `resolved_agent_id` (pinned
                    // to the FIRST resolved agent at resolve time) with the
                    // answering leg's user-part — validated against the agent
                    // registry — so app events and CC session hooks attribute
                    // connect/ended to the right agent. This is critical when
                    // sequential fallback dialed a different agent than the
                    // primary one. Gated to queue context so direct (non-
                    // queue) calls keep deriving the agent from parties.
                    let leg_agent_id = self.leg_agent_id(Some(agent_uri)).await;
                    // PRD s25 S5（C2）：盖章不再门控 queue 语境 —— 直拨 agent
                    // 呼叫的腿同样带身份，离场冻结
                    //（`freeze_served_agent_attribution`）按腿自身身份定归属。
                    // 会话 pin 写入仍门控 queue 语境（直拨归因由 Priority 3
                    // 兜底，保持既有语义）。
                    //
                    // BUT the stamp keys to the leg's OWN endpoint only:
                    // `leg_agent_id` falls back to the session-level pin for
                    // non-agent endpoints (the dispatch signal below needs
                    // that), and stamping a consult/dynamic leg whose
                    // endpoint is a plain extension with the pinned agent
                    // leaked leg_role=agent onto non-agent legs (prd
                    // 2026-11-10: the consult-1 answered event claimed the
                    // main call's agent). Resolve the own-endpoint identity
                    // for the stamp; keep the fallback for the signal.
                    let own_agent = {
                        let user = Self::uri_user_part(agent_uri.as_str());
                        match (user, &self.server.agent_registry) {
                            (Some(user), Some(registry)) => {
                                registry.get_agent(&user).await.map(|_| user)
                            }
                            _ => None,
                        }
                    };
                    if let Some(leg) = self.legs.get_mut(&leg_id) {
                        leg.agent_id = own_agent.clone();
                    }
                    if let Some(ref id) = leg_agent_id
                        && Some(id.as_str()) != self.pinned_agent_id().as_deref()
                        && self.in_queue_context()
                    {
                        Self::set_pinned_agent_id(&self.extensions, id);
                    }
                    let resolved_agent_id = leg_agent_id.or_else(|| self.pinned_agent_id());
                    let signal = QueueSignal::AgentConnected {
                        leg_id: Some(leg_id.0.clone()),
                        agent_uri: agent_uri.clone(),
                        agent_id: resolved_agent_id,
                    };
                    let (name, data) = signal.to_custom();
                    self.app_event_bridge
                        .send_app_event(crate::call::app::ControllerEvent::Custom(name, data));
                }
                if let Some(sdp) = answer_sdp.clone() {
                    self.legs.set_answer(leg_id.clone(), sdp);
                }

                if let Some(peer) = self.legs.media_leg(&leg_id) {
                    if let Some(sdp) = answer_sdp.as_deref() {
                        if let Err(error) = Self::accept_leg_answer(&peer, sdp).await {
                            return CommandResult::failure(format!(
                                "Failed to apply leg SDP: {error}"
                            ));
                        }
                    } else {
                        peer.accept();
                    }

                    // A real callee/agent leg answered — record it so the
                    // queue-abandon detector can tell "served then hung up"
                    // apart from "hung up while waiting" (same flag
                    // accept_call maintains for the direct-answer path).
                    self.meta.ever_connected_callee = true;
                    if let Some(endpoint) = self.legs.get(&leg_id).and_then(|l| l.endpoint.clone())
                    {
                        self.meta.connected_callee = Some(endpoint);
                    }

                    // The queue-agent leg answering IS the call-connect moment
                    // for the agent (the caller was already answered by the
                    // IVR/queue app, so accept_call's hook never sees this
                    // transition). Fire the session lifecycle hooks here —
                    // CcCallSessionHook publishes the agent attribution and
                    // moves the agent Ringing → Busy. Without this the CC
                    // layer never learns the agent connected (agent stuck in
                    // Ringing). Then emit the SESSION-SCOPED `call_answered`
                    // (deprecated duplicate — the per-leg answered for this
                    // agent leg emits from `update_leg_state` with
                    // `leg_role: "agent"`), enriched with the agent context.
                    if !self.server.session_hooks.is_empty() {
                        let ctx = self.session_hook_ctx_for_leg(&leg_id);
                        for hook in self.server.session_hooks.iter() {
                            hook.on_call_connected(&ctx).await;
                        }
                        self.sync_agent_context_to_rwi_meta();
                    }
                    // One-shot: the queue-app answer path (accept_call) may
                    // have already emitted under an app-startup race — see
                    // `answered_event_emitted`.
                    self.emit_session_call_answered_once();
                }

                // Owner-anchored consult leg ("C answered" signal): fire the
                // session hooks even when the queue media bridge is gone by
                // this point (the queue app exits at agent connect, and the
                // consult leg carries its own media peer) — the CC layer
                // blocks transfer merge/complete until this fires.
                if leg_id == LegId::from("consult")
                    && self.legs.media_leg(&leg_id).is_none()
                    && !self.server.session_hooks.is_empty()
                {
                    let ctx = self.session_hook_ctx();
                    for hook in self.server.session_hooks.iter() {
                        hook.on_call_connected(&ctx).await;
                    }
                    self.sync_agent_context_to_rwi_meta();
                }

                // Customer-anchored blind transfer: hand the session
                // attribution to the target BEFORE the leg's answer events
                // fire — the per-leg `call_answered` (emitted by the state
                // update below) must carry the TARGET's identity, not the
                // departing agent's. The transferor was released at dispatch.
                let pending_customer_transfer = self.take_pending_customer_transfer_for(&leg_id)
                    .map(|pending| self.begin_pending_customer_transfer(pending));

                self.mark_leg_connected_if_not_held(&leg_id);                // Queue-agent legs: an ANSWERED dynamic leg must never be
                // left unbridged (caller and agent both Connected with zero
                // RTP). The queue app normally sends the explicit Bridge
                // command; this covers every dispatcher that does not. Gated
                // to queue flows (dialplan queue plan / running
                // queue app / queue meta) so leg_add and manual-bridge
                // dispatchers keep deciding bridging themselves, and strict
                // guards keep special legs (caller/callee/consult), bypass
                // mode, active conferences and live voip bridges out of the
                // way.
                let queue_flow = matches!(
                    &self.context.dialplan.flow,
                    crate::call::DialplanFlow::Queue { .. }
                );
                if answer_sdp.is_some()
                    && (queue_flow || self.in_queue_context())
                    && !matches!(leg_id.as_str(), "caller" | "callee" | "consult")
                    && !leg_id.0.starts_with("consult-")
                    && self.bridge.legs.len() != 2
                    && self.conference_bridge.conf_id.is_none()
                    && self.external_bridge.is_none()
                    && !self.bypasses_local_media()
                    && self
                        .legs
                        .get(&LegId::from("caller"))
                        .is_some_and(|l| l.state == LegState::Connected)
                    && self
                        .legs
                        .media_leg(&LegId::from("caller"))
                        .is_some_and(|peer| peer.negotiated().is_some())
                {
                    info!(
                        session_id = %self.id,
                        leg_id = %leg_id.0,
                        "Answered dynamic leg without a configured bridge — bridging caller<->leg"
                    );
                    self.bridge = BridgeConfig::bridge(LegId::from("caller"), leg_id.clone());
                }
                if self.bridge.active
                    && self.bridge.contains_leg(&leg_id)
                    && self.bridge.legs.len() == 2
                {
                    let pair = self.bridge.legs.clone();
                    if !self.setup_bridge(pair[0].clone(), pair[1].clone()).await {
                        return CommandResult::failure("Failed to connect requested media legs");
                    }
                }
                self.update_media_path().await;
                if let Some(pending) = pending_customer_transfer {
                    // Retry physical removal only if dispatch left the agent leg behind.
                    self.release_api_transfer_agent_leg(&pending.agent_leg).await;
                }
                CommandResult::success()
            }

            event @ (CallCommand::LegFailed { .. } | CallCommand::LegEnded { .. }) => {
                let (leg_id, reason, failed) = match event {
                    CallCommand::LegFailed { leg_id, reason } => (leg_id, reason, true),
                    CallCommand::LegEnded { leg_id, reason } => (leg_id, reason, false),
                    _ => unreachable!(),
                };
                if let Some(notifications) = self
                    .extensions
                    .write()
                    .get_mut::<RingTimeoutNotifications>()
                {
                    notifications.0.remove(&leg_id);
                }
                if failed {
                    warn!(%leg_id, %reason, "Leg failed async notification");
                } else {
                    info!(%leg_id, %reason, "Leg ended async notification");
                }
                if self
                    .conference
                    .as_ref()
                    .is_some_and(|conference| conference.leg_id == leg_id)
                {
                    self.emit_rwi_leg_hangup(&leg_id, Some(reason.clone()));
                    self.update_leg_state(&leg_id, LegState::Ended);
                    self.detach_ended_conference_leg(&leg_id, None).await;
                    return Self::ok_or_failure(self.handle_remove_leg(leg_id, None).await);
                }
                if self.pending_refers.contains_key(&leg_id) {
                    self.emit_rwi_leg_hangup(&leg_id, Some(reason.clone()));
                    // Plain BYE from the target is a normal flow event:
                    // report 486 instead of a phantom 500. Timeout reasons
                    // arrive in several spellings across the stack ("timeout",
                    // "timed out" — rustrtc's RtcError::Timeout renders the
                    // latter) — both map to 408.
                    let lower = reason.to_ascii_lowercase();
                    let status = reason
                        .split(|c: char| !c.is_ascii_digit())
                        .filter_map(|part| part.parse::<u16>().ok())
                        .find(|code| (400..=699).contains(code))
                        .unwrap_or_else(|| {
                            if lower.contains("bye") {
                                486
                            } else if lower.contains("timeout") || lower.contains("timed out") {
                                408
                            } else {
                                500
                            }
                        });
                    self.finish_pending_refer(&leg_id, status).await;
                    return CommandResult::success();
                }
                let dialog_id = self.legs.get_dialog(&leg_id).map(|dialog| dialog.id());
                if let Some(ctx) = self.transferred_agent_context(&leg_id) {
                    for hook in self.server.session_hooks.iter() {
                        hook.on_agent_disconnected(&ctx, &*self.app_runtime).await;
                    }
                }
                if dialog_id.is_some()
                    && !self.is_caller_peer(&leg_id)
                    && self.legs.get(&leg_id).is_some_and(|leg| {
                        matches!(leg.state, LegState::Connected | LegState::Hold)
                    })
                    && !self
                        .pending_refers
                        .values()
                        .any(|pending| pending.transferor == leg_id)
                {
                    let dialog_id = dialog_id.unwrap();
                    self.emit_rwi_leg_hangup(&leg_id, Some(reason.clone()));
                    self.callee_dialogs.remove(&dialog_id);
                    self.unschedule_timer(&dialog_id);
                    self.timers.remove(&dialog_id);
                    self.update_refresh_disabled.remove(&dialog_id);
                    self.server.dialog_layer.remove_dialog(&dialog_id);
                    self.callee_guards.retain(|guard| guard.id() != &dialog_id);
                    self.legs.remove(&leg_id);
                    self.update_snapshot_cache();
                    // Re-select the media route if the removed leg was on it.
                    self.update_media_path().await;
                    return CommandResult::success();
                }
                if let Some(target_leg) = self
                    .pending_refers
                    .iter()
                    .find(|(_, pending)| pending.transferor == leg_id)
                    .map(|(target_leg, _)| target_leg.clone())
                {
                    // Transferor hung up while its REFER is pending: keep the
                    // session for a still-dialing target leg, otherwise cascade
                    // teardown so the agent is not stuck Busy forever.
                    let transfer_alive = self.legs.get(&target_leg).is_some_and(|leg| {
                        !matches!(leg.state, LegState::Ending | LegState::Ended)
                    });
                    if transfer_alive {
                        // Blind transfer in flight: release the transferor leg
                        // fully, keep the session for the pending target leg.
                        self.update_leg_state(&leg_id, LegState::Ended);
                        if let Err(error) = self.handle_remove_leg(leg_id.clone(), None).await {
                            warn!(session_id = %self.id, %error, "Failed to remove ended transferor leg");
                        }
                        self.meta.connected_callee_dialog_id = None;
                        self.meta.connected_callee = None;
                        return CommandResult::success();
                    }
                    warn!(
                        session_id = %self.id,
                        %leg_id,
                        %target_leg,
                        "Transferor leg ended but its REFER target is gone; failing the REFER and falling through to full teardown"
                    );
                    // Reply the REFER subscription (486) and drop the dead entry.
                    self.finish_pending_refer(&target_leg, 486).await;
                }
                if !self.legs.contains_key(&leg_id) {
                    return CommandResult::success();
                }
                // Customer-anchored blind transfer: the target leg failed or
                // ended BEFORE answering. The transferor was not released, so
                // restore the customer↔agent bridge instead of cascading the
                // teardown — a failed transfer keeps the call alive (and the
                // `call_transferred` event is never emitted).
                if let Some(pending) = self.take_pending_customer_transfer_for(&leg_id) {
                    self.emit_rwi_leg_hangup(&leg_id, Some(reason.clone()));
                    self.update_leg_state(&leg_id, LegState::Ended);
                    if let Err(error) = self.handle_remove_leg(leg_id.clone(), None).await {
                        warn!(session_id = %self.id, %error,
                            "Failed to remove the failed customer-transfer target leg");
                    }
                    self.abort_pending_customer_transfer(pending, &reason).await;
                    return CommandResult::failure(reason);
                }
                self.emit_rwi_leg_hangup(&leg_id, Some(reason.clone()));
                let result = {
                    // The selected peer may be customer-anchored after the
                    // transferor leaves, even while the target is ringing.
                    let bridge_paired_leg = self.legs.get(&leg_id).is_some_and(|leg| {
                        leg.state == LegState::Connected || leg.source_leg.is_some()
                    }) && self.bridge.active
                        && self.is_caller_peer(&leg_id);
                    // B-leg trigger: the failed leg IS the session's current
                    // B-leg toward the caller even when the media bridge never
                    // armed (e.g. ICE never completed on the agent leg). This
                    // mirrors the unconditional cascade in handle_callee_state
                    // for tracked callee dialogs. resolve_transfer_leg excludes
                    // consult legs and dial-source legs, so a consult hangup
                    // (a normal flow event) never triggers the cascade — and a
                    // ringing/no-answer failure never does either (the queue
                    // keeps dialing).
                    let current_b_leg = self.legs.get(&leg_id).is_some_and(|leg| {
                        matches!(leg.state, LegState::Connected | LegState::Hold)
                    }) && self.resolve_transfer_leg() == leg_id;
                    let connected_bridge_leg = bridge_paired_leg || current_b_leg;
                    if failed {
                        // Forward to running app before removing the leg (so we can get the URI)
                        let agent_uri = self.legs.get(&leg_id).and_then(|l| l.endpoint.clone());
                        let busy = reason.contains("486") || reason.to_lowercase().contains("busy");
                        // Canonical agent from the failing LEG first (see
                        // `leg_agent_id`), then session extensions, so the
                        // queue app updates the correct agent's presence.
                        let resolved_agent_id = self
                            .leg_agent_id(agent_uri.as_deref())
                            .await
                            .unwrap_or_default();
                        let agent_id = if !resolved_agent_id.is_empty() {
                            resolved_agent_id.clone()
                        } else {
                            agent_uri
                                .as_deref()
                                .and_then(Self::uri_user_part)
                                .unwrap_or_else(|| "unknown".to_string())
                        };
                        let signal = if busy {
                            QueueSignal::AgentBusy {
                                leg_id: Some(leg_id.0.clone()),
                                agent_uri: agent_uri.clone(),
                                agent_id: agent_id.clone(),
                                reason: reason.clone(),
                            }
                        } else {
                            QueueSignal::AgentNoAnswer {
                                leg_id: Some(leg_id.0.clone()),
                                agent_uri: agent_uri.clone(),
                                agent_id: agent_id.clone(),
                                reason: reason.clone(),
                            }
                        };
                        {
                            let (name, data) = signal.to_custom();
                            self.app_event_bridge.send_app_event(
                                crate::call::app::ControllerEvent::Custom(name, data),
                            );
                        }

                        // Surface agent rejection / no-answer in the call trace so
                        // operator-facing call records show *which* agent and *why*
                        // the queue could not connect (e.g. 486 from off-hours phone).
                        let in_queue = self.in_queue_context();
                        if in_queue {
                            let status = reason
                                .strip_prefix("Rejected with ")
                                .map(str::to_string)
                                .unwrap_or_else(|| reason.clone());
                            let queue_name =
                                crate::proxy::proxy_call::call_meta::effective_queue_name(
                                    &self.meta,
                                )
                                .unwrap_or_default();
                            let (msg, severity) = if busy {
                                (
                                    format!("Agent {} rejected ({})", agent_id, status),
                                    crate::call_errors::ErrSeverity::Warn,
                                )
                            } else {
                                (
                                    format!("Agent {} no answer", agent_id),
                                    crate::call_errors::ErrSeverity::Warn,
                                )
                            };
                            let agent_name = if self.session_ext_get("agent_id").as_deref()
                                == Some(agent_id.as_str())
                            {
                                self.session_ext_get("agent_name").filter(|n| !n.is_empty())
                            } else {
                                None
                            };
                            let skill_group = self.meta.skill_group_id.clone().unwrap_or_default();
                            let mut detail = serde_json::json!({
                                "agent": agent_id,
                                "status": status,
                                "reason": reason,
                                "queue_name": queue_name,
                            });
                            if let Some(name) = agent_name {
                                detail["agent_name"] = serde_json::Value::String(name);
                            }
                            if !skill_group.is_empty() {
                                detail["skill_group"] = serde_json::Value::String(skill_group);
                            }
                            let ev = crate::call_errors::TraceEvent::new(
                                crate::call_errors::TraceKind::Queue,
                                msg,
                            )
                            .severity(severity)
                            .detail(detail);
                            self.record_trace(ev);
                        }
                    }

                    self.update_leg_state(&leg_id, LegState::Ended);
                    if let Err(error) = self.handle_remove_leg(leg_id.clone(), None).await {
                        return CommandResult::failure(error.to_string());
                    }
                    // The dial leg is gone: lift the RTP-watchdog suppression
                    // that the transfer dial armed (`sync_rtp_timeout_pause`
                    // re-evaluates from current leg state). Without this a
                    // ringing transfer leg that fails outright leaves the
                    // watchdog paused for the rest of the call.
                    if self.meta.transfer_in_progress {
                        self.meta.transfer_in_progress = false;
                        self.sync_rtp_timeout_pause();
                    }
                    // A departed dial source cannot continue its private call.
                    let dial_source_ended = self
                        .legs
                        .values()
                        .any(|leg| leg.source_leg.as_ref() == Some(&leg_id));
                    // A retired transferor can already be terminated while
                    // its event is queued; it cannot veto customer cleanup.
                    if (connected_bridge_leg || dial_source_ended)
                        && (self
                            .caller_dialog
                            .as_ref()
                            .is_none_or(|d| !d.state().is_terminated())
                            || (self.meta.transferred
                                && !self.legs.contains_key(&LegId::from("caller"))))
                    {
                        // Defer to the unified post-disconnect handler (CSAT first,
                        // then return_app, then hangup).  Call directly since we
                        // are already inside execute_command.
                        self.handle_start_return_app().await;
                        info!(
                            session_id = %self.id,
                            %leg_id,
                            "Connected dynamic leg ended; post-disconnect handler ran"
                        );
                    }
                    if failed {
                        CommandResult::failure(reason.clone())
                    } else {
                        CommandResult::success()
                    }
                };
                if !failed {
                    return result;
                }
                let ctx = self.session_hook_ctx();
                for hook in self.server.session_hooks.iter() {
                    if let Some(spec) = hook.on_leg_failed(&ctx, leg_id.as_str(), &reason).await {
                        if let Err(error) = self
                            .handle_send_info(spec.leg_id, spec.content_type, spec.body)
                            .await
                        {
                            warn!(session_id = %self.id, %error, "Failed to send leg failure notification");
                        }
                    }
                }
                result
            }

            CallCommand::AppExited { app_execution_id } => {
                self.handle_app_exited(Some(app_execution_id)).await
            }

            CallCommand::StartReturnApp => self.handle_start_return_app().await,

            CallCommand::VoipBridgeClosed => {
                // The TTS/voip WS bridge ended. Drop the handle (cancelling its
                // token) and re-evaluate the media path: while the bridge was
                // up, `update_media_path()` deliberately stayed out of the way;
                // a route that became pending meanwhile (e.g. a queue agent leg
                // connecting) must be established now that it is gone.
                if self.external_bridge.as_ref().is_some_and(|h| {
                    h.kind == crate::proxy::proxy_call::media_state::ExternalBridgeKind::Voip
                }) {
                    self.teardown_external_bridge("voip bridge closed");
                    // Snapshot the bridge's originating step context for the
                    // imminent return-app start: a resume WITHOUT buffered
                    // digits must still carry `bridge_step_ctx` (→ provider
                    // `resume_from_step_id`). Snapshotting HERE — at bridge
                    // close — guarantees the context belongs to the bridge
                    // that just ended, never a stale one from an earlier
                    // hand-off.
                    *self.resumed_bridge_ctx.lock() = self.bridge_trace_context.lock().clone();
                    debug!(session_id = %self.id, "Voip bridge closed; re-evaluating media path");
                }
                self.update_media_path().await;
                CommandResult::success()
            }

            CallCommand::SendInfo {
                leg_id,
                content_type,
                body,
            } => Self::ok_or_failure(self.handle_send_info(leg_id, content_type, body).await),

            _ => CommandResult::failure("Command not yet implemented".to_string()),
        }
    }

    /// Handle app exit: iterate hooks and run post-exit actions (unhold, send result INFO).
    async fn handle_app_exited(&mut self, app_execution_id: Option<u64>) -> CommandResult {
        self.run_app_exit_hooks(app_execution_id, false).await
    }

    async fn run_app_exit_hooks(&mut self, app_execution_id: Option<u64>, exact_result_leg: bool) -> CommandResult {
        if self.server.session_hooks.is_empty() {
            return CommandResult::success();
        }

        let ctx = self.session_hook_ctx();

        // Collect completion intents from hooks while holding only an immutable
        // reference to self, then apply them with a mutable reference.
        let completions: Vec<_> = {
            let hooks = self.server.session_hooks.clone();
            let mut results = Vec::new();
            for hook in hooks.iter() {
                if let Some(completion) = hook.on_app_exited(&ctx, app_execution_id).await {
                    results.push(completion);
                }
            }
            results
        };

        for completion in completions {
            // Restore the exact leg on which handle_hold negotiated SDP.
            if let Some(leg_id) = &completion.unhold_leg {
                if self.legs.get(leg_id).is_some() {
                    if let Err(e) = self.handle_unhold(leg_id.clone()).await {
                        warn!(session_id = %self.id,
                            session_id = %self.context.session_id,
                            leg = %leg_id,
                            error = %e,
                            "Failed to unhold leg after app exit"
                        );
                    }
                }
            }

            if let Some(mut hints) = completion.route_hints {
                let holds = std::mem::take(&mut hints.concurrency_holds);
                if !holds.is_empty()
                    && let Some(limiter) = self.server.frequency_limiter.as_ref()
                {
                    crate::call::policy::PolicyGuard::release_concurrency_holds(
                        &holds,
                        limiter.as_ref(),
                    )
                    .await;
                }
                // Dropping the invocation-owned concurrent-call lease here
                // releases it at app exit instead of retaining it for the call.
                drop(hints);
            }

            // Send result INFO if requested.
            if let Some(spec) = completion.result_info {
                let result_leg = spec.leg_id.clone();
                let result = if exact_result_leg {
                    self.send_info_to_leg(spec.leg_id, spec.content_type, spec.body, false).await
                } else {
                    self.handle_send_info(spec.leg_id, spec.content_type, spec.body).await
                };
                if let Err(e) = result {
                    warn!(session_id = %self.context.session_id,
                        leg_id = %result_leg,
                        error = %e,
                        "Failed to send result INFO after app exit"
                    );
                }
            }
        }

        CommandResult::success()
    }

    /// Unified post-disconnect handler: decide what to do with the caller after
    /// the connected B-leg (agent / bridge) terminates.
    ///
    /// Precedence (CSAT-first):
    /// 1. `on_agent_disconnected` hooks (e.g. CSAT survey) — first hook that
    ///    returns `true` takes over and this method returns.
    /// 2. `meta.transfer_return_app` — start the stored return app.
    /// 3. Neither — queue a normal hangup.
    async fn handle_start_return_app(&mut self) -> CommandResult {
        let caller_alive = self.legs.contains_key(&LegId::from("caller"))
            && !self
                .caller_dialog
                .as_ref()
                .is_none_or(|d| d.state().is_terminated());

        // An outbound hand-off retires the TRANSFEROR's caller leg while the
        // customer (callee) survives. A bridge step that carries a return app
        // (the facade step-IVR's `return_ivr_resume`) must CONTINUE the tree
        // on the surviving leg — only a bare bridge with no return app ends
        // the call here (production 2026-11-16: the announcement bridge close
        // hung up the transferred customer because the retired caller leg was
        // mistaken for "the caller died while suspended").
        let has_return_app = self.meta.transfer_return_app.is_some();
        if !caller_alive && !has_return_app {
            // An outbound transfer retired the caller/agent, not the customer;
            // the surviving primary dialog still needs the target's hangup.
            if self.meta.transferred && !self.legs.contains_key(&LegId::from("caller")) {
                // The transferor's BYE may still be in flight, so its dialog
                // cannot identify the surviving customer yet.
                if let Some(dialog_id) = self.meta.connected_callee_dialog_id.clone() {
                    self.pending_hangup.insert(dialog_id);
                }
            }
            // Caller died while the flow was suspended on a bridge/queue —
            // the suspended IVR will never resume, so emit the compensating
            // session_end trace it suppressed at hand-off time.
            if self.meta.ivr_flow_suspended {
                self.meta.ivr_flow_suspended = false;
                self.emit_suspended_flow_session_end(
                    crate::call::app::ivr::provider::SessionEndReason {
                        reason: crate::call::app::ivr::provider::SessionEndTag::UserHangup,
                        detail: None,
                    },
                )
                .await;
                self.complete_suspended_ivr_exec(Err("user_hangup")).await;
            }
            self.meta.pending_transfer = None;
            return CommandResult::success();
        }

        // A supervisor takeover intentionally ended the agent (B) leg — the
        // customer stays alive in the takeover conference with the supervisor,
        // so the regular B-leg-disconnect cascade (return app / caller hangup)
        // must not run.
        if self.meta.supervisor_takeover_active {
            info!(session_id = %self.id,
                "B-leg ended by supervisor takeover; keeping caller in takeover conference"
            );
            return CommandResult::success();
        }

        if self.deliver_pending_transfer_result() {
            return CommandResult::success();
        }

        // 1. CSAT / session hooks take precedence.
        let ctx = self.session_hook_ctx();
        for hook in self.server.session_hooks.iter() {
            if hook.on_agent_disconnected(&ctx, &*self.app_runtime).await {
                return CommandResult::success();
            }
        }

        // 2. Return app from CallMeta.
        if let Some(mut spec) = self.meta.transfer_return_app.take() {
            info!(session_id = %self.id,
                app = %spec.app_name,
                "B‑leg disconnected; starting return app"
            );
            // Replay DTMF captured during the bridge into the return IVR's
            // params so the resumed flow (and its step provider) can see the
            // keys the caller pressed while the bridge owned the media.
            let digits: Vec<String> = std::mem::take(&mut *self.bridge_dtmf_digits.lock());
            // Consume the bridge-close snapshot unconditionally so it can
            // never leak into an unrelated later return (CSAT / agent
            // disconnect with no bridge in between).
            let resumed_bridge_ctx = self.resumed_bridge_ctx.lock().take();
            if spec.app_name == "ivr"
                && let Some(obj) = spec.params.as_object_mut()
            {
                let ivr_params = obj
                    .entry("ivr_params")
                    .or_insert_with(|| serde_json::json!({}));
                if let Some(ip) = ivr_params.as_object_mut() {
                    if !digits.is_empty() {
                        ip.insert(
                            "bridge_dtmf_digits".to_string(),
                            serde_json::Value::String(digits.join(",")),
                        );
                    }
                    // Originating bridge-step context (serialized —
                    // `with_ivr_params` keeps string values only): attached
                    // on EVERY bridge return, not just digit-carrying ones —
                    // a no-digit resume needs it to self-describe
                    // (`resume_from_step_id` in the provider request) so the
                    // provider can continue the flow instead of re-entering
                    // it. Snapshot taken at `VoipBridgeClosed`, consumed here.
                    if let Some(ctx) = resumed_bridge_ctx
                        && let Ok(s) = serde_json::to_string(&ctx)
                    {
                        ip.insert("bridge_step_ctx".to_string(), serde_json::Value::String(s));
                    }
                }
            }
            self.bridge.clear();
            let label = format!("Return app '{}'", spec.app_name);
            match self
                .ensure_app_running(&spec.app_name, Some(spec.params), &label)
                .await
            {
                Ok(()) => {
                    // Flow resumed — the successor app owns the lifecycle now.
                    self.bind_suspended_ivr_exec_to_current_app().await;
                    self.meta.ivr_flow_suspended = false;
                    return CommandResult::success();
                }
                Err(e) => {
                    warn!(session_id = %self.id,
                        app = %spec.app_name,
                        error = %e,
                        "Failed to start return app; falling through to hangup"
                    );
                    if self.meta.ivr_flow_suspended {
                        self.meta.ivr_flow_suspended = false;
                        self.emit_suspended_flow_session_end(
                            crate::call::app::ivr::provider::SessionEndReason {
                                reason: crate::call::app::ivr::provider::SessionEndTag::Error,
                                detail: Some(e.to_string()),
                            },
                        )
                        .await;
                        self.complete_suspended_ivr_exec(Err("return_app_start_failed"))
                            .await;
                    }
                }
            }
        }

        // 3. Neither hook nor return app — hang up the surviving primary
        // dialog (the caller when alive; the transferred customer otherwise).
        let hangup_dialog = if caller_alive {
            self.caller_dialog_id()
        } else {
            self.meta
                .connected_callee_dialog_id
                .clone()
                .unwrap_or_else(|| self.caller_dialog_id())
        };
        self.pending_hangup.insert(hangup_dialog);
        CommandResult::success()
    }

    pub(super) fn take_suspended_jump_trace(&self) -> Option<crate::rwi::IvrStepTrace> {
        self.extensions
            .write()
            .remove::<crate::call::app::ivr::executor::SuspendedJumpTrace>()
            .map(|trace| trace.0)
    }

    /// Session-facing wrapper for [`super::util::emit_suspended_flow_session_end`]
    /// (see there for the exactly-one-session_end contract).
    pub(crate) async fn emit_suspended_flow_session_end(
        &self,
        end_reason: crate::call::app::ivr::provider::SessionEndReason,
    ) {
        // Resolve the SUSPENDED execution's identity from the executor's
        // stash (written at hand-off, cleared by the successor's on_enter) so
        // the compensating trace keys to the ORIGINAL execution even if a
        // successor has since started. Unknown → the field is omitted; it is
        // never taken from the active invocation or from `extra`.
        let suspended_execution_id = self
            .app_runtime
            .app_context()
            .and_then(|ctx| {
                ctx.get_var(crate::call::app::ivr::executor::IVR_SUSPENDED_EXECUTION_ID_KEY)
            })
            .and_then(|v| v.parse::<u64>().ok());
        let jump_trace = self.take_suspended_jump_trace();
        super::util::emit_suspended_flow_session_end(
            &self.context.session_id,
            &self.context.original_caller,
            &self.context.original_callee,
            &self.server.rwi_gateway,
            &self.bridge_trace_context,
            super::util::trace_sip_headers(&self.app_runtime).await,
            end_reason,
            suspended_execution_id,
            jump_trace,
        );
    }

    pub(crate) fn deliver_pending_transfer_result(&mut self) -> bool {
        let caller_alive = !self
            .caller_dialog
            .as_ref()
            .is_none_or(|dialog| dialog.state().is_terminated());
        if !caller_alive {
            self.meta.pending_transfer = None;
            return false;
        }
        let Some(pending) = self.meta.pending_transfer.take() else {
            return false;
        };
        let outcome = pending.outcome;
        if matches!(
            outcome,
            crate::call::domain::TransferOutcome::TargetEnded | crate::call::domain::TransferOutcome::MaxDuration
        ) {
            self.bridge.clear();
        }
        self.app_event_bridge
            .send_app_event(crate::call::app::ControllerEvent::TransferResult(outcome))
    }

    /// Send a SIP INFO request to the dialog identified by the given leg.
    /// Supports `leg_id = "caller"` (the inbound caller dialog) and
    /// `leg_id = "callee"` (the connected callee dialog).
    async fn handle_send_info(
        &self,
        leg_id: LegId,
        content_type: String,
        body: Vec<u8>,
    ) -> Result<()> {
        let leg_id = if leg_id.as_str() == "callee" {
            self.resolve_transfer_leg()
        } else {
            leg_id
        };
        self.send_info_to_leg(leg_id, content_type, body, true).await
    }

    async fn send_info_to_leg(
        &self,
        leg_id: LegId,
        content_type: String,
        body: Vec<u8>,
        allow_connected_alias: bool,
    ) -> Result<()> {
        let dialog_id = self
            .legs
            .get_dialog(&leg_id)
            .map(|dialog| dialog.id())
            .or_else(|| match leg_id.as_str() {
                "caller" => self.caller_dialog.as_ref().map(|_| self.caller_dialog_id()),
                "callee" if allow_connected_alias => self.meta.connected_callee_dialog_id.clone(),
                _ => None,
            });

        let Some(dialog_id) = dialog_id else {
            warn!(session_id = %self.id,
                session_id = %self.context.session_id,
                leg_id = %leg_id.0,
                "SendInfo: no dialog found for leg"
            );
            return Err(anyhow::anyhow!("No dialog found for leg: {}", leg_id));
        };

        let Some(dlg) = self.server.dialog_layer.get_dialog(&dialog_id) else {
            warn!(session_id = %self.id,
                session_id = %self.context.session_id,
                dialog_id = %dialog_id,
                "SendInfo: dialog not found"
            );
            return Err(anyhow::anyhow!("Dialog not found: {}", dialog_id));
        };

        let headers = vec![rsipstack::sip::Header::ContentType(
            rsipstack::sip::headers::ContentType::from(content_type.as_str()),
        )];

        info!(session_id = %self.id,
            session_id = %self.context.session_id,
            leg_id = %leg_id.0,
            content_type = %content_type,
            body_len = body.len(),
            "Sending SIP INFO via SendInfo command"
        );

        Self::send_info_to_dialog(&dlg, headers, body).await
    }

    pub(super) async fn handle_hangup(&mut self, cmd: &HangupCommand) -> CommandResult {
        self.meta.pending_transfer = None;
        // Kill any external (voip/realtime) bridge — media tasks must not
        // outlive the call.
        self.teardown_external_bridge("call hangup");
        let cascade = &cmd.cascade;

        // Record the system hangup reason (e.g. RtpTimeout from the RTP
        // inactivity watchdog) unless a more specific reason has already been
        // established by dialog signalling (ByCaller / ByCallee / etc.). This
        // is the only place an explicit command reason reaches the CDR.
        if cmd.reason.is_some() && self.meta.hangup_reason.is_none() {
            self.meta.hangup_reason = cmd.reason.clone();
        }
        if cmd.trace_detail.is_some() && self.meta.hangup_trace_detail.is_none() {
            self.meta.hangup_trace_detail = cmd.trace_detail.clone();
        }

        // RTP-inactivity watchdog: surface exactly which side went silent in
        // the call trace and CDR metadata. Recorded unconditionally (even when
        // a higher-level reason like an IVR end won the CDR `hangup_reason`)
        // so the RTP timeout is never lost from the diagnostic timeline.
        if cmd.reason == Some(crate::callrecord::CallRecordHangupReason::RtpTimeout) {
            self.meta.rtp_timeout_fired = true;
            if self.meta.error_code.is_none() {
                self.meta.error_code = Some(&crate::proxy::proxy_call::error_catalog::RTP_TIMEOUT);
            }
            if let Some(side) = cmd.rtp_timeout_side {
                if self.meta.rtp_timeout_side.is_none() {
                    self.meta.rtp_timeout_side = Some(side);
                    self.meta.rtp_timeout_leg = Some(self.rtp_timeout_leg_label(side));
                }
            }
            let side_str = match self.meta.rtp_timeout_side {
                Some(crate::call::domain::RtpTimeoutSide::Caller) => "caller",
                Some(crate::call::domain::RtpTimeoutSide::Callee) => "callee",
                None => "unknown",
            };
            let leg_label = self
                .meta
                .rtp_timeout_leg
                .clone()
                .unwrap_or_else(|| "unknown leg".to_string());
            let detail = serde_json::json!({
                "side": side_str,
                "leg": leg_label,
            });
            self.record_trace(
                crate::call_errors::TraceEvent::new(
                    crate::call_errors::TraceKind::RtpTimeout,
                    format!("RTP inactivity timeout: no media from {}", leg_label),
                )
                .severity(crate::call_errors::ErrSeverity::Warn)
                .code(crate::proxy::proxy_call::error_catalog::RTP_TIMEOUT.code)
                .detail(detail),
            );
        }

        let mut ended_legs: Vec<LegId> = Vec::new();
        for leg in self.legs.values_mut() {
            let should_hangup = match cascade {
                HangupCascade::All => true,
                HangupCascade::None => false,
                HangupCascade::AllExcept(exclude) => !exclude.contains(&leg.id),
                HangupCascade::Other => true,
            };

            if should_hangup {
                if leg.state != LegState::Ended {
                    leg.state = LegState::Ended;
                }
                ended_legs.push(leg.id.clone());
            }
        }

        // Queue the SIP BYE(s) for the main loop's pending_hangup drain;
        // without this the cancel token only fires a 3s shutdown drain (or
        // never, when the remote hangs up first). Include legs already marked
        // Ended: a conference-detached peer's remote still needs the BYE.
        for leg_id in &ended_legs {
            if let Some(dialog) = self.legs.get_dialog(leg_id)
                && !dialog.state().is_terminated()
            {
                self.pending_hangup.insert(dialog.id());
            }
        }
        // The caller dialog is tracked on the session (not necessarily via
        // the leg registry) — queue it too when the caller leg ended. For
        // UAC sessions the caller dialog id falls back to the primary callee
        // dialog, which is the correct BYE target as well.
        if ended_legs.iter().any(|id| id.0 == "caller")
            || self.legs.values().all(|leg| leg.state == LegState::Ended)
        {
            self.pending_hangup.insert(self.caller_dialog_id());
        }

        self.sync_state();
        // Apply the cascade first: All marks the caller Ended, while a
        // hangup that leaves the caller alive must preserve the session.
        if self
            .legs
            .get(&LegId::from("caller"))
            .is_some_and(|leg| leg.state != LegState::Ended)
        {
            return CommandResult::success();
        }
        self.bridge.clear();

        if let Some(jump) = self.pending_customer_transfer_release.take().and_then(|pending| pending.routed_jump) {
            self.release_routed_jump_hints(jump).await;
        }

        // Compensating session_end: an IVR flow suspended on a resumable
        // hand-off (bridge/queue return pending) dies with the session when
        // the caller hangs up before the return app runs — emit the
        // session_end trace its executor suppressed (exactly-once contract).
        if self.meta.ivr_flow_suspended {
            self.meta.ivr_flow_suspended = false;
            let end_reason = super::util::map_suspended_flow_end(cmd.reason.as_ref());
            let result_reason = match &end_reason.reason {
                crate::call::app::ivr::provider::SessionEndTag::UserHangup => "user_hangup",
                crate::call::app::ivr::provider::SessionEndTag::Timeout => "timeout",
                _ => "hangup",
            };
            self.emit_suspended_flow_session_end(end_reason).await;
            self.complete_suspended_ivr_exec(Err(result_reason)).await;
        }

        if self.app_runtime.is_running() {
            let reason_str = cmd.reason.as_ref().map(|r| r.to_string());
            if let Err(e) = self.app_runtime.stop_app(reason_str).await {
                error!(session_id = %self.id, error = %e, "Failed to stop app during hangup");
            }
        }

        self.cancel_token.cancel();

        CommandResult::success()
    }

    /// Leg-scoped `call_hangup` — fires ONLY for a leg exit the session
    /// survives:
    /// * mid-session leg exit (setup failure, remote/local BYE on a dial
    ///   leg, REFER or conference detach),
    /// * an in-setup leg CANCELLED by the app — queue ring timeout /
    ///   stage switch / superseded parallel dial (`handle_remove_leg`
    ///   forwards the `LegRemove` reason; consumers read it as the miss
    ///   signal: `ring_timeout` = the agent never picked up).
    /// Legs ended by the session teardown cascade emit nothing HERE (the
    /// cancel gate below): established CC-role legs (agent / consult /
    /// transfer) still registered at teardown get their leg-scoped hangup
    /// from `cleanup()` instead — emitted right BEFORE the session-scoped
    /// event, with the same reason / `hangup_by` / duration so consumers
    /// filtering `leg_role == "agent"` see the agent leg's teardown without
    /// a contradictory duplicate racing the authoritative session event.
    /// Plain caller/callee legs keep the historical behavior: the session
    /// event is their only teardown record.
    ///
    /// `reason` contract (see the `LegEnded`/`LegFailed` producers): the
    /// dynamic-leg dialog monitor only produces `"UasBye"`/`"UacBye"` for an
    /// ESTABLISHED dialog's BYE termination; every other value is a setup
    /// failure whose leg never carried media. On dial/consult legs WE are the
    /// UAC, so `UasBye` = the remote party hung up and `UacBye` = we tore the
    /// leg down ourselves.
    pub(super) fn emit_rwi_leg_hangup(&self, id: &LegId, reason: Option<String>) {
        // A teardown consequence: the session-scoped `call_hangup` (with
        // `hangup_by` + `duration_secs`) tells the whole story — and
        // `cleanup()` additionally emits leg-scoped events for established
        // CC-role legs before it.
        if self.cancel_token.is_cancelled() {
            return;
        }
        self.remove_local_three_way_member(id, "third_party_left");
        let sip_status = reason
            .as_deref()
            .and_then(|r| r.strip_prefix("Rejected with "))
            .and_then(|s| s.parse().ok());
        let queue_name = self.meta.queue_name.clone();
        let has_resolved_agent = self.pinned_agent_id().is_some();
        // Attribution only where it is known with certainty, and LEG-LOCAL:
        // on a dynamic dial leg WE are the UAC, so `UasBye` = the leg's
        // REMOTE party hung up. Who that remote is depends on the leg's own
        // role — a queue-dispatched / registered-agent leg (`leg_role ==
        // "agent"`) has the AGENT on the remote end, so a remote BYE is the
        // agent hanging up; any other dial leg (consult to an external
        // expert, transfer target, second customer leg) has a non-agent
        // remote, and its hangup must not be labeled "agent" just because
        // the session carries CC context. A local BYE (`UacBye`) is the
        // system's doing. Setup failures claim NO initiator — the
        // queue_agent_no_answer/rejected events (leg_role "agent") already
        // describe them, and labeling a never-connected dial as "agent hung
        // up" would corrupt hangup-initiator analytics. (The session's
        // first-BYE side stamp, `meta.hangup_by_side`, deliberately does NOT
        // participate here: it describes the SESSION's first terminal BYE,
        // which may belong to a different dialog than the leg reporting now.)
        let hangup_by = match reason.as_deref() {
            Some("UasBye") => {
                // RAW agent check (not `leg_role_of`): hangup_by answers "WHO
                // hung up", which stays true for a home-proxy-routed agent leg
                // even though this node suppresses the leg_role field — the
                // remote BYE is still relayed by the agent's home node.
                let initiator = if self
                    .legs
                    .get(&id)
                    .is_some_and(|leg| leg.agent_id.is_some())
                {
                    "agent"
                } else {
                    "callee"
                };
                Some(normalize_call_hangup_by(
                    initiator,
                    queue_name.as_deref(),
                    has_resolved_agent,
                    None,
                ))
            }
            Some("UacBye") => Some("system".to_string()),
            _ => None,
        };
        // Talk time exists only for a dialog that was established: a setup
        // failure (including a re-dial after the session was answered) must
        // not inherit the session's answer time.
        let duration_secs = if matches!(reason.as_deref(), Some("UasBye") | Some("UacBye")) {
            self.meta.answer_time.map(|t| t.elapsed().as_secs())
        } else {
            None
        };
        let leg_role = self.leg_role_of(id.as_str());
        if self
            .meta
            .child_leg_role
            .as_ref()
            .is_some_and(|role| leg_role.as_ref() == Some(role))
        {
            // Latch the report: the session-level teardown must not re-claim
            // the role (the leg is reported here and removed).
            self.child_role_hangup_reported
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.emit_typed_rwi_event(&crate::rwi::CallHangup {
            scope: crate::rwi::CallHangupScope::Leg,
            call_id: self.context.session_id.clone(),
            leg_id: Some(id.to_string()),
            // Child-leg session: the callee slot IS the agent dialog — its
            // teardown carries the declared role (positional "callee" lost
            // the agent attribution, s17 A1); the dispatcher-hop caller leg
            // keeps its positional role (one agent teardown, not two).
            leg_role,
            reason,
            sip_status,
            hangup_by,
            duration_secs,
        });
    }

    pub(crate) fn update_leg_state(&mut self, leg_id: &LegId, new_state: LegState) -> bool {
        if let Some(leg) = self.legs.get_mut(leg_id) {
            let was_hold = leg.state == LegState::Hold;
            let changed = leg.state != new_state;
            leg.state = new_state;
            if changed {
                if matches!(new_state, LegState::Connected) {
                    self.any_leg_reached_connected = true;
                }
                match new_state {
                    LegState::Ringing | LegState::EarlyMedia => {
                        // Mutable borrow of `leg` ends here.
                        let leg_agent_id = leg.agent_id.clone();
                        self.emit_call_ringing(
                            Some(leg_id.to_string()),
                            new_state == LegState::EarlyMedia,
                            leg_agent_id,
                        );
                    }
                    // Per-leg `call_answered` — the dual of `call_ringing`
                    // above: EVERY leg answer carries its own leg identity
                    // (caller pickup under a queue/IVR app, direct-answer
                    // callee, queue-dispatched agent, consult / transfer
                    // target). A Hold → Connected resume is NOT an answer —
                    // `call_unheld` already describes it. The session-scoped
                    // duplicate (`leg_id: None`) still fires exactly once
                    // from the dedicated emit sites — accept_call (direct
                    // answer), the queue-agent connect branch — and is
                    // DEPRECATED for removal next version.
                    LegState::Connected => {
                        if !was_hold {
                            self.emit_typed_rwi_event(&crate::rwi::CallAnswered {
                                leg_id: Some(leg_id.to_string()),
                                // Child-leg session (cluster-dispatched queue
                                // agent / consult / transfer): the callee slot
                                // IS the agent dialog — its answer carries the
                                // declared role (positional "callee" here made
                                // consumers filtering leg_role="agent" lose
                                // answered, s17 A1/A10). The dispatcher-hop
                                // caller leg keeps its positional role — one
                                // agent answer, not two. Non-child sessions:
                                // unchanged.
                                leg_role: self.leg_role_of(leg_id.as_str()),
                                call_id: self.context.session_id.clone(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            if let Some(peer) = self.media_leg(leg_id) {
                match new_state {
                    LegState::Hold => {
                        peer.pause_rtp_timeout();
                        peer.set_ingress_quiet_expected(true);
                    }
                    LegState::Connected => peer.resume_rtp_timeout(),
                    _ => {}
                }
            }
            self.sync_state();
            true
        } else {
            // Leg does not exist — do NOT silently create a phantom leg.
            // Returning false lets callers (e.g. the Answer command handler)
            // surface an explicit failure instead of reporting a silent success.
            // Callers that genuinely need a new leg must insert it explicitly first
            // (see e.g. handle_add_leg which inserts before updating state).
            debug!(session_id = %self.id,
                leg_id = %leg_id,
                "update_leg_state: leg not found, refusing to create phantom leg"
            );
            false
        }
    }

    /// Snapshot the current state of a leg (for transition detection), or
    /// `None` if the leg does not exist yet.
    fn leg_prev_state(&self, leg_id: &LegId) -> Option<LegState> {
        self.legs.get(leg_id).map(|leg| leg.state)
    }

    /// Fire `on_call_held` / `on_call_unheld` session hooks and emit the core
    /// `call_held` / `call_unheld` events when a leg transitions to/from
    /// [`LegState::Hold`].
    ///
    /// This centralizes hold detection so it works regardless of whether the
    /// transition is caused by an explicit `CallCommand::Hold/Unhold` or by an
    /// inbound re-INVITE carrying `sendonly`/`inactive` (or back to
    /// `sendrecv`). No-op when there is no transition.
    async fn fire_hold_transition_hooks(
        &mut self,
        leg_id: &LegId,
        prev: Option<LegState>,
        new: LegState,
    ) {
        let entered_hold = !matches!(prev, Some(LegState::Hold)) && new == LegState::Hold;
        let left_hold = matches!(prev, Some(LegState::Hold)) && new != LegState::Hold;
        if !entered_hold && !left_hold {
            return;
        }
        if entered_hold {
            self.record_trace(
                crate::call_errors::TraceEvent::new(
                    crate::call_errors::TraceKind::Hold,
                    format!("Leg {} placed on hold", leg_id),
                )
                .severity(crate::call_errors::ErrSeverity::Info),
            );
        } else {
            self.record_trace(
                crate::call_errors::TraceEvent::new(
                    crate::call_errors::TraceKind::Resume,
                    format!("Leg {} resumed from hold", leg_id),
                )
                .severity(crate::call_errors::ErrSeverity::Info),
            );
        }
        if self.notify_mirror_hold_owner(leg_id, entered_hold) {
            return;
        }
        let ctx = self.session_hook_ctx();
        let leg_id_str = leg_id.to_string();
        for hook in self.server.session_hooks.iter() {
            if entered_hold {
                hook.on_call_held(&ctx, &leg_id_str).await;
            } else {
                hook.on_call_unheld(&ctx, &leg_id_str).await;
            }
        }
        // Core hold/unheld events (agent attribution comes from the meta
        // already published at ringing/connected time). Child-leg session:
        // the callee slot (the agent dialog) carries the declared role on
        // hold/unheld; the dispatcher-hop caller leg keeps its positional
        // role (same scoping as answered/hangup).
        if entered_hold {
            self.emit_typed_rwi_event(&crate::rwi::CallHeld {
                leg_role: self.leg_role_of(&leg_id_str),
                call_id: ctx.session_id.clone(),
                leg_id: leg_id_str,
            });
        } else {
            self.emit_typed_rwi_event(&crate::rwi::CallUnheld {
                leg_role: self.leg_role_of(&leg_id_str),
                call_id: ctx.session_id.clone(),
                leg_id: leg_id_str,
            });
        }
    }

    /// Mirror transitions are visible to the local controlling socket. The
    /// registration node still owns webhook publication and session hooks.
    fn notify_mirror_hold_owner(&self, leg_id: &LegId, held: bool) -> bool {
        if !self.legs.get(leg_id).is_some_and(|leg| leg.remote_registered) {
            return false;
        }
        if let Some(gateway) = &self.server.rwi_gateway {
            let gateway = gateway.read();
            let call_id = self.context.session_id.clone();
            let leg_id = leg_id.to_string();
            if held {
                gateway.send_to_owner_socket(&crate::rwi::CallHeld {
                    call_id,
                    leg_id,
                    leg_role: None,
                });
            } else {
                gateway.send_to_owner_socket(&crate::rwi::CallUnheld {
                    call_id,
                    leg_id,
                    leg_role: None,
                });
            }
        }
        true
    }

    /// Emit a typed call lifecycle event via the new generic gateway API.
    /// Transcript-family events (started/segment/final/error/ended) also fan
    /// out to context subscribers: any RWI session that subscribed to the
    /// call id mirrors the stream alongside the owner. Owner delivery and
    /// cache/webhook behavior are unchanged (single dispatch pass).
    /// (0.5.1 deviation: main's `refresh_rwi_meta()` pre-step is omitted —
    /// the typed event-sections machinery it feeds does not exist here yet.)
    pub(crate) fn emit_transcript_rwi_event<E: crate::rwi::RwiEventSpec>(&self, event: &E) {
        if let Some(ref gw) = self.server.rwi_gateway {
            let g = gw.read();
            g.send_to_owner_and_fan_out(event);
        }
    }

    pub(crate) fn emit_typed_rwi_event<E: crate::rwi::RwiEventSpec>(&self, event: &E) {
        // Merge retrieve bookkeeping (see `MergeResumeMark`), ahead of the
        // gateway guard: the helpers take their own read.
        let merge_resume = match E::TYPE {
            // The retrieve of an announced client-local merge reports its
            // reason; the mark is spent by this one event.
            "call_unheld" => event.call_id().and_then(|id| self.take_merge_resume_mark(id)),
            // A held leg precedes every later retrieve, so a merge announced
            // before it is not what that retrieve belongs to.
            "call_held" => {
                if let Some(id) = event.call_id() {
                    self.set_merge_resume_mark(id, None);
                }
                None
            }
            _ => None,
        };
        // A committed seat-transfer release rides ONLY the transferor leg's
        // own leg-scoped `call_hangup` — never the session-scoped teardown,
        // other legs', or the whole-call event. Consumed once.
        let seat_release = if E::TYPE == "call_hangup" {
            let probe = crate::rwi::RwiEvent::from_spec(event, None);
            let scope_leg = probe.payload.get("scope").and_then(serde_json::Value::as_str) == Some("leg");
            if scope_leg {
                let leg_id = probe.payload.get("leg_id").and_then(serde_json::Value::as_str);
                self.take_pending_seat_release(leg_id)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(ref gw) = self.server.rwi_gateway {
            let g = gw.read();
            let retained = self.retained_transfer.as_ref().filter(|_| {
                matches!(E::TYPE, "call_held" | "call_unheld" | "call_hangup")
            });
            let peer_dialog = self.consultation_peer_dialog_id.as_deref().filter(|_| {
                matches!(E::TYPE, "call_answered" | "call_hangup" | "call_transfer_retained")
            });
            // Post-merge marker (2026-12-08 vendor feedback P1-1): after a
            // local-3-way merge, the chairman-side consult release facts —
            // origin `released` and the chairman leg's `call_hangup` — carry
            // `consult_released_at_merge=true`; the consumer suppresses them
            // as duplicates of the merge-edge release (the consulted seat's
            // own real release stays unmarked). The name states the reason
            // it is suppressible, not who mixes — a server-mixed merge
            // reuses it unchanged.
            let merged_marker = self.local_three_way_merged.load(std::sync::atomic::Ordering::SeqCst)
                && matches!(E::TYPE, "call_hangup" | "call_consultation_origin");
            if merged_marker || retained.is_some() || peer_dialog.is_some() || merge_resume.is_some() || seat_release.is_some() {
                let mut flat = crate::rwi::RwiEvent::from_spec(event, None);
                let leg_id = flat
                    .payload
                    .get("leg_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                if merged_marker
                    && (leg_id.as_deref().is_none_or(|id| id == "caller")
                        || flat.payload.get("scope").and_then(|v| v.as_str()) == Some("call"))
                {
                    if let Some(obj) = flat.payload.as_object_mut() {
                        obj.insert("consult_released_at_merge".into(), serde_json::Value::Bool(true));
                    }
                }
                if flat.payload["leg_role"] == "agent" {
                    let peer_dialog =
                        peer_dialog.filter(|_| leg_id.as_deref().is_none_or(|id| id == "callee"));
                    let retained = retained.filter(|(leg, _)| leg_id.is_none_or(|id| id == leg.as_str()));
                    if let Some(dialog) = peer_dialog {
                        flat.payload["consultation_peer_dialog_id"] = serde_json::json!(dialog);
                        flat.payload["consult_parent_session_id"] =
                            serde_json::json!(self.meta.consult_parent_session_id);
                        flat.payload["consult_session_id"] =
                            serde_json::json!(self.meta.consult_session_id);
                    }
                    if let Some((_, retained)) = retained {
                        // Snapshot before caching so old consultation events do
                        // not acquire this state when replayed after the handoff.
                        flat.payload["retained_transfer"] = serde_json::json!(retained);
                    }
                }
                if let Some(mark) = merge_resume {
                    // Mode-independent merge retrieve facts: a server-mixed
                    // merge reports the very same names.
                    flat.payload["unhold_reason"] = serde_json::json!("conference_merge");
                    flat.payload["merge_consult_session_id"] =
                        serde_json::json!(mark.consult_session_id);
                    flat.payload["media_resumed_at"] =
                        serde_json::json!(chrono::Utc::now().to_rfc3339());
                    flat.payload["conference_mode"] = serde_json::json!("client_local");
                }
                if let Some(release) = seat_release {
                    flat.payload["seat_transfer_release"] = serde_json::json!(release);
                }
                g.send_flat_to_owner(&flat);
                return;
            }
            g.send_to_owner(event);
        }
    }

    /// Header names the SIP stack manages itself on every outbound INVITE
    /// (or that are REGISTER-dialog semantics). The registrar stores nearly
    /// the full REGISTER header set on the location, so without this filter
    /// those captured headers leak into a new leg's INVITE and duplicate
    /// the stack-generated ones (e.g. Contact ×3, User-Agent ×3).
    const LEG_INVITE_BLOCKED_HEADERS: &[&str] = &[
        "Via",
        "From",
        "To",
        "Call-ID",
        "CSeq",
        "Contact",
        "Route",
        "Record-Route",
        "Authorization",
        "Proxy-Authorization",
        "User-Agent",
        "Allow",
        "Supported",
        "Expires",
        "Min-Expires",
        "Path",
        "Service-Route",
        "Max-Forwards",
        "Session-Expires",
        "Min-SE",
        "Session-ID",
        // Compact forms of stack-managed SIP headers.
        "v",
        "f",
        "t",
        "i",
        "m",
        "l",
        "c",
        "e",
        "k",
    ];

    fn is_leg_invite_header_name_allowed(name: &str) -> bool {
        if name
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("Content-"))
        {
            return false;
        }
        !Self::LEG_INVITE_BLOCKED_HEADERS
            .iter()
            .any(|excluded| name.eq_ignore_ascii_case(excluded))
    }

    fn is_leg_invite_header_allowed(header: &rsipstack::sip::Header) -> bool {
        Self::is_leg_invite_header_name_allowed(header.name())
    }

    fn validate_transfer_headers(
        headers: &HashMap<String, String>,
    ) -> Result<Vec<(String, String)>, String> {
        let mut validated = Vec::with_capacity(headers.len());
        let mut seen = HashSet::with_capacity(headers.len());
        for (name, value) in headers {
            if !Self::is_sip_token(name) {
                return Err("invalid SIP header name".to_string());
            }
            if !Self::is_leg_invite_header_name_allowed(name) {
                return Err("SIP stack-managed header is not allowed".to_string());
            }
            if value.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | 0)) {
                return Err("invalid control character in SIP header value".to_string());
            }
            if !seen.insert(name.to_ascii_lowercase()) {
                return Err("duplicate SIP header name".to_string());
            }
            validated.push((name.clone(), value.clone()));
        }
        validated.sort_by(|left, right| {
            left.0
                .to_ascii_lowercase()
                .cmp(&right.0.to_ascii_lowercase())
        });
        Ok(validated)
    }

    fn is_sip_token(value: &str) -> bool {
        !value.is_empty()
            && value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(
                        byte,
                        b'-' | b'.' | b'!' | b'%' | b'*' | b'_' | b'+' | b'`' | b'\'' | b'~'
                    )
            })
    }

    /// Merge caller-supplied INVITE headers over location-derived headers
    /// (see `handle_add_leg`). Both sets are filtered against
    /// [`Self::LEG_INVITE_BLOCKED_HEADERS`]; the merge dedupes by name with
    /// caller (queue-enricher) headers first so they win.
    pub(crate) fn merge_leg_invite_headers(
        caller_headers: Vec<rsipstack::sip::Header>,
        location_headers: Option<Vec<rsipstack::sip::Header>>,
    ) -> Option<Vec<rsipstack::sip::Header>> {
        if caller_headers.is_empty() {
            return location_headers.map(|headers| {
                headers
                    .into_iter()
                    .filter(Self::is_leg_invite_header_allowed)
                    .collect::<Vec<_>>()
            });
        }
        let mut merged: Vec<rsipstack::sip::Header> = Vec::new();
        for header in caller_headers
            .into_iter()
            .chain(location_headers.into_iter().flatten())
            .filter(Self::is_leg_invite_header_allowed)
        {
            if merged
                .iter()
                .any(|existing| existing.name().eq_ignore_ascii_case(header.name()))
            {
                continue;
            }
            merged.push(header);
        }
        Some(merged)
    }

    async fn handle_add_leg(
        &mut self,
        target: String,
        leg_id: Option<LegId>,
        headers: Vec<rsipstack::sip::Header>,
        source_leg: Option<LegId>,
        purpose: Option<crate::call::domain::LegPurpose>,
    ) -> Result<LegId> {
        let leg_id = leg_id.unwrap_or_else(|| LegId::new(format!("leg-{}", uuid::Uuid::new_v4())));
        let outcome = self
            .handle_add_leg_inner(target, Some(leg_id.clone()), headers, source_leg, purpose)
            .await;
        match outcome {
            Ok(id) => Ok(id),
            Err(e) => {
                self.emit_rwi_leg_hangup(&leg_id, Some(e.to_string()));
                let in_queue = self.in_queue_context();
                let kind = if in_queue {
                    crate::call_errors::TraceKind::Queue
                } else {
                    crate::call_errors::TraceKind::Transfer
                };
                self.record_trace(
                    crate::call_errors::TraceEvent::new(
                        kind,
                        format!("Failed to add SIP leg: {}", e),
                    )
                    .severity(crate::call_errors::ErrSeverity::Error),
                );
                Err(e)
            }
        }
    }

    /// Add a new leg to the session dynamically.
    async fn handle_add_leg_inner(
        &mut self,
        target: String,
        leg_id: Option<LegId>,
        headers: Vec<rsipstack::sip::Header>,
        source_leg: Option<LegId>,
        purpose: Option<crate::call::domain::LegPurpose>,
    ) -> Result<LegId> {
        self.add_leg_body(target, leg_id, headers, source_leg, purpose, None, None)
            .await
    }

    /// Add a leg against an ALREADY-RESOLVED dial location. The
    /// customer-anchored blind transfer pre-routes its target through
    /// [`SipSession::route_transfer_target_leg`] — queue/application route
    /// results hand off in-session, so the leg is dialed only for the dial
    /// outcome and must NOT run a second routing pass here (double-routing
    /// would re-acquire the concurrency holds/leases carried in the hints).
    pub(super) async fn handle_add_leg_routed(
        &mut self,
        target: String,
        leg_id: Option<LegId>,
        headers: Vec<rsipstack::sip::Header>,
        source_leg: Option<LegId>,
        agent_id: Option<String>,
        location: crate::call::Location,
        caller_override: Option<rsipstack::sip::Uri>,
    ) -> Result<LegId> {
        let purpose = agent_id
            .as_ref()
            .map(|_| crate::call::domain::LegPurpose::Agent);
        self.add_leg_body(
            target,
            leg_id,
            headers,
            source_leg,
            purpose,
            Some((location, agent_id, caller_override)),
            None,
        )
        .await
    }

    /// Shared dynamic-leg dial body. `pre_resolved` skips target resolution
    /// (see [`Self::handle_add_leg_routed`]).
    async fn add_leg_body(
        &mut self,
        target: String,
        leg_id: Option<LegId>,
        headers: Vec<rsipstack::sip::Header>,
        source_leg: Option<LegId>,
        purpose: Option<crate::call::domain::LegPurpose>,
        pre_resolved: Option<(crate::call::Location, Option<String>, Option<rsipstack::sip::Uri>)>,
        recovery_deadline: Option<tokio::time::Instant>,
    ) -> Result<LegId> {
        let new_leg_id =
            leg_id.unwrap_or_else(|| LegId::new(format!("leg-{}", uuid::Uuid::new_v4())));

        info!(session_id = %self.id,
            %new_leg_id,
            %target,
            "Adding new SIP leg to session"
        );

        if let Some(source) = source_leg.as_ref() {
            self.require_leg(source)?;
        }
        if self
            .legs
            .get(&new_leg_id)
            .is_some_and(|leg| leg.state != LegState::Ended)
        {
            return Err(anyhow!("Leg already exists: {}", new_leg_id));
        }

        let (mut location, routed_agent, caller_override) = match pre_resolved {
            Some(routed) => routed,
            None => (self.resolve_add_leg_location(&target).await?, None, None),
        };

        // REFER has no preselected agent. Resolve its registered identity
        // once; queue and consult legs retain their existing ID semantics.
        let is_refer = self.pending_refers.contains_key(&new_leg_id);
        let refer_agent = if is_refer {
            if let Some(registry) = self.server.agent_registry.as_ref() {
                let registered = location.registered_aor.as_ref().map(ToString::to_string);
                registry
                    .find_agent_by_uri(registered.as_deref().unwrap_or(&target))
                    .await
                    .map(|agent| agent.agent_id)
            } else {
                None
            }
        } else {
            None
        };
        let purpose = if refer_agent.is_some() {
            Some(crate::call::domain::LegPurpose::Agent)
        } else {
            purpose
        };

        // Merge caller-supplied INVITE headers (queue location enricher:
        // Call-Info / User-to-User) over any location-derived headers.
        if !headers.is_empty() {
            location.headers = Self::merge_leg_invite_headers(headers, location.headers.take());
        }

        if self.app_runtime.current_app().as_deref() == Some("queue")
            && self.media_leg(&LegId::from("caller")).is_none()
        {
            // Outbound hand-off into the queue (blind transfer whose
            // transferor WAS the caller leg): the caller leg was retired on
            // purpose and the customer survives as the CALLEE media leg —
            // the app's media is already anchored there (waiting music plays
            // to the callee). The caller-leg repair must not abort the agent
            // dispatch (production 2026-11-17: the dispatch died before the
            // INVITE, the agent never rang, and the 30s no-answer pushed the
            // client into a break).
            let caller_retired_by_handoff =
                self.meta.transferred && !self.legs.contains_key(&LegId::from("caller"));
            if !caller_retired_by_handoff {
                self.prepare_app_caller_media_bridge()
                    .await
                    .ok_or_else(|| anyhow!("Queue could not prepare caller media before dialing"))?;
            }
        }

        let mut leg =
            crate::call::domain::Leg::new(new_leg_id.clone()).with_endpoint(target.clone());
        leg.source_leg = source_leg;
        leg.purpose = purpose;
        match purpose {
            Some(crate::call::domain::LegPurpose::Agent) if is_refer => {
                leg.agent_id = refer_agent;
            }
            Some(crate::call::domain::LegPurpose::Agent) if routed_agent.is_some() => {
                leg.agent_id = routed_agent;
            }
            Some(crate::call::domain::LegPurpose::Agent) => {
                // Resolve the DIALED TARGET's own identity against the agent
                // registry first: transfer paths (CC API blind transfer) dial
                // an agent target WITHOUT the session pin pointing at it — the
                // departing agent may still be pinned at this moment. Falls
                // back to the session pin (queue dispatch pins the dialed
                // agent before LegAdd, so behavior there is unchanged).
                let target_agent = match (
                    Self::uri_user_part(target.as_str()),
                    self.server.agent_registry.as_ref(),
                ) {
                    (Some(user), Some(registry)) => registry
                        .get_agent(&user)
                        .await
                        .is_some()
                        .then(|| user.clone()),
                    _ => None,
                };
                leg.agent_id = target_agent.or_else(|| self.pinned_agent_id());
            }
            Some(crate::call::domain::LegPurpose::Consult) => {
                // A consult leg dials target C — do NOT inherit the pinned
                // (B-side) agent attribution and do NOT use `leg_agent_id`
                // (it falls back to the session-pinned agent). Resolve C's
                // own identity against the agent registry only: a registered
                // agent target yields `leg_role: "agent"`, anything else
                // stays `leg_role: "consult"`.
                // dial-time exclusion (production 2026-11-16: 1001 consulted 1002 in
                // wrapup and the wrapup agent got rung): the FIRST dial of a
                // multi-step transfer is the consult — refusing here keeps
                // the break/after-call work agent unrung; the LegAdd failure surfaces
                // to the transferring agent via the CTI API. Non-agent and
                // dispatchable targets pass.
                if let (Some(user), Some(registry)) = (
                    Self::uri_user_part(target.as_str()),
                    self.server.agent_registry.as_ref(),
                ) {
                    if let Some(target_agent_id) = registry.unavailable_transfer_target(&user).await
                    {
                        warn!(
                            session_id = %self.id,
                            target_agent = %target_agent_id,
                            target = %target,
                            "consult target is on break/after-call work — consult refused (consulted agents must not be dialed)"
                        );
                        return Err(anyhow!(
                            "consult target {target_agent_id} is on break or after-call work"
                        ));
                    }
                }
                let target_agent = match (
                    Self::uri_user_part(target.as_str()),
                    self.server.agent_registry.as_ref(),
                ) {
                    (Some(user), Some(registry)) => registry
                        .resolve_dial_target_agent(&user)
                        .await
                        .map(|record| record.agent_id),
                    _ => None,
                };
                leg.agent_id = target_agent;
            }
            None => {}
        }
        // Recheck after asynchronous location and caller-media preparation.
        if recovery_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
            return Err(anyhow!("request_expired"));
        }
        self.legs.insert(new_leg_id.clone(), leg);
        self.update_leg_state(&new_leg_id, LegState::Initializing);
        self.record_leg_event(
            &new_leg_id.0,
            crate::callrecord::LegTimelineEventType::Added,
            None,
            Some(serde_json::json!({ "target": target })),
        );

        // Create peer and initiate INVITE in background
        let initiated = self.initiate_sip_leg_with_deadline(
            &new_leg_id, location, purpose, recovery_deadline, caller_override,
        ).await;
        if let Err(e) = initiated {
            warn!(
                session_id = %self.id,
                error = %e,
                "Failed to initiate SIP leg, cleaning up"
            );
            self.legs.remove(&new_leg_id);
            self.record_leg_event(
                &new_leg_id.0,
                crate::callrecord::LegTimelineEventType::Removed,
                None,
                Some(serde_json::json!({ "reason": "invite_failed", "error": e.to_string() })),
            );
            return Err(e);
        }

        self.update_media_path().await;

        info!(session_id = %self.id,
            %new_leg_id,
            "SIP leg added successfully"
        );
        Ok(new_leg_id)
    }

    /// Resolve a dynamic-leg dial target: normalize bare users against the
    /// selected realm → locator lookup → route table (`route_originated_leg`)
    /// for non-registered targets → known-local-user rejection. Extracted
    /// verbatim from the former inline block in [`Self::add_leg_body`] so the
    /// customer-anchored transfer can substitute its own queue/application-
    /// aware resolution while sharing the dial body.
    async fn resolve_add_leg_location(&mut self, target: &str) -> Result<crate::call::Location> {
        // Normalize bare-user targets ("1002") with the selected realm —
        // same normalization the blind-transfer B-leg dial uses — so the
        // locator can match the registered AOR (user@realm). A hostless
        // URI silently misses the locator and the INVITE would go to the
        // default port where nobody listens.
        let realm = self.server.proxy_config.load().select_realm("");
        let normalized_target = crate::call::build_sip_uri(target, &realm);
        let uri = parse_dial_target(&normalized_target)
            .or_else(|_| parse_dial_target(target))
            .map_err(|e| anyhow!("Invalid SIP URI '{}': {}", target, e))?;
        let mut location = crate::call::Location {
            aor: uri.clone(),
            ..Default::default()
        };
        let mut registered = false;
        match self.server.locator.lookup(&uri).await {
            Ok(registered_locations) => {
                if let Some(registered_location) = registered_locations.into_iter().next() {
                    info!(
                        target = %uri,
                        registered_contact = %registered_location.aor,
                        webrtc = registered_location.supports_webrtc,
                        transport = registered_location.transport.map(|t| t.to_string()).unwrap_or_default(),
                        "Resolved dynamic leg target through locator"
                    );
                    location = registered_location;
                    registered = true;
                }
            }
            Err(error) => {
                return Err(anyhow!(
                    "Dynamic leg registration lookup failed for {}: {}",
                    uri,
                    error
                ));
            }
        }

        // Not a registered internal contact — if routing for originated calls is
        // enabled, run it through the route table (match/rewrite/trunk).
        if !registered {
            match self.route_originated_leg(&location).await {
                Ok((routed, hints)) => {
                    location = routed;
                    self.track_routed_leg_hints(hints);
                }
                Err(e) => {
                    warn!(session_id = %self.id, target = %uri, error = %e, "Route lookup failed for dynamic leg; dialing directly");
                }
            }
        }

        // An empty locator result does not say whether the user exists.
        // Only reject a known local user after routing had a chance to supply
        // another destination. Unknown numbers may still be remote/routed.
        if !registered
            && location.aor == uri
            && location.destination.is_none()
            && self.server.is_same_realm(&uri.host().to_string()).await
        {
            if let Some(user) = self
                .server
                .user_backend
                .get_user(
                    uri.user().unwrap_or_default(),
                    Some(&uri.host().to_string()),
                    Some(&self.context.dialplan.original),
                )
                .await
                .map_err(|error| anyhow!("Dynamic leg user lookup failed: {}", error))?
            {
                // User forwarding is currently resolved by the incoming
                // dialplan path; preserve that behavior rather than rejecting
                // an offline user whose forwarding policy may handle the call.
                if user.forwarding_config().is_none() {
                    return Err(transfer::BlindTransferDialError {
                        code: 480,
                        message: "Target user is not registered".to_string(),
                    }
                    .into());
                }
            }
        }
        Ok(location)
    }

    /// Remove a leg from the session.
    pub(super) async fn handle_remove_leg(
        &mut self,
        leg_id: LegId,
        reason: Option<String>,
    ) -> Result<()> {
        let notification = self
            .extensions
            .write()
            .get_mut::<RingTimeoutNotifications>()
            .and_then(|notifications| notifications.0.remove(&leg_id));
        if let Some(offer) = notification {
            if reason.as_deref() == Some("ring_timeout")
                && self.legs.get(&leg_id).is_some_and(|leg| {
                    matches!(
                        leg.state,
                        LegState::Initializing | LegState::Ringing | LegState::EarlyMedia
                    )
                })
            {
                if let Err(error) = self.send_ring_timeout_notification(offer) {
                    warn!(%leg_id, %error, "Failed to send ring timeout notification");
                }
            }
        }
        // Per-leg `call_hangup` for a leg that NEVER connected and is being
        // cancelled in-setup (queue ring timeout, escalation stage switch,
        // superseded parallel dial): the miss carries its own leg-scoped
        // hangup, attributed via the leg's agent pin (`leg_role: "agent"`).
        // A Hold → removal is a resume-adjacent flow, a Connected removal is
        // an established-dialog exit with its own path — neither is a setup
        // miss. Teardown cascades stay silent via the cancel_token check
        // inside `emit_rwi_leg_hangup`.
        if let Some(leg) = self.legs.get(&leg_id) {
            let in_setup = !matches!(
                leg.state,
                LegState::Connected | LegState::Hold | LegState::Ending | LegState::Ended
            );
            if in_setup {
                let reason = reason.unwrap_or_else(|| "cancelled".to_string());
                self.emit_rwi_leg_hangup(&leg_id, Some(reason));
            }
        }
        info!(session_id = %self.id,
            %leg_id,
            "Removing leg from session"
        );

        if let Some(conf_id) = self.conference_bridge.conf_id.as_deref() {
            let _ = self
                .server
                .conference_server
                .remove_participant(
                    &crate::call::runtime::ConferenceId::from(conf_id),
                    &self.participant_leg(&leg_id),
                )
                .await;
        }
        // A normal proxy call can already have a media route without a
        // command-level BridgeConfig. Detach the actual selected peer.
        if self.conference_bridge.conf_id.is_none()
            && self
                .bridge()
                .is_some_and(|bridge| bridge.side_for_leg(&leg_id).is_some())
        {
            if let Some(bridge) = self.bridge_mut() {
                bridge.unbridge().await?;
                // Future app playback must not mirror to the removed leg after its egress stops.
                bridge.detach_leg(&leg_id);
            }
        }
        let dialog_id = self
            .legs
            .get_dialog(&leg_id)
            .map(|dialog| dialog.id())
            .or_else(|| {
                (leg_id == self.resolve_transfer_leg())
                    .then(|| self.meta.connected_callee_dialog_id.clone())
                    .flatten()
            });
        if let Some(dialog_id) = dialog_id {
            self.unregister_dialog_owner(&dialog_id).await;
            // Queue the BYE unless we can prove the dialog already
            // terminated. A dialog id resolved from meta (dynamic agent legs
            // detached on transfer) may have no live dialog object here —
            // queue it anyway; the main-loop drain skips unknown ids.
            let dialog_known = self
                .legs
                .get_dialog(&leg_id)
                .cloned()
                .or_else(|| self.server.dialog_layer.get_dialog(&dialog_id));
            let terminated = dialog_known
                .as_ref()
                .is_some_and(|dialog| dialog.state().is_terminated());
            if !terminated {
                if self.blind_release_byes.contains_key(&dialog_id) {
                    // The hangup drain now owns this exact dialog. Retire the
                    // layer entry before leg removal drops its fallback guard.
                    self.server.dialog_layer.remove_dialog(&dialog_id);
                }
                self.pending_hangup.insert(dialog_id.clone());
            }
            self.callee_dialogs.remove(&dialog_id);
            if self.meta.connected_callee_dialog_id.as_ref() == Some(&dialog_id) {
                self.meta.connected_callee_dialog_id = None;
            }
        }
        if self.legs.remove(&leg_id).is_some() {
            // Command-driven removal of a connected leg = the chairman
            // pulling the third party out (vendor timing spec ③-1), as
            // opposed to the third party hanging its own leg up
            // (`third_party_left` via the dialog-BYE path).
            self.remove_local_three_way_member(&leg_id, "third_party_removed");
            info!(session_id = %self.id, %leg_id, "Leg removed");
            self.record_leg_event(
                &leg_id.0,
                crate::callrecord::LegTimelineEventType::Removed,
                None,
                None,
            );
        }

        self.update_media_path().await;
        Ok(())
    }

    /// Negotiate a leg independently of the currently selected bridge pair.
    async fn create_leg_peer(
        &self,
        leg_id: &LegId,
        mode: MediaTransport,
    ) -> Result<(crate::media::leg::Leg, String)> {
        let source_sdp = self
            .legs
            .get(leg_id)
            .and_then(|leg| leg.source_leg.as_ref())
            .and_then(|id| {
                self.media_leg(id)
                    .and_then(|peer| peer.pc().remote_description())
                    .map(|sdp| sdp.to_sdp_string())
                    .or_else(|| self.legs.get_answer(id).map(str::to_owned))
            });
        let allow_codecs = self.resolve_effective_codecs();
        // Determine the codec policy for this leg.
        //
        // An explicit policy (route/turn `allow_codecs`, destination-trunk
        // codec, or `[proxy] audio_codecs`) is honored verbatim — including on
        // WebRTC legs, so a configured `g729` reaches the WSS/WebRTC agent in
        // the configured order. Only when nothing is configured do we fall
        // back to the transport defaults, and the WebRTC default set
        // deliberately excludes G.729 (browsers do not implement it) so no
        // deployment gets G.729 implicitly.
        let policy: Vec<CodecType> = if !allow_codecs.is_empty() {
            allow_codecs
        } else if mode == MediaTransport::WebRtc {
            MediaNegotiator::default_webrtc_codecs()
        } else {
            MediaNegotiator::default_rtp_codecs()
        };
        let mut codecs =
            if let Some(offer) = source_sdp.as_ref().or(self.media.caller_offer.as_ref()) {
                MediaNegotiator::build_callee_codec_offer_with_allow(offer, &policy)
            } else {
                MediaNegotiator::build_local_rtp_codec_offer(&policy)
            };
        if mode == MediaTransport::WebRtc {
            if let Some(offer) = source_sdp.as_ref().or(self.media.caller_offer.as_ref()) {
                codecs = MediaNegotiator::filter_webrtc_offer_codecs(offer, codecs);
            }
        }
        let mut video = if self.video_relay_enabled() {
            source_sdp
                .as_ref()
                .or(self.media.caller_offer.as_ref())
                .map(|offer| self.video_caps_from_sdp(offer))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if mode == MediaTransport::WebRtc {
            MediaNegotiator::remap_bundle_video_payload_types(
                &mut video,
                codecs.iter().map(|codec| codec.payload_type),
            )?;
        }
        let cfg = self.build_leg_config(mode, codecs, video);
        // Any dynamic leg can become the selected B side after queue dispatch
        // or transfer. Capture stays off until hold selects that exact peer,
        // so an unselected consultation cannot leak into the recording.
        let recorder_sender = self.media.recording.capture_sender();
        let peer = crate::media::leg::LegInner::new(leg_id.as_str(), &cfg, recorder_sender)?;
        peer.ingress_tap().set_capture_route(None, None);
        let offer = peer.create_offer().await?;
        Ok((peer, offer))
    }

    /// Call-ID for an agent-facing dial (`LegPurpose::Agent` / `Consult`):
    /// the primary session id for the FIRST agent-facing leg of the session
    /// (`seq == 0`), `{base}-r{n}` for every subsequent one — re-dials never
    /// reuse a Call-ID a phone may have declined.
    pub(crate) fn agent_leg_call_id(base: &str, seq: u32) -> String {
        if seq == 0 {
            base.to_string()
        } else {
            format!("{}-r{}", base, seq.saturating_add(1))
        }
    }

    /// Initiate a SIP INVITE for a dynamic leg.
    async fn initiate_sip_leg(
        &mut self,
        leg_id: &LegId,
        location: crate::call::Location,
        purpose: Option<crate::call::domain::LegPurpose>,
    ) -> Result<()> {
        self.initiate_sip_leg_with_deadline(leg_id, location, purpose, None, None)
            .await
    }

    async fn initiate_sip_leg_with_deadline(
        &mut self,
        leg_id: &LegId,
        location: crate::call::Location,
        purpose: Option<crate::call::domain::LegPurpose>,
        recovery_deadline: Option<tokio::time::Instant>,
        caller_override: Option<rsipstack::sip::Uri>,
    ) -> Result<()> {

        let callee_is_webrtc = Self::callee_supports_webrtc(&location);
        let transport_mode = self.callee_transport_mode(callee_is_webrtc);
        // Dialing owns a transport; bridge membership is selected only when
        // connecting. No queue/RWI distinction and no reserved B slot.
        let (peer, sdp_offer) = self.create_leg_peer(leg_id, transport_mode.clone()).await?;
        self.attach_media_leg(leg_id, peer.clone());
        self.legs.set_transport(leg_id.clone(), transport_mode);

        let self_ident = self.self_ident_addr();
        let route_via_home_proxy = Self::route_via_home_proxy(
            &location,
            !self.server.cluster_peer_ips.is_empty(),
            self_ident.as_ref(),
        );
        let callee_uri = Self::resolve_outbound_callee_uri(&location, route_via_home_proxy);
        // Record that this dial left for another node's registration. The
        // registration node owns the leg_role attribution for this dialog
        // (its child-leg session stamps `leg_role: "agent"` from the UUI
        // marker); leg-scoped events on THIS node must stay role-free so
        // consumers never see the same agent leg attributed twice.
        if let Some(leg) = self.legs.get_mut(leg_id) {
            leg.remote_registered = route_via_home_proxy;
            if route_via_home_proxy {
                debug!(session_id = %self.id,
                    %leg_id,
                    home_proxy = ?location.home_proxy,
                    self_ident = ?self_ident,
                    "leg routed via remote home_proxy: leg_role suppressed on this node"
                );
            }
        }

        info!(
            %leg_id,
            %callee_uri,
            callee_is_webrtc,
            sdp_len = %sdp_offer.len(),
            "Initiating SIP leg"
        );

        // Build INVITE option
        let caller = caller_override.or_else(|| self
            .legs
            .get(leg_id)
            .and_then(|leg| leg.source_leg.as_ref())
            .filter(|id| id.as_str() != "caller")
            .and_then(|id| {
                self.legs
                    .get_dialog(id)
                    .map(|dialog| dialog.to().uri)
                    .or_else(|| self.legs.get(id)?.endpoint.as_ref()?.parse().ok())
            })
            .or_else(|| self.context.dialplan.caller.clone()))
            .unwrap_or_else(|| callee_uri.clone());
        let contact = self
            .server
            .contact_uri_for_location_with_sip_contact(
                &location,
                self.context.dialplan.media.sip_contact.as_ref(),
            )
            .unwrap_or_else(|| caller.clone());

        // Agent-leg Call-ID scheme (`LegPurpose::Agent` / `Consult` — queue
        // dispatch, consult): the OUTGOING INVITE carries the primary session
        // id as its SIP Call-ID so the agent's phone / CTI sees exactly the id
        // every RWI event uses (`call_id` == `session_id` == this Call-ID).
        // The first agent-facing leg of the session dials with `S` itself;
        // every subsequent one appends `-r{n}` so re-dials (queue retries,
        // consult legs after a declined attempt) never reuse a Call-ID the
        // phone may have already declined (Linphone rejects those). The
        // sequence also keeps parallel forks unique if that mode is ever
        // enabled.
        // Unsolicited dynamic legs keep a plain random UUID (no session
        // prefix): uniqueness is what matters there, and consult legs may be
        // re-dialed on a reused logical leg.
        let is_agent_facing = matches!(
            purpose,
            Some(crate::call::domain::LegPurpose::Agent)
                | Some(crate::call::domain::LegPurpose::Consult)
        );
        let mut headers = location.headers.clone().unwrap_or_default();
        // Every agent-facing dial that leaves for another node is a split
        // dispatch: the receiving node gives the leg a session id of its own
        // and takes the dispatching session and the logical root from the
        // wire. A dial that is not split makes the receiver adopt the logical
        // root as the leg's OWN session id (`inherited_child_session_id`)
        // whenever that id is not live there.
        //
        // Only a CONSULT dial splits (2026-12-17 decision, restoring the
        // 2026-11-24 correlation contract): a queue dispatch's agent leg must
        // ADOPT the logical root so its callbacks ride the queue call's id
        // (`call_id == sessionId` for the consumer). Its cross-node user_data
        // safety is the 2026-12-11 dispatch carry plus the adopted-leg
        // teardown guard, not the id split. The consult split stays: its
        // adopted leg shared the main call's key and overwrote the main
        // call's user_data (vendor review 2026-12-16).
        let split_peer_dispatch = is_agent_facing
            && route_via_home_proxy
            && matches!(purpose, Some(crate::call::domain::LegPurpose::Consult));
        headers.retain(|header| {
            !header.name().eq_ignore_ascii_case(crate::call::session_id::PEER_REENTRY_ROOT_HEADER)
                && !(split_peer_dispatch && header.name().eq_ignore_ascii_case("Session-ID"))
        });
        // Keep the dispatch ID in CC UUI. Legacy peer relays may pass through
        // an inbound Session-ID before appending the business root.
        let wire_session_id = (!split_peer_dispatch)
            .then(|| self.session_id_for_outgoing_leg()).flatten();
        // Wire form of the session id for the INVITE below: native short ids
        // are appended here as a raw Session-ID header (rsipstack's
        // InviteOption.session_id validation only accepts 32 hex chars).
        let leg_session_id = crate::call::session_id::build_wire_header(wire_session_id.as_deref());
        if let Some(header) = leg_session_id.1.clone() {
            headers.push(header);
        }
        let bleg_call_id = if is_agent_facing {
            // A split dispatch numbers its agent legs from the dialing
            // session's own id: a child numbering them under the root's id
            // would mint the same `{root}-r{n}` Call-IDs as the root's legs.
            let base = if split_peer_dispatch {
                self.context.session_id.clone()
            } else {
                self.session_id_for_outgoing_leg()
                    .unwrap_or_else(|| self.id.0.clone())
            };
            let seq = self.meta.agent_leg_seq;
            self.meta.agent_leg_seq = seq.saturating_add(1);
            // Declare the dial intent on the wire (RFC 7433 UUI `leg=`): a
            // cluster peer that terminates this INVITE as its own session
            // (the agent's home node) then knows it is a child leg of THIS
            // logical call — not a new call — and suppresses the duplicate
            // call_created / call_answered lifecycle there while stamping
            // `leg_role` on its remaining leg events. Only trusted cluster
            // peers can declare this role.
            let role = match purpose {
                Some(crate::call::domain::LegPurpose::Agent) => "agent",
                _ => "consult",
            };
            // Older peers use the dispatch ID as their CC binding. New peers
            // also preserve the logical root and choose a distinct control ID.
            let uui = if split_peer_dispatch {
                crate::call::session_id::set_correlation_header(
                    &mut headers,
                    crate::call::session_id::PEER_REENTRY_ROOT_HEADER,
                    &self.root_session_id_str(),
                );
                let mut existing = None;
                headers.retain(|header| {
                    if !header.name().eq_ignore_ascii_case(crate::call::uui::UUI_HEADER_NAME) {
                        return true;
                    }
                    let value = header.value();
                    if crate::call::uui::parse_uui(&value).is_none() {
                        return true;
                    }
                    if existing.is_none() {
                        existing = Some(value.to_string());
                    }
                    false
                });
                let dispatch = self.context.session_id.as_str();
                if let Some(existing) = existing {
                    let mut value = format!("{dispatch};leg={role}");
                    for param in existing.split(';').skip(1) {
                        let key = param.split('=').next().unwrap_or_default().trim();
                        if !key.eq_ignore_ascii_case("leg") {
                            value.push(';');
                            value.push_str(param);
                        }
                    }
                    rsipstack::sip::Header::Other(crate::call::uui::UUI_HEADER_NAME.into(), value)
                } else {
                    crate::call::uui::build_uui_header(dispatch, None, None, None, Some(role))
                }
            } else {
                // An adopted dial rewrites the FIRST call-center UUI in place:
                // the logical root anchors the leg's session id and the
                // declared role rides it, while the business params the
                // location carried (queue id) survive. A non-call-center UUI
                // (the trunk's ISDN data) passes untouched.
                let root = self.meta.root_session_id.as_deref().unwrap_or(&base).to_string();
                let mut existing = None;
                headers.retain(|header| {
                    if !header.name().eq_ignore_ascii_case(crate::call::uui::UUI_HEADER_NAME) {
                        return true;
                    }
                    let value = header.value();
                    // parse_uui only accepts call-center UUIs: the trunk's
                    // ISDN data passes untouched.
                    let parsed = crate::call::uui::parse_uui(&value);
                    if parsed.is_none() {
                        return true;
                    }
                    if existing.is_none() {
                        existing = Some(value.to_string());
                    }
                    false
                });
                if let Some(existing) = existing {
                    let mut value = format!("{root};leg={role}");
                    for param in existing.split(';').skip(1) {
                        let key = param.split('=').next().unwrap_or_default().trim();
                        if !key.eq_ignore_ascii_case("leg") {
                            value.push(';');
                            value.push_str(param);
                        }
                    }
                    rsipstack::sip::Header::Other(crate::call::uui::UUI_HEADER_NAME.into(), value)
                } else {
                    crate::call::uui::build_uui_header(&root, None, None, None, Some(role))
                }
            };
            headers.push(uui);
            // Every agent-facing dial that leaves for another node — not only
            // a `split_peer_dispatch`. That flag also requires the dialing
            // session to be trunk-rooted, which a consult session (or any
            // call that did not arrive over a trunk) never is: its cross-node
            // consult leg then had no object of its own and reported the
            // root's replica (review 2026-12-14 §B). The receiving side
            // trusts the cluster peer alone and needs no other condition.
            if route_via_home_proxy
                && let Some(ref gateway) = self.server.rwi_gateway
            {
                // Freeze the dispatching session's resolved user_data into the
                // dispatch INVITE: the agent-home node installs it at leg
                // creation, so the first ringing/answered callbacks already
                // carry the current queue access's business data. Cluster
                // user_data replication is fire-and-forget and races
                // immediate cross-node dispatch (production 2026-12-11:
                // callbacks with an EMPTY kz_GVPID). An explicit clear
                // travels like any other object; only a session whose chain
                // holds no object at all carries nothing. An object too large
                // for the INVITE travels by name instead.
                let resolved = gateway
                    .read()
                    .resolved_user_data(&self.context.session_id);
                if let Some(snapshot) = resolved {
                    match crate::call::session_id::dispatch_user_data_header(&snapshot) {
                        Some(header) => headers.push(header),
                        None => headers.push(rsipstack::sip::Header::Other(
                            crate::call::session_id::DISPATCH_USER_DATA_PULL_HEADER.to_string(),
                            self.context.session_id.clone(),
                        )),
                    }
                }
            }
            Self::agent_leg_call_id(&base, seq)
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        self.meta.callee_call_ids.insert(bleg_call_id.clone());
        // Dynamic legs (leg_add / consult / customer transfer / queue
        // dispatch) rebuild their INVITE here instead of going through
        // `build_target_invite_option`: stamp the route-selected trunk's
        // session-id correlation header with the logical-call root. The
        // destination fallback covers direct dials when routing is disabled.
        let dynamic_trunk = location
            .outbound_trunk
            .as_ref()
            .map(|trunk| trunk.name.clone());
        let join = self.stamp_agent_consultation_data_join(
            &mut headers, route_via_home_proxy, purpose, &bleg_call_id,
        );
        self.stamp_outbound_correlation_header(
            &mut headers,
            dynamic_trunk.as_deref(),
            &location,
            &callee_uri,
        ).await;
        let invite_option = rsipstack::dialog::invitation::InviteOption {
            callee: callee_uri.clone(),
            caller: caller.clone(),
            caller_params: join.into_iter().chain(split_peer_dispatch.then(|| {
                rsipstack::sip::Param::Other(crate::call::session_id::PEER_REENTRY_FROM_PARAM.into(), None)
            })).collect(),
            contact: contact.clone(),
            content_type: Some("application/sdp".to_string()),
            offer: Some(sdp_offer.into_bytes()),
            destination: if route_via_home_proxy {
                None
            } else {
                location.destination.clone()
            },
            credential: location.credential.clone(),
            headers: Some(headers),
            call_id: Some(bleg_call_id.clone()),
            // RFC 7989: queue/consult agent legs inherit the global session id.
            session_id: leg_session_id.0,
            ..Default::default()
        };
        if crate::call::sip::ring_timeout_offer(
            invite_option.headers.as_deref().unwrap_or_default(),
        )
        .is_some()
        {
            let mut notification = Box::new(invite_option.clone());
            notification.offer = None;
            // Keep optional metadata in the existing extension bag; normal sessions
            // retain their layout and large async call paths do not carry an INVITE value.
            self.extensions
                .write()
                .get_or_insert_default::<RingTimeoutNotifications>()
                .0
                .insert(leg_id.clone(), notification);
        }

        // B-leg SIP destination for the CDR `calleePeer` field (see
        // build_target_invite_option; last dial wins). Bare `ip:port`;
        // URI-routed legs fall back to the request-URI host.
        self.meta.callee_peer = invite_option
            .destination
            .as_ref()
            .map(|d| d.addr.to_string())
            .or_else(|| Some(callee_uri.host_with_port.to_string()));

        // Register the B-leg SIP Call-ID as soon as the INVITE is built so
        // ringing-time CTI (`GET /cc/calls/{call_id}/context`) resolves before
        // the 200 OK / LegConnected notification.
        if let Some(handle) = self
            .server
            .active_call_registry
            .get_handle(&self.id.to_string())
        {
            self.server
                .active_call_registry
                .register_call_id(bleg_call_id.clone(), handle);
        }
        self.register_dialog_owner(&bleg_call_id).await;

        let dialog_layer = self.server.dialog_layer.clone();
        let active_call_registry = self.server.active_call_registry.clone();
        let leg_id_for_spawn = leg_id.clone();
        let session_state_tx = self.callee_event_tx.clone();
        let pending_dynamic_dialogs = self.pending_dynamic_dialogs.clone();
        let session_id = self.id.to_string();
        let cmd_tx = self
            .cmd_tx
            .clone()
            .ok_or_else(|| anyhow!("No command sender available"))?;
        let cancel_token = self.cancel_token.child_token();

        let ring_timeout = Self::effective_ring_timeout(&self.context.dialplan, &self.server);

        let (start_tx, start_rx) = if recovery_deadline.is_some() {
            let (tx, rx) = tokio::sync::oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        // Spawn background task to handle INVITE response
        let invite_handle = crate::utils::spawn(async move {
            let leg_id = leg_id_for_spawn;
            let (state_tx, mut state_rx) = tokio::sync::mpsc::unbounded_channel();
            // The worker itself may first run after the request deadline.
            // A recovery is committed only when this task can start the INVITE.
            if let Some(start_tx) = start_tx {
                let allowed = recovery_deadline
                    .is_some_and(|deadline| tokio::time::Instant::now() < deadline);
                let _ = start_tx.send(allowed);
                if !allowed {
                    return;
                }
            }
            let mut invitation = dialog_layer.do_invite(invite_option, state_tx).boxed();

            let mut result: Result<InviteDialog, String> = Err("not started".to_string());
            let mut answered_guard = None;
            let mut state_rx_open = true;
            let deadline = tokio::time::sleep(ring_timeout.unwrap_or(Duration::from_secs(60)));
            tokio::pin!(deadline);

            loop {
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => break,
                    _ = &mut deadline, if ring_timeout.is_some() => {
                        let _ = cmd_tx.send(CallCommand::LegFailed {
                            leg_id: leg_id.clone(), reason: "Ring timeout".to_string(),
                        }).await;
                        break;
                    }
                    r = &mut invitation, if !result.is_ok() => {
                        match r {
                            Ok((dialog, response)) => {
                                if let Some(ref resp) = response {
                                    let status_code = resp.status_code.code();
                                    if StatusCode::from(status_code).kind()
                                        == rsipstack::sip::StatusCodeKind::Successful
                                    {
                                        info!(session_id = %session_id, %leg_id, status = %status_code, "SIP leg answered successfully");

                                        let answer_sdp = if !resp.body().is_empty() {
                                            let sdp = String::from_utf8_lossy(resp.body()).to_string();
                                            Some(sdp)
                                        } else {
                                            None
                                        };

                                        let dialog_id = dialog.id();
                                        // Own the answered dialog before publishing it to the session.
                                        // Removing the leg aborts this task, including before
                                        // LegConnected has been processed.
                                        answered_guard = Some(ClientDialogGuard::new(dialog_layer.clone(), dialog_id.clone()));
                                        if let Some(handle) = active_call_registry.get_handle(&session_id) {
                                            active_call_registry.register_dialog_identity(&dialog_id, handle);
                                        }
                                        if let Some(ref sdp) = answer_sdp {
                                            if let Err(error) =
                                                Self::accept_leg_answer(&peer, sdp).await
                                            {
                                                warn!(session_id = %session_id, %leg_id, %error, "Failed to apply answered SIP leg SDP");
                                                let _ = cmd_tx.send(CallCommand::LegFailed {
                                                    leg_id: leg_id.clone(),
                                                    reason: format!("Failed to apply leg SDP: {error}"),
                                                }).await;
                                                result = Err(error.to_string());
                                                break;
                                            }
                                        } else {
                                            peer.accept();
                                        }
                                        // ACK can be followed immediately by a re-INVITE.
                                        // This temporary ownership closes the actor scheduling
                                        // window until `LegConnected` attaches the dialog.
                                        pending_dynamic_dialogs.insert(dialog_id.clone(), leg_id.clone());
                                        let _ = cmd_tx.send(CallCommand::LegConnected {
                                            leg_id: leg_id.clone(),
                                            answer_sdp,
                                            dialog_id: Some(dialog_id.call_id.clone()),
                                        }).await;

                                        result = Ok(dialog);
                                        break;
                                    } else {
                                        warn!(session_id = %session_id, %leg_id, status = %status_code, "SIP leg rejected");
                                        let _ = cmd_tx.send(CallCommand::LegFailed {
                                            leg_id: leg_id.clone(),
                                            reason: format!("Rejected with {}", status_code),
                                        }).await;
                                        result = Err(format!("Rejected with {}", status_code));
                                        break;
                                    }
                                } else {
                                    warn!(session_id = %session_id, %leg_id, "SIP leg timeout (no response)");
                                    let _ = cmd_tx.send(CallCommand::LegFailed {
                                        leg_id: leg_id.clone(),
                                        reason: "Timeout".to_string(),
                                    }).await;
                                    result = Err("Timeout".to_string());
                                    break;
                                }
                            }
                            Err(e) => {
                                warn!(session_id = %session_id, %leg_id, error = %e, "SIP leg failed");
                                let _ = cmd_tx.send(CallCommand::LegFailed {
                                    leg_id: leg_id.clone(),
                                    reason: e.to_string(),
                                }).await;
                                result = Err(e.to_string());
                                break;
                            }
                        }
                    }
                    state = state_rx.recv(), if state_rx_open => {
                        match state {
                            Some(rsipstack::dialog::dialog::DialogState::Early(_, ref resp)) => {
                                let body = resp.body();
                                if !body.is_empty() {
                                    info!(session_id = %session_id, %leg_id, "SIP leg early media (183)");
                                    let sdp = String::from_utf8_lossy(body).to_string();
                                    if let Err(error) = peer.apply_sdp(&sdp, rustrtc::SdpType::Pranswer).await {
                                        warn!(%leg_id, %error, "Failed to apply early media SDP");
                                    }
                                }
                                if !body.is_empty() || resp.status_code == rsipstack::sip::StatusCode::Ringing {
                                    info!(session_id = %session_id, %leg_id, "SIP leg ringing (180)");
                                    let _ = cmd_tx.send(CallCommand::LegRinging {
                                        leg_id: leg_id.clone(),
                                    }).await;
                                }
                            }
                            Some(_) => {}
                            None => { state_rx_open = false; }
                        }
                    }
                }
            }

            // Process dialog state changes (e.g., BYE from remote)
            if let Ok(dialog) = result {
                let dialog_cancel = cancel_token.child_token();
                let _guard = answered_guard;
                {
                    loop {
                        tokio::select! {
                            biased;
                            _ = dialog_cancel.cancelled() => {
                                info!(session_id = %session_id, %leg_id, "Dialog monitor cancelled");
                                break;
                            }
                            state = state_rx.recv() => {
                                match state {
                                    Some(DialogState::Terminated(_, reason)) => {
                                        pending_dynamic_dialogs.remove(&dialog.id());
                                        info!(session_id = %session_id, %leg_id, ?reason, "SIP leg dialog terminated");
                                        let event = match reason {
                                            TerminatedReason::UasBye | TerminatedReason::UacBye => CallCommand::LegEnded {
                                                leg_id: leg_id.clone(), reason: format!("{:?}", reason),
                                            },
                                            _ => CallCommand::LegFailed {
                                                leg_id: leg_id.clone(), reason: format!("{:?}", reason),
                                            },
                                        };
                                        let _ = cmd_tx.send(event).await;
                                        break;
                                    }
                                    Some(state @ (DialogState::Updated(..) | DialogState::Info(..)
                                        | DialogState::Options(..) | DialogState::Confirmed(..)
                                        | DialogState::Refer(..) | DialogState::Notify(..))) => {
                                        if let Some(tx) = session_state_tx.as_ref() { let _ = tx.send(state); }
                                    }
                                    Some(_) => {}
                                    None => break,
                                }
                            }
                        }
                    }
                    let _ = dialog;
                }
            }
        });

        self.legs.push_task(leg_id.clone(), invite_handle);
        if let Some(start_rx) = start_rx {
            if !start_rx.await.unwrap_or(false) {
                return Err(anyhow!("request_expired"));
            }
        }

        Ok(())
    }

    /// Keep only the explicitly requested pair.
    /// Additional legs wait for explicit selection; only mixer APIs create a
    /// conference.
    pub(super) async fn update_media_path(&mut self) {
        if self.conference_bridge.conf_id.is_some() {
            return;
        }
        let requested = self.bridge.legs.clone();
        if requested.len() == 2
            && requested.iter().all(|id| {
                self.legs
                    .get(id)
                    .is_some_and(|leg| !matches!(leg.state, LegState::Ending | LegState::Ended))
            })
        {
            // Hold changes audio output, not the selected conversation partner.
            // A playback completion or unmute while held must neither reconnect
            // media nor discard the pair needed by the subsequent unhold.
            if requested.iter().any(|id| {
                self.legs
                    .get(id)
                    .is_some_and(|leg| leg.state == LegState::Hold)
            }) {
                return;
            }
            self.setup_bridge(requested[0].clone(), requested[1].clone())
                .await;
            return;
        }
        if self.bridge.active {
            self.clear_bridge().await;
        }
    }

    /// Activate a logical bridge pair that `setup_bridge` deferred because a
    /// leg's media was not usable yet (answered, SDP/ICE still landing). The
    /// deferral keeps the pair "until usable media arrives" — but the arrival
    /// events used to never retry it: the negotiation handler was gated on
    /// `is_bridged()` (false for a deferred pair) and the leg-state update
    /// touches no media path, so a `CallCommand::Bridge` that raced ahead of
    /// the SDP stranded the call permanently unbridged (both legs emitting
    /// silence with RTP still flowing; a later hold fell into the
    /// signaling-only branch — no MOH, no log). The media-arrival sites call
    /// this to honor the promise. No-op unless a deferred pair exists.
    pub(crate) async fn retry_deferred_media_bridge(&mut self) {
        if self.bypasses_local_media() || self.bridge.legs.len() != 2 {
            return;
        }
        if self.bridge().is_some() {
            // Route bookkeeping exists — the normal media-path handling (and
            // the playback detach/restore machinery) owns this state.
            return;
        }
        let requested = self.bridge.legs.clone();
        self.update_media_path().await;
        if self.bridge().is_some_and(|bridge| bridge.is_bridged()) {
            info!(session_id = %self.id,
                leg_a = %requested[0], leg_b = %requested[1],
                "Deferred media bridge activated after usable media arrived"
            );
        }
    }
}

impl SipSession {
    /// Append DTMF digits to the session's digit history, bounded so a very
    /// long call cannot grow this Vec without limit.
    fn record_dtmf_digits(&mut self, digits: &[char]) {
        const MAX_DTMF_DIGITS: usize = 512;
        let room = MAX_DTMF_DIGITS.saturating_sub(self.dtmf_digits.len());
        if room > 0 {
            self.dtmf_digits.extend(digits.iter().take(room));
        }
    }

    pub(crate) async fn setup_bridge(&mut self, leg_a: LegId, leg_b: LegId) -> bool {
        if leg_a == leg_b || !self.legs.contains_key(&leg_a) || !self.legs.contains_key(&leg_b) {
            return false;
        }
        self.bridge = BridgeConfig::bridge(leg_a.clone(), leg_b.clone());
        self.record_leg_event(
            &leg_a.0,
            crate::callrecord::LegTimelineEventType::Bridged,
            Some(leg_b.0.clone()),
            None,
        );
        self.record_leg_event(
            &leg_b.0,
            crate::callrecord::LegTimelineEventType::Bridged,
            Some(leg_a.0.clone()),
            None,
        );

        for id in [leg_a.clone(), leg_b.clone()] {
            if let Some(peer) = self.media_leg(&id) {
                self.attach_media_leg(&id, peer);
            }
        }
        if let (Some(a), Some(b)) = (self.legs.media_leg(&leg_a), self.legs.media_leg(&leg_b)) {
            if a.negotiated().is_none()
                || b.negotiated().is_none()
                || ![&leg_a, &leg_b].iter().all(|id| {
                    self.legs.get(id).is_some_and(|leg| {
                        matches!(leg.state, LegState::Connected | LegState::EarlyMedia)
                    })
                })
            {
                // Legs answered but media never negotiated is pathological
                // ("answered" with no audio) — make it visible at warn;
                // mid-call transitions stay debug.
                let legs_ready = ![&leg_a, &leg_b].iter().all(|id| {
                    self.legs.get(id).is_some_and(|leg| {
                        matches!(leg.state, LegState::Connected | LegState::EarlyMedia)
                    })
                });
                let a_neg = a.negotiated().is_some();
                let b_neg = b.negotiated().is_some();
                if legs_ready && (!a_neg || !b_neg) {
                    warn!(session_id = %self.id,
                        leg_a = %leg_a, leg_b = %leg_b,
                        a_negotiated = a_neg, b_negotiated = b_neg,
                        "Media bridge deferred: legs answered but peer not negotiated (ICE incomplete?)"
                    );
                } else {
                    debug!(session_id = %self.id, leg_a = %leg_a, leg_b = %leg_b,
                        "Media bridge deferred until usable media arrives");
                }
                // 计入 call trace：延迟态此前只有一行 warn 日志，坏通话的
                // CDR 时间线全黑（media-health 监视器只在非延迟路径挂载）。
                // 一次性记录——重复 setup_bridge 不刷屏；恢复由成功路径的
                // Bridged leg-event 承载，时间线可读出延迟窗口。
                if !self.meta.media_bridge_defer_traced {
                    self.meta.media_bridge_defer_traced = true;
                    self.record_trace(
                        crate::call_errors::TraceEvent::new(
                            crate::call_errors::TraceKind::MediaIssue,
                            "Media bridge deferred — legs answered, media not usable yet; pair kept pending",
                        )
                        .severity(crate::call_errors::ErrSeverity::Warn)
                        .detail(serde_json::json!({
                            "leg_a": leg_a.to_string(),
                            "leg_b": leg_b.to_string(),
                            "a_negotiated": a_neg,
                            "b_negotiated": b_neg,
                        })),
                    );
                }
                self.sync_rtp_timeout_pause();
                return true; // Keep the requested pair until usable media arrives.
            }
            if self.media.bridge.is_none() {
                self.media.bridge = Some(MediaBridge::new_with_quality_stats(
                    self.id.to_string(),
                    self.context.dialplan.media.quality_stats.clone(),
                ));
            }
            if !self.meta.media_health_monitor_spawned {
                Self::arm_media_health_monitor(
                    self.bridge().unwrap(),
                    self.cmd_tx.clone(),
                    &self.context.session_id,
                    self.context.dialplan.media.stall_detect_secs,
                    self.context.dialplan.media.media_trace_interval_secs,
                );
                self.meta.media_health_monitor_spawned = true;
            }
            if !self.meta.relay_arm_monitor_spawned {
                Self::arm_relay_arm_failure_monitor(
                    self.bridge().unwrap(),
                    self.cmd_tx.clone(),
                    &self.context.session_id,
                );
                self.meta.relay_arm_monitor_spawned = true;
            }
            let result = if let Some(mb) = self.bridge_mut() {
                match mb.select_pair(a, b).await {
                    Ok(()) => {
                        mb.accept(LegSide::A).await;
                        mb.accept(LegSide::B).await;
                        mb.bridge().await
                    }
                    Err(error) => Err(error),
                }
            } else {
                Err(anyhow!("No MediaBridge"))
            };
            if let Err(error) = result {
                warn!(session_id = %self.id, %error, "Bridge selection failed");
                self.bridge.clear();
                return false;
            }
            if let Some(bridge) = self.bridge() {
                Self::arm_bridged_rtp_timeouts(
                    bridge,
                    self.rtp_timeout_config(),
                    self.cmd_tx.clone(),
                    &self.context.session_id,
                );
            }
            // Bridged = default recording layout. Restoring here (not only on
            // Unhold) keeps the capture routes aligned with the media state
            // even when the route comes back without an explicit unhold --
            // e.g. an app exit restoring a held route, or a playback
            // completion re-bridging. Idempotent with
            // `restore_recording_routes` in the unhold handlers.
            self.restore_recording_routes();
            self.sync_rtp_timeout_pause();
            return true;
        }

        // Calls without media anchoring only maintain the logical pair.
        // An anchored call must have both independently negotiated peers.
        if !self.bypasses_local_media() {
            self.bridge.clear();
            return false;
        }
        true
    }

    async fn clear_bridge(&mut self) {
        let bridged: Vec<LegId> = self.bridge.legs.clone();
        for leg_id in &bridged {
            self.record_leg_event(
                &leg_id.0,
                crate::callrecord::LegTimelineEventType::Unbridged,
                None,
                None,
            );
        }
        self.bridge.clear();
        if self.media.bridge.is_some()
            && let Some(mb) = self.bridge_mut()
        {
            if let Err(e) = mb.clear_selection().await {
                warn!(session_id = %self.id, error = %e, "RWI unbridge failed");
            }
        }
    }

    fn derive_state(legs: &crate::proxy::proxy_call::leg_registry::LegRegistry) -> SessionState {
        if legs.is_empty() {
            return SessionState::Initializing;
        }

        let mut has_ringing = false;
        let mut has_connected = false;
        let mut has_ending = false;
        let mut all_ended = true;

        for leg in legs.values() {
            match leg.state {
                LegState::Initializing | LegState::Ringing | LegState::EarlyMedia => {
                    has_ringing = true;
                    all_ended = false;
                }
                LegState::Connected => {
                    has_connected = true;
                    all_ended = false;
                }
                LegState::Hold => {
                    has_connected = true;
                    all_ended = false;
                }
                LegState::Ending => {
                    has_ending = true;
                    all_ended = false;
                }
                LegState::Ended => {}
            }
        }

        if all_ended {
            return SessionState::Ended;
        }
        if has_ending {
            return SessionState::Ending;
        }
        if has_connected {
            return SessionState::Active;
        }
        if has_ringing {
            return SessionState::Ringing;
        }
        SessionState::Initializing
    }

    /// Re-derive the session-level [`SessionState`] from the current leg states
    /// and refresh the externally-visible snapshot cache when it changes.
    ///
    /// This is the **single entry point** that keeps `self.state` and
    /// [`update_snapshot_cache`] in sync with leg reality. Called automatically
    /// by [`update_leg_state`] on every leg transition, so callers that mutate
    /// legs through the normal path never need to think about session state.
    fn sync_state(&mut self) {
        let new_state = Self::derive_state(&self.legs);
        if new_state != self.state {
            self.state = new_state;
            self.update_snapshot_cache();
        }
    }

    /// Resolve when playback finishes (natural EOF or interrupted), or when
    /// `cancel` fires (e.g. the caller hung up). Returns `None` when cancelled
    /// before the media layer signalled completion. Biased so a cancel that is
    /// already in flight wins over a simultaneous completion signal.
    async fn await_playback_done(
        mut done: tokio::sync::oneshot::Receiver<crate::media::media_bridge::PlaybackResult>,
        cancel: &CancellationToken,
    ) -> Option<crate::media::media_bridge::PlaybackResult> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            res = &mut done => res.ok(),
        }
    }

    /// Centralised "playback finished" side-effects: notify the app event loop
    /// (`AudioComplete`), emit the RWI `MediaPlayFinished` legacy event, and
    /// restore the media route. Shared by the awaited and fire-and-forget
    /// playback paths.
    #[allow(clippy::too_many_arguments)]
    fn dispatch_playback_completion(
        app_event_bridge: &crate::proxy::proxy_call::state::AppEventBridge,
        rwi_gateway: &Option<crate::rwi::RwiGatewayRef>,
        session_id: &SessionId,
        event_leg_id_str: &Option<String>,
        track_id: &str,
        interrupted: bool,
        handle_for_restore: &SipSessionHandle,
    ) {
        let _ = app_event_bridge.send_app_event(crate::call::app::ControllerEvent::AudioComplete {
            track_id: track_id.to_string(),
            interrupted,
        });
        if let Some(gw) = rwi_gateway {
            let leg_role = event_leg_id_str.as_deref().and_then(|label| match label {
                "caller" | "callee" | "consult" => Some(label.to_string()),
                _ => None,
            });
            gw.read().send_to_owner(&crate::rwi::MediaPlayFinished {
                call_id: session_id.to_string(),
                leg_id: event_leg_id_str.clone(),
                leg_role,
                track_id: track_id.to_string(),
                interrupted,
            });
        }
        let _ = handle_for_restore.send_command(CallCommand::ResumeMedia);
        info!(
            session_id = %session_id,
            track_id = %track_id,
            interrupted,
            "media.play finished; requested media route restore (ResumeMedia)"
        );
    }

    pub(crate) async fn handle_play(
        &mut self,
        leg_id: Option<LegId>,
        source: crate::call::domain::MediaSource,
        options: Option<crate::call::domain::PlayOptions>,
    ) -> Result<()> {
        let await_completion = options
            .as_ref()
            .map(|o| o.await_completion)
            .unwrap_or(false);
        let loop_playback = options.as_ref().map(|o| o.loop_playback).unwrap_or(false);
        let track_id = options
            .as_ref()
            .and_then(|o| o.track_id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let file_path = match source {
            crate::call::domain::MediaSource::File { path } => Self::resolve_audio_file_path(&path),
            crate::call::domain::MediaSource::Url { url } => url,
            _ => return Err(anyhow!("Only file/URL playback supported")),
        };

        // Application commands arrive with their bound target; unspecified
        // external playback retains the protocol's caller default.
        let target = leg_id.clone().unwrap_or_else(|| LegId::from("caller"));
        info!(
            session_id = %self.id,
            target = %target,
            source = %file_path,
            loop_playback,
            await_completion,
            "media.play command accepted"
        );
        let in_ivr_exec = self
            .extensions
            .read()
            .get::<crate::proxy::proxy_call::ivr_exec_hook::IvrExecState>()
            .is_some();
        let single_peer = in_ivr_exec || options.as_ref().is_some_and(|o| o.side_only);
        let mut peers = Vec::new();
        if target.as_str() == "both" {
            // "Both" means the selected pair, or the lone caller before bridging.
            if let Some(mb) = self.bridge() {
                peers.extend(
                    [LegSide::A, LegSide::B]
                        .into_iter()
                        .filter_map(|side| mb.leg(side)),
                );
            }
            if peers.is_empty() {
                if let Some(peer) = self.media_leg(&LegId::from("caller")) {
                    peers.push(peer);
                }
            }
        } else {
            // Resolve the target through the BRIDGE's leg first (fall back to
            // the registry): the fast-path relay is armed on the bridge's leg
            // objects, and the registry can hold a stale clone with the same
            // id — playing to it silently never reaches the wire (production
            // incident 2026-09-24: default-leg play was inaudible while the
            // `both` path, which always uses the bridge pair, worked).
            let target_peer = self
                .bridge()
                .and_then(|mb| mb.leg_for_id(&target))
                .or_else(|| self.media_leg(&target))
                .ok_or_else(|| anyhow!("No media peer for {}", target))?;
            peers.push(target_peer);
            if !single_peer && self.media_side_for_leg(&target).is_some() {
                if let Some(other) = self.bridge().and_then(|mb| {
                    mb.side_for_leg(&target)
                        .and_then(|side| mb.leg(side.opposite()))
                }) {
                    peers.push(other);
                }
            }
        }
        if peers.is_empty() {
            return Err(anyhow!("No media peer for playback"));
        }
        // Load sources before changing the active connection.
        let load_started = std::time::Instant::now();
        let mut sources = Vec::new();
        for _ in &peers {
            sources.push(
                crate::media::audio_source::FileAudioSource::new(file_path.clone(), loop_playback)
                    .await?,
            );
        }
        info!(
            session_id = %self.id,
            peers = peers.len(),
            decode_ms = load_started.elapsed().as_millis() as u64,
            "playback sources loaded"
        );
        if peers
            .iter()
            .any(|peer| self.media_side_for_leg(peer.id()).is_some())
        {
            if let Some(mb) = self.bridge_mut() {
                if single_peer {
                    mb.invalidate_route_cache();
                } else {
                    // Force-detach (not `unbridge()`): the fast-path relay is
                    // armed at the transport level and must come off the wire
                    // even if the route bookkeeping has drifted, or the prompt
                    // never reaches the call.
                    mb.detach_route().await?;
                }
            }
        }
        let peer_ids: Vec<String> = peers.iter().map(|peer| peer.id().to_string()).collect();
        let mut handles = Vec::new();
        for (peer, audio) in peers.into_iter().zip(sources) {
            handles.push(peer.play_media(Box::new(audio), loop_playback).await?);
        }
        info!(
            session_id = %self.id,
            track_id = %track_id,
            legs = ?peer_ids,
            loop_playback,
            "media.play started"
        );
        let events = self.app_event_bridge.clone();
        let gateway = self.server.rwi_gateway.clone();
        let session_id = self.id.clone();
        let target_id = leg_id.map(|id| id.to_string());
        let handle = self.handle.clone();
        let cancel = self.cancel_token.clone();
        let complete = async move {
            let mut interrupted = false;
            for playback in handles {
                interrupted |= Self::await_playback_done(playback.done, &cancel)
                    .await
                    .map(|result| result.interrupted)
                    .unwrap_or(true);
            }
            Self::dispatch_playback_completion(
                &events,
                &gateway,
                &session_id,
                &target_id,
                &track_id,
                interrupted,
                &handle,
            );
        };
        if await_completion && !loop_playback {
            complete.await;
        } else {
            crate::utils::spawn(complete);
        }
        Ok(())
    }

    async fn handle_stop_playback(&mut self, leg_id: Option<LegId>) -> Result<()> {
        let ids: Vec<_> = match leg_id {
            None => self.legs.keys().cloned().collect(),
            Some(id) if id.as_str() == "both" => self.legs.keys().cloned().collect(),
            Some(id) => vec![id],
        };
        for id in ids {
            if let Some(peer) = self.media_leg(&id) {
                peer.stop_playback().await?;
            }
        }
        Ok(())
    }

    async fn handle_reject(&mut self, leg_id: LegId, reason: Option<String>) -> Result<()> {
        info!(session_id = %self.id, %leg_id, ?reason, "Rejecting call");

        self.require_leg(&leg_id)?;

        let (status_code, reason_phrase) = match reason.as_deref() {
            Some("busy") | Some("Busy") | Some("486") => {
                (StatusCode::BusyHere, Some("Busy Here".to_string()))
            }
            Some("decline") | Some("Decline") | Some("603") => {
                (StatusCode::Decline, Some("Decline".to_string()))
            }
            Some("unavailable") | Some("Unavailable") | Some("480") => (
                StatusCode::TemporarilyUnavailable,
                Some("Temporarily Unavailable".to_string()),
            ),
            Some("reject") | Some("Reject") | Some("403") => {
                (StatusCode::Forbidden, Some("Forbidden".to_string()))
            }
            _ => (StatusCode::Decline, Some("Decline".to_string())),
        };

        if let Some(dialog) = self.caller_dialog.as_ref() {
            if let Err(e) = dialog.reject(Some(status_code), reason_phrase) {
                warn!(session_id = %self.id, %leg_id, error = %e, "Failed to send reject response");
                return Err(anyhow!("Failed to send reject response: {}", e));
            }
        }

        self.update_leg_state(&leg_id, LegState::Ended);

        info!(session_id = %self.id, %leg_id, "Call rejected successfully");
        Ok(())
    }

    async fn handle_ring(&mut self, leg_id: LegId, ringback: Option<RingbackPolicy>) -> Result<()> {
        info!(session_id = %self.id, %leg_id, ?ringback, "Sending ringing indication");

        self.require_leg(&leg_id)?;

        // Handle EarlyMedia policy: send proactive 183 with bridge SDP and audio
        if let Some(RingbackPolicy::EarlyMedia { source }) = &ringback {
            let audio_path = match source {
                MediaSource::File { path } => path.clone(),
                _ => {
                    return Err(anyhow!("EarlyMedia requires a File media source"));
                }
            };
            return self.send_early_media_tone(&audio_path).await;
        }

        self.update_leg_state(&leg_id, LegState::Ringing);

        // DN event: extension ringing

        if let Some(dialog) = self.caller_dialog.as_ref() {
            if let Err(e) = dialog.ringing(None, None) {
                warn!(session_id = %self.id, %leg_id, error = %e, "Failed to send ringing indication");
                return Err(anyhow!("Failed to send ringing indication: {}", e));
            }
        }

        info!(session_id = %self.id, %leg_id, "Ringing indication sent successfully");
        Ok(())
    }

    async fn send_info_to_dialog(
        dialog: &rsipstack::dialog::dialog::Dialog,
        headers: Vec<rsipstack::sip::Header>,
        body: Vec<u8>,
    ) -> Result<()> {
        use rsipstack::dialog::dialog::Dialog;

        match dialog {
            Dialog::Invite(d) => {
                d.info(Some(headers), Some(body))
                    .await
                    .map_err(|e| anyhow::anyhow!("{}", e))?;
            }
            _ => return Err(anyhow!("Unsupported dialog type for DTMF")),
        }
        Ok(())
    }

    /// Send RTP (RFC 2833) DTMF to a leg via the media bridge.

    async fn handle_send_dtmf(&mut self, leg_id: LegId, digits: String) -> Result<()> {
        let valid_digits: Vec<char> = digits
            .chars()
            .filter(|c| matches!(c, '0'..='9' | '*' | '#' | 'A'..='D'))
            .collect();

        if valid_digits.is_empty() {
            return Err(anyhow!("No valid DTMF digits provided: {}", digits));
        }
        let digit_str: String = valid_digits.iter().collect();

        // 1. Preferred: RFC 2833 RTP telephone-events via the media bridge.
        //    The leg emits the DTMF on its own egress transport (SRTP-protected,
        //    negotiated telephone-event PT), regardless of the active route.
        // A service-initiated DTMF (CTI / WS API) represents a keypress on
        // this call, so a running app (IVR menu, CSAT collect, …) must see it
        // exactly like an inbound RTP/SIP-INFO digit would be injected.
        let mut app_notified = false;
        for d in &valid_digits {
            app_notified |= super::util::inject_dtmf_into_app(
                *d,
                leg_id.as_str(),
                &self.id.to_string(),
                &self.app_runtime,
                &self.server.rwi_gateway,
                self.leg_role_of(leg_id.as_str()),
            );
        }
        if let Some(peer) = self.media_leg(&leg_id) {
            match peer.send_dtmf(&digit_str).await {
                Ok(()) => {
                    self.record_dtmf_digits(&valid_digits);
                    info!(session_id = %self.id, %leg_id, digits = %digit_str, "DTMF sent via RTP RFC 2833 telephone-events");
                    return Ok(());
                }
                Err(error) => {
                    warn!(session_id = %self.id, %leg_id, %error, "RTP DTMF failed; falling back to SIP INFO");
                }
            }
        }

        // 2. Fallback: SIP INFO (application/dtmf-relay).
        let dtmf_body = valid_digits
            .iter()
            .map(|d| format!("Signal={}\nDuration=160", d))
            .collect::<Vec<_>>()
            .join("\n");
        let headers = vec![rsipstack::sip::Header::ContentType(
            rsipstack::sip::headers::ContentType::from("application/dtmf-relay"),
        )];

        let info_result: Result<()> = if leg_id == LegId::from("caller") {
            if let Some(dialog) = self.caller_dialog.as_ref() {
                dialog
                    .info(Some(headers), Some(dtmf_body.clone().into_bytes()))
                    .await
                    .map_err(|e| anyhow!("{}", e))?;
            }
            Ok(())
        } else if leg_id == LegId::from("callee") {
            match self.meta.connected_callee_dialog_id.as_ref() {
                Some(dialog_id) => match self.server.dialog_layer.get_dialog(dialog_id) {
                    Some(dlg) => {
                        Self::send_info_to_dialog(&dlg, headers, dtmf_body.into_bytes()).await
                    }
                    None => return Err(anyhow!("Callee dialog not found: {}", dialog_id)),
                },
                None => return Err(anyhow!("No connected callee dialog")),
            }
        } else if app_notified {
            return Ok(());
        } else {
            return Err(anyhow!("No dialog for leg: {}", leg_id));
        };

        match info_result {
            Ok(()) => {
                self.record_dtmf_digits(&valid_digits);
                info!(session_id = %self.id, %leg_id, digits = %digit_str, "DTMF sent via SIP INFO");
            }
            Err(e) => {
                if app_notified {
                    // The running app already consumed the digits; the far
                    // end simply does not support SIP INFO delivery.
                    info!(session_id = %self.id, error = %e, "SIP INFO DTMF failed; app already received digits");
                    return Ok(());
                }
                return Err(anyhow!("Failed to send DTMF: {}", e));
            }
        }

        Ok(())
    }

    async fn handle_reinvite_command(&mut self, leg_id: LegId, sdp: String) -> Result<()> {
        info!(session_id = %self.id, %leg_id, "Handling re-INVITE command");

        self.require_leg(&leg_id)?;

        self.handle_reinvite(rsipstack::sip::Method::Invite, Some(sdp))
            .await?;

        info!(session_id = %self.id, %leg_id, "Re-INVITE command handled");
        Ok(())
    }

    async fn set_track_muted(&mut self, track_id: String, muted: bool) -> Result<()> {
        info!(session_id = %self.id, %track_id, muted, "Setting track mute state");

        let id = self
            .legs
            .keys()
            .find(|id| {
                track_id == id.as_str()
                    || (id.as_str() == "caller" && track_id == Self::CALLER_TRACK_ID)
                    || (id.as_str() == "callee" && track_id == Self::CALLEE_TRACK_ID)
                    || track_id == format!("leg-{}-{}", self.id, id)
            })
            .cloned()
            .ok_or_else(|| anyhow!("Unknown media track: {}", track_id))?;
        let peer = self
            .media_leg(&id)
            .ok_or_else(|| anyhow!("No media for leg {}", id))?;
        if muted {
            if let Some(mb) = self.bridge_mut() {
                if mb.side_for_leg(&id).is_some() {
                    mb.invalidate_route_cache();
                }
            }
            peer.set_egress_source(crate::media::egress::EgressSource::Silence)
                .await?;
        } else {
            self.update_media_path().await;
        }
        Ok(())
    }
    async fn handle_mute_track(&mut self, track_id: String) -> Result<()> {
        self.set_track_muted(track_id, true).await
    }

    async fn handle_unmute_track(&mut self, track_id: String) -> Result<()> {
        self.set_track_muted(track_id, false).await
    }

    fn send_ring_timeout_notification(
        &self,
        offer: Box<rsipstack::dialog::invitation::InviteOption>,
    ) -> Result<()> {
        let token =
            crate::call::sip::ring_timeout_offer(offer.headers.as_deref().unwrap_or_default())
                .ok_or_else(|| anyhow!("Missing ring timeout offer"))?;
        let body = serde_json::to_vec(&serde_json::json!({
            "event": "ring_timeout", "call_id": offer.call_id, "offer": token,
        }))?;
        crate::call::sip::send_call_leg_event(
            &self.server.dialog_layer,
            self.server.endpoint.inner.clone(),
            offer,
            body,
        )
    }

    async fn handle_send_sip_message(&mut self, content_type: String, body: String) -> Result<()> {
        info!(session_id = %self.id, content_type = %content_type, body_len = body.len(), "Sending SIP MESSAGE");

        let headers = vec![rsipstack::sip::Header::ContentType(content_type.into())];
        let body_bytes = body.into_bytes();

        let Some(server_dialog) = self.caller_dialog.as_ref() else {
            warn!(session_id = %self.id, "Cannot send SIP MESSAGE: no inbound caller dialog (UAC mode)");
            return Err(anyhow!("SIP MESSAGE requires an inbound caller dialog"));
        };
        match server_dialog.message(Some(headers), Some(body_bytes)).await {
            Ok(Some(response)) => {
                info!(session_id = %self.id, status = %response.status_code, "SIP MESSAGE sent successfully");
                Ok(())
            }
            Ok(None) => {
                info!(session_id = %self.id, "SIP MESSAGE sent (no response)");
                Ok(())
            }
            Err(e) => {
                error!(session_id = %self.id, error = %e, "Failed to send SIP MESSAGE");
                Err(anyhow!("Failed to send SIP MESSAGE: {}", e))
            }
        }
    }

    async fn handle_send_sip_notify(
        &mut self,
        event: String,
        content_type: String,
        body: String,
    ) -> Result<()> {
        info!(session_id = %self.id, event = %event, content_type = %content_type, body_len = body.len(), "Sending SIP NOTIFY");

        let headers = vec![
            rsipstack::sip::Header::Other("Event".into(), event),
            rsipstack::sip::Header::ContentType(content_type.into()),
        ];
        let body_bytes = body.into_bytes();

        let Some(server_dialog) = self.caller_dialog.as_ref() else {
            warn!(session_id = %self.id, "Cannot send SIP NOTIFY: no inbound caller dialog (UAC mode)");
            return Err(anyhow!("SIP NOTIFY requires an inbound caller dialog"));
        };
        match server_dialog.notify(Some(headers), Some(body_bytes)).await {
            Ok(Some(response)) => {
                info!(session_id = %self.id, status = %response.status_code, "SIP NOTIFY sent successfully");
                Ok(())
            }
            Ok(None) => {
                info!(session_id = %self.id, "SIP NOTIFY sent (no response)");
                Ok(())
            }
            Err(e) => {
                error!(session_id = %self.id, error = %e, "Failed to send SIP NOTIFY");
                Err(anyhow!("Failed to send SIP NOTIFY: {}", e))
            }
        }
    }

    async fn handle_send_sip_options_ping(&mut self) -> Result<()> {
        info!(session_id = %self.id, "Sending SIP OPTIONS ping");

        let Some(server_dialog) = self.caller_dialog.as_ref() else {
            debug!(session_id = %self.id, "Skipping caller OPTIONS ping (UAC mode)");
            return Ok(());
        };
        match server_dialog
            .request(rsipstack::sip::Method::Options, None, None)
            .await
        {
            Ok(Some(response)) => {
                let status_code = u16::from(response.status_code);
                if StatusCode::from(status_code).kind()
                    == rsipstack::sip::StatusCodeKind::Successful
                {
                    info!(session_id = %self.id, status = status_code, "SIP OPTIONS ping successful");
                    Ok(())
                } else {
                    warn!(session_id = %self.id, status = status_code, "SIP OPTIONS ping returned error");
                    Err(anyhow!("OPTIONS ping failed with status: {}", status_code))
                }
            }
            Ok(None) => {
                info!(session_id = %self.id, "SIP OPTIONS ping sent (no response)");
                Ok(())
            }
            Err(e) => {
                error!(session_id = %self.id, error = %e, "Failed to send SIP OPTIONS ping");
                Err(anyhow!("Failed to send OPTIONS ping: {}", e))
            }
        }
    }
    async fn handle_hold(
        &mut self,
        leg_id: LegId,
        music: Option<crate::call::domain::MediaSource>,
    ) -> Result<()> {
        info!(session_id = %self.id, %leg_id, ?music, "Handling hold with SDP renegotiation");

        self.require_leg(&leg_id)?;

        // Fall back through the standard hold-music chain (X-Hold-Music
        // header/extension -> [proxy].hold_music -> built-in default) so the
        // held party always hears hold audio instead of silence.
        let music = music.or_else(|| self.resolve_hold_music(&[]));

        // Transfer-room held leg: the hold music flows through the
        // conference bridge's hold gate (the mixer feed is substituted in
        // place) — no leg-level hold source, and the room lifecycle is
        // untouched. Scoped to the transfer room (partner bound); real
        // conference holds keep the pre-existing behavior.
        let room_hold = self.transfer_partner.is_some()
            && self.legs.conference_bridge_handle(&leg_id).is_some();
        if room_hold {
            if let Some(handle) = self.legs.conference_bridge_handle(&leg_id) {
                handle.set_hold(true);
                info!(
                    session_id = %self.id,
                    %leg_id,
                    "Transfer-room hold gate engaged — hold music replaces the mixer feed"
                );
            }
        }

        let hold_sdp = self.generate_sdp_for_side(&leg_id, true)?;

        match self.send_reinvite_to_leg(&leg_id, hold_sdp).await {
            Ok(_) => {
                self.update_leg_state(&leg_id, LegState::Hold);
                info!(session_id = %self.id, %leg_id, "Hold re-INVITE sent successfully");

                if !self.notify_mirror_hold_owner(&leg_id, true) {
                    if !self.server.session_hooks.is_empty() {
                        let ctx = self.session_hook_ctx();
                        let leg_id_str = leg_id.to_string();
                        for hook in self.server.session_hooks.iter() {
                            hook.on_call_held(&ctx, &leg_id_str).await;
                        }
                    }

                    // Core hold event — agent attribution (agent_id / agent_name /
                    // queue_id) is injected from the RWI call meta published at
                    // ringing/connected time (replaces the former `cc_held`).
                    self.emit_typed_rwi_event(&crate::rwi::CallHeld {
                        leg_role: self.leg_role_of(leg_id.as_str()),
                        call_id: self.context.session_id.clone(),
                        leg_id: leg_id.to_string(),
                    });
                }

                // Switch the held leg's media egress to hold music (looping) or
                // CNG/silence. Mirrors propagate_hold_to_callee / _to_caller: without
                // this the leg stays on EgressSource::RewriteRelay, which parks the
                // ptime-paced egress loop and emits nothing to the held party.
                // Transfer-room legs instead hold through the conference
                // bridge's hold gate — the gate replaces the mixer feed with
                // hold music in place, so a leg-level hold source would only
                // fight it.
                if room_hold {
                    self.apply_hold_recording_routes();
                } else {
                    self.apply_hold_media(&leg_id, music).await?;
                }
                Ok(())
            }
            Err(e) => {
                warn!(session_id = %self.id, %leg_id, error = %e, "Failed to send hold re-INVITE");
                Err(e)
            }
        }
    }

    /// Media-only hold: switch egress to hold music / CNG without a
    /// re-INVITE (shared by hold and the attended-REFER rollback).
    pub(super) async fn apply_hold_media(
        &mut self,
        leg_id: &LegId,
        music: Option<crate::call::domain::MediaSource>,
    ) -> Result<()> {
        let Some(peer) = self.media_leg(leg_id) else {
            return Ok(());
        };
        if self
            .bridge()
            .is_some_and(|mb| mb.side_for_leg(leg_id).is_some())
        {
            if let Some(mb) = self.bridge_mut() {
                mb.unbridge().await?;
            }
        }
        peer.pause_rtp_timeout();
        peer.set_ingress_quiet_expected(true);
        let music = music.or_else(|| self.resolve_hold_music(&[]));
        let source = match &music {
            Some(crate::call::domain::MediaSource::File { path })
            | Some(crate::call::domain::MediaSource::Url { url: path }) => {
                let resolved = if path.starts_with("http://") || path.starts_with("https://") {
                    path.clone()
                } else {
                    Self::resolve_audio_file_path(path)
                };
                match crate::media::audio_source::FileAudioSource::new(resolved, true).await {
                    Ok(audio) => crate::media::egress::EgressSource::Media {
                        audio: Box::new(audio),
                        loop_playback: true,
                        on_end: None,
                    },
                    Err(error) => {
                        warn!(session_id = %self.id, %leg_id, %error, "Hold music failed; using silence");
                        crate::media::egress::EgressSource::Silence
                    }
                }
            }
            _ => crate::media::egress::EgressSource::Silence,
        };
        match source {
            crate::media::egress::EgressSource::Media {
                audio,
                loop_playback,
                ..
            } => {
                peer.play_media(audio, loop_playback).await?;
            }
            source => peer.set_egress_source(source).await?,
        }
        // The bridge is down: retarget the recorder so the hold window keeps
        // both parties' live mic audio instead of going silent.
        self.apply_hold_recording_routes();
        Ok(())
    }

    /// While held, the recording keeps only the hold music (xlsx 表(2) P13,
    /// Q2.A 口径「保持期录音只留保持音」): both parties' live mics stay out
    /// of the hold window — speech during hold is not call content — and the
    /// held party's own lane continues with what they actually hear (the MOH
    /// egress). This replaces the earlier keep-live-mics tradeoff: the held
    /// window previously recorded both mics, which surfaced the far party's
    /// voice in the agent's recording while they were supposed to be on hold.
    /// Consult/private legs keep their (None, None) routes — the privacy
    /// property of `hold_recording_*_without_private_speech` is preserved.
    pub(crate) fn apply_hold_recording_routes(&self) {
        let caller_id = LegId::from("caller");
        let retained_leg = self.conference.as_ref()
            .filter(|_| self.transfer_partner.is_some())
            .map(|room| &room.leg_id);
        for (id, leg) in self.legs.iter() {
            let Some(media) = self.media_leg(id) else {
                continue;
            };
            if leg.state == LegState::Hold && retained_leg.is_none_or(|retained| retained == id) {
                // Held party: drop their mic (ingress), keep the music they
                // hear (egress) on their own lane so the recording timeline
                // mirrors their experience (voice → MOH → voice).
                let lane = if *id == caller_id {
                    crate::media::media_recorder::CaptureChannel::Caller
                } else {
                    crate::media::media_recorder::CaptureChannel::Callee
                };
                media.ingress_tap().set_capture_route(None, Some(lane));
            } else {
                media.ingress_tap().set_capture_route(None, None);
            }
        }
    }

    /// Capture bridged audio at the caller tap, or the retained room leg
    /// after an attended handoff. Disable all other taps.
    pub(crate) fn restore_recording_routes(&self) {
        use crate::media::media_recorder::CaptureChannel::{Callee, Caller};
        let recorded_leg = self.conference.as_ref()
            .filter(|_| self.transfer_partner.is_some())
            .map(|room| room.leg_id.clone())
            .unwrap_or_else(|| LegId::from("caller"));
        for (id, _) in self.legs.iter() {
            if let Some(leg) = self.media_leg(id) {
                let route = if *id != recorded_leg {
                    (None, None)
                } else if id.as_str() == "caller" {
                    (Some(Caller), Some(Callee))
                } else {
                    (Some(Callee), Some(Caller))
                };
                leg.ingress_tap().set_capture_route(route.0, route.1);
            }
        }
    }

    pub(crate) async fn handle_unhold(&mut self, leg_id: LegId) -> Result<()> {
        info!(session_id = %self.id, %leg_id, "Handling unhold with SDP renegotiation");

        self.require_leg(&leg_id)?;

        let Some(leg) = self.legs.get(&leg_id) else {
            warn!(session_id = %self.id, %leg_id, "Leg disappeared between require_leg and access");
            return Err(anyhow::anyhow!("Leg not found: {}", leg_id));
        };
        if leg.state != LegState::Hold {
            // Leg state may have drifted from the media config; when the pair
            // exists but the route is down, unhold must still restore it.
            let media_bridge_paired = self
                .media
                .bridge
                .as_ref()
                .is_some_and(|mb| mb.leg(LegSide::A).is_some() && mb.leg(LegSide::B).is_some());
            let held_media_config = self.conference_bridge.conf_id.is_none()
                && !self.bridge().is_some_and(|mb| mb.is_bridged())
                && (self.bridge.legs.len() == 2 || media_bridge_paired);
            if !held_media_config {
                info!(session_id = %self.id, %leg_id, state = ?leg.state, "Leg is not on hold, skipping unhold");
                return Ok(());
            }
            info!(session_id = %self.id, %leg_id, state = ?leg.state,
                "Unhold: leg state drifted from media config — restoring media path without re-INVITE");
            self.update_leg_state(&leg_id, LegState::Connected);
            if self.bridge.legs.len() != 2
                && let Some(mb) = self.media.bridge.as_ref()
            {
                let pair: Vec<LegId> = [mb.leg(LegSide::A), mb.leg(LegSide::B)]
                    .into_iter()
                    .flatten()
                    .map(|leg| leg.id().clone())
                    .collect();
                if pair.len() == 2 {
                    self.bridge = BridgeConfig::bridge(pair[0].clone(), pair[1].clone());
                }
            }
            if self.conference_bridge.conf_id.is_none() {
                self.update_media_path().await;
            }
            if let Some(peer) = self.media_leg(&leg_id) {
                peer.resume_rtp_timeout();
                peer.set_ingress_quiet_expected(false);
            }
            return Ok(());
        }

        // Transfer-room held leg: release the hold gate — the forward loop
        // switches back to the mixer feed in place (no re-join, no leg-level
        // source swap; the room lifecycle is untouched).
        if self.transfer_partner.is_some()
            && let Some(handle) = self.legs.conference_bridge_handle(&leg_id)
        {
            handle.set_hold(false);
            info!(
                session_id = %self.id,
                %leg_id,
                "Transfer-room hold gate released — mixer feed restored"
            );
        }

        let unhold_sdp = self.generate_sdp_for_side(&leg_id, false)?;
        self.send_reinvite_to_leg(&leg_id, unhold_sdp).await?;

        // Joining Charlie already selected mixer output. Resume direct A/B
        // only when consultation was cancelled and the mixer was left.
        self.update_leg_state(&leg_id, LegState::Connected);
        // Direct-dialed calls select the media pair directly and never
        // populate the logical bridge (see the ResumeMedia recovery).
        // Unhold is an explicit request to resume audio — recover the pair
        // from the live media bridge so the route actually comes back.
        if self.bridge.legs.len() != 2
            && let Some(mb) = self.media.bridge.as_ref()
        {
            let pair: Vec<LegId> = [mb.leg(LegSide::A), mb.leg(LegSide::B)]
                .into_iter()
                .flatten()
                .map(|leg| leg.id().clone())
                .collect();
            if pair.len() == 2 {
                info!(
                    session_id = %self.id,
                    leg_a = %pair[0], leg_b = %pair[1],
                    "Unhold: logical bridge pair missing — recovered from media bridge"
                );
                self.bridge = BridgeConfig::bridge(pair[0].clone(), pair[1].clone());
            }
        }
        if self.conference_bridge.conf_id.is_none() {
            self.update_media_path().await;
        }
        if let Some(peer) = self.media_leg(&leg_id) {
            peer.resume_rtp_timeout();
            peer.set_ingress_quiet_expected(false);
        }
        self.update_leg_state(&leg_id, LegState::Connected);
        if !self.notify_mirror_hold_owner(&leg_id, false) {
            if !self.server.session_hooks.is_empty() {
                let ctx = self.session_hook_ctx();
                let leg_id_str = leg_id.to_string();
                for hook in self.server.session_hooks.iter() {
                    hook.on_call_unheld(&ctx, &leg_id_str).await;
                }
            }
            // Core unhold event (replaces the former `cc_unheld`).
            self.emit_typed_rwi_event(&crate::rwi::CallUnheld {
                leg_role: self.leg_role_of(leg_id.as_str()),
                call_id: self.context.session_id.clone(),
                leg_id: leg_id.to_string(),
            });
        }
        self.restore_recording_routes();
        Ok(())
    }

    /// Send a re-INVITE (e.g. hold/unhold SDP) to the dialog of the target leg
    /// ("caller" → the primary caller dialog; "callee" → the callee dialog).
    async fn send_reinvite_to_leg(&mut self, leg_id: &LegId, sdp: String) -> Result<()> {
        let has_dialog = if leg_id.as_str() == "caller" {
            self.caller_dialog.is_some()
        } else {
            matches!(
                self.legs.get_dialog(leg_id),
                Some(rsipstack::dialog::dialog::Dialog::Invite(_))
            )
        };
        if !has_dialog {
            debug!(session_id = %self.id, %leg_id, "No dialog to re-INVITE for leg");
            return Ok(());
        }
        let headers = Self::sdp_headers();
        match self
            .send_mid_dialog_request_to_leg(
                leg_id,
                rsipstack::sip::Method::Invite,
                headers,
                Some(sdp.into_bytes()),
            )
            .await?
        {
            Some(response) => {
                let status = response.status_code.code();
                if StatusCode::from(status).kind() == rsipstack::sip::StatusCodeKind::Successful {
                    info!(session_id = %self.id, status = %status, "re-INVITE accepted");
                    Ok(())
                } else {
                    Err(anyhow!("re-INVITE rejected with status {}", status))
                }
            }
            None => Err(anyhow!("re-INVITE timed out")),
        }
    }
}

/// Restrict an outgoing SDP's audio codec list to `codec` (keeping the
/// telephone-event PT), so a hold/unhold re-INVITE cannot re-open codec
/// negotiation.
///
/// RFC 3264 §8 allows re-offering a subset of the already-negotiated codecs.
/// Holding/resuming must not silently switch codecs: the anchored media path
/// (conference-room bridge encoder, transcoder profile, recorder) keeps the
/// codec armed when the leg joined/bridged, while the leg's egress sender
/// stamps the freshly negotiated payload type on those bytes — the peer then
/// decodes a foreign payload as its new codec (audible broadband noise after
/// hold/resume; production 2026-11-14 transfer-room calls over TURN).
///
/// Returns the SDP untouched when there is nothing to pin or the rewrite is
/// not applicable.
pub(super) fn pin_sdp_codec(sdp: String, codec: Option<audio_codec::CodecType>) -> String {
    use crate::media::negotiate::MediaNegotiator;

    let Some(codec) = codec else {
        return sdp;
    };
    let codecs = MediaNegotiator::build_codec_list_from_offer(&sdp, &[codec]);
    MediaNegotiator::rewrite_sdp_codec_list(&sdp, &codecs).unwrap_or(sdp)
}

impl Drop for SipSession {
    fn drop(&mut self) {
        self.cancel_token.cancel();

        // Cancel the running app's event loop synchronously. On the normal
        // path cleanup() → stop_app() already cancelled it (so this is a
        // no-op), but on abnormal teardown (task abort/panic) the app loop
        // would otherwise keep blocking on its event channel and retain
        // ApplicationContext.
        self.app_runtime.cancel_sync();

        // Safety net for task abort, panic, or runtime shutdown before cleanup.
        self.concurrent_call_lease.release_all();
        // Routed-leg leases release their permits when dropped (each permit is
        // an OwnedSemaphorePermit). Drain explicitly to free slots promptly.
        self.transient_leases.clear();

        self.callee_guards.clear();

        self.callee_event_tx = None;

        self.callee_dialogs.clear();
        self.meta.connected_callee_dialog_id = None;
        self.timers.clear();
        self.timer_queue.clear();
        self.timer_keys.clear();

        if let Some(conf_id) = self.conference_bridge.conf_id.clone()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let server = self.server.conference_server.clone();
            let participants: Vec<_> = self
                .legs
                .keys()
                .map(|id| self.participant_leg(id))
                .collect();
            runtime.spawn(async move {
                let conf_id = crate::call::runtime::ConferenceId::from(conf_id.as_str());
                for participant in participants {
                    let _ = server.remove_participant(&conf_id, &participant).await;
                }
            });
        }
        // Stop conference bridges (safety net — cancel only, since we can't
        // .await in Drop)
        self.conference_bridge.stop_bridge();
        self.teardown_external_bridge("session drop");
        self.legs.stop_all_conference_bridge_handles();

        // Media bridge — torn down explicitly under catch_unwind so a teardown
        // panic during an already-unwinding (failed) test cannot double-panic.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(mut mb) = self.media.bridge.take() {
                mb.close();
            }
        }));

        // Abort leg-specific spawned tasks so they can't outlive the session.
        for (_, handles) in self.legs.drain_tasks() {
            for handle in handles {
                handle.abort();
            }
        }

        // Safety net: ensure the registry entry is always removed even if
        // cleanup() was never called (e.g. tokio task cancellation).
        self.server
            .active_call_registry
            .remove_if_current(&self.context.session_id, self.registry_instance);

        // Safety net: release any concurrency slots still held (cleanup() takes
        // them on the happy path, so this is empty in that case). Drop can't
        // await, so spawn a best-effort release task.
        let remaining_holds = std::mem::take(&mut *self.context.dialplan.concurrency_holds.lock());
        if !remaining_holds.is_empty() {
            if let Some(limiter) = self.server.frequency_limiter.clone() {
                if tokio::runtime::Handle::try_current().is_ok() {
                    crate::utils::spawn(async move {
                        crate::call::policy::PolicyGuard::release_concurrency_holds(
                            &remaining_holds,
                            limiter.as_ref(),
                        )
                        .await;
                    });
                }
            }
        }

        // engine session is cleaned up by media_session_guard's Drop (RAII).

        self.collect_replaced_recordings();

        // Safety net: send CDR if cleanup() was never called
        // (e.g. tokio task cancellation, B2BUA session stuck in process()).
        if !self.cdr_sent.load(std::sync::atomic::Ordering::Relaxed) {
            if let Some(reporter) = &self.reporter {
                let snapshot = self.record_snapshot();
                let guard = self.server.rwi_gateway.as_ref().map(|gateway| {
                    crate::rwi::RwiCallRecordGuard::for_session(
                        gateway,
                        self.context.session_id.clone(),
                        &self.server.active_call_registry,
                        self.registry_instance,
                        !self.shares_root_session_key(&self.context.session_id),
                    )
                });
                reporter.report_with_rwi_guard(snapshot, guard);
                self.cdr_sent
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                debug!(session_id = %self.context.session_id, "CDR sent from Drop safety net");
            }
        }

        // RWI cleanup is owned by the CallRecord guard created by the reporter
        // above, or by the originate task for UAC sessions without a reporter.
    }
}

#[cfg(test)]
#[path = "tests/mod.rs"]
mod tests;

#[cfg(test)]
mod route_via_home_proxy_tests {
    use super::*;
    use rsipstack::sip::HostWithPort;

    fn sip_addr(addr: &str) -> SipAddr {
        SipAddr {
            r#type: None,
            addr: HostWithPort::try_from(addr).unwrap(),
        }
    }

    fn target_with_home(home: &str) -> Location {
        Location {
            home_proxy: Some(sip_addr(home)),
            ..Default::default()
        }
    }

    #[test]
    fn peer_home_routes_via_home_node_even_when_connections_know_the_address() {
        // Regression: the self check used live `endpoint.get_addrs()`, which
        // mixes in remote addresses of active connections — a peer node's
        // home address this node once connected to looked "local" and the
        // INVITE was pushed into another node's WebSocket (black-holed).
        // Self detection now relies on the deterministic cluster_self_addr.
        let target = target_with_home("172.25.224.232:15060");
        let cluster_self = sip_addr("172.25.225.2:15060");

        assert!(SipSession::route_via_home_proxy(
            &target,
            true,
            Some(&cluster_self)
        ));
    }

    #[test]
    fn own_cluster_address_delivers_locally() {
        let target = target_with_home("172.25.225.2:15060");
        let cluster_self = sip_addr("172.25.225.2:15060");

        assert!(!SipSession::route_via_home_proxy(
            &target,
            true,
            Some(&cluster_self)
        ));
    }

    #[test]
    fn fallback_identity_mirrors_registrar_stamping() {
        // When cluster self resolution fails the registrar stamps
        // default_contact_uri (the NAT/external address) as home_proxy, so
        // the fallback identity must be that same address: a home equal to
        // it is OUR registration (deliver locally), a peer's external home
        // is remote — regardless of any address this node happens to hold
        // connections to.
        let own_contact = sip_addr("116.62.75.161:15060");
        assert!(!SipSession::route_via_home_proxy(
            &target_with_home("116.62.75.161:15060"),
            true,
            Some(&own_contact)
        ));
        assert!(SipSession::route_via_home_proxy(
            &target_with_home("116.62.250.247:15060"),
            true,
            Some(&own_contact)
        ));
    }

    #[test]
    fn unknown_identity_routes_to_home_node() {
        // Without any identity the home node is authoritative for its own
        // registrations — forward there instead of guessing.
        assert!(SipSession::route_via_home_proxy(
            &target_with_home("172.25.224.232:15060"),
            true,
            None
        ));
    }

    #[test]
    fn no_cluster_or_no_home_proxy_never_routes_away() {
        let target = target_with_home("172.25.224.232:15060");
        let cluster_self = sip_addr("172.25.225.2:15060");

        assert!(!SipSession::route_via_home_proxy(
            &target,
            false,
            Some(&cluster_self)
        ));

        let no_home = Location::default();
        assert!(!SipSession::route_via_home_proxy(
            &no_home,
            true,
            Some(&cluster_self)
        ));
    }
}

#[cfg(test)]
#[path = "tests/queue_diagnostics_tests.rs"]
mod queue_diagnostics_tests;

#[cfg(test)]
mod consult_state_marker_tests {
    use super::*;

    #[test]
    fn consult_state_marker_from_headers_matches_marker_value() {
        let headers: rsipstack::sip::Headers = vec![
            rsipstack::sip::Header::UserToUser("consult-state=merged".into()),
        ]
        .into();
        let phase = SipSession::consult_state_marker_from_headers(&headers);
        assert_eq!(
            phase,
            Some(("merged", false)),
            "typed UserToUser header must yield the marker phase"
        );

        let headers: rsipstack::sip::Headers = vec![rsipstack::sip::Header::Other(
            "User-to-User".into(),
            "consult-state=talk".into(),
        )]
        .into();
        let phase = SipSession::consult_state_marker_from_headers(&headers);
        assert_eq!(phase, Some(("talk", false)), "Other-form header also matches");
    }
}
