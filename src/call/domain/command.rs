//! Unified CallCommand - the single command type for session control
//!
//! This enum represents all possible commands that can be sent to a session.
//! It serves as the unified interface between:
//! - RWI (Realtime WebSocket Interface)
//! - Console/HTTP API
//! - Internal event handling
//!
//! ## Design Notes
//!
//! 1. Commands are protocol-agnostic - adapters translate from external protocols
//! 2. Each command has explicit leg targeting via `LegId`
//! 3. Media commands include capability-aware options

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tokio::sync::{mpsc, oneshot};

use super::{HangupCommand, LegId, MediaSource, RingbackPolicy};

/// The replaced session's dialog toward the transfer target, as reported by
/// `CallCommand::QueryTransferTargetDialog` (REFER-Replaces takeover).
///
/// `remote_registered` distinguishes the two topologies: `false` means the
/// target UA holds THIS dialog directly (same-node — stamp it verbatim);
/// `true` means the leg was routed to a peer node's home proxy, so the
/// dialog the TARGET UA actually holds lives on that peer's cluster child
/// and must be resolved cross-node (`cluster/query_transfer_target_dialog`)
/// before stamping — a hop-dialog stamp can never match at the target UA.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferTargetDialog {
    pub call_id: String,
    pub local_tag: String,
    pub remote_tag: String,
    /// True when the target leg is a cluster hop (`Leg::remote_registered`).
    #[serde(default)]
    pub remote_registered: bool,
    /// Root session id of the reporting session; binds the cross-node query
    /// to the right logical call so a peer never returns another call's
    /// dialog for the same extension.
    #[serde(default)]
    pub root_session_id: String,
    /// True when the dialog came from a leg whose ENDPOINT matches the
    /// dialed target user. `false` = the callee-leg fallback answer — good
    /// enough for the same-session takeover query, but a peer scan must
    /// NEVER accept it (an unrelated session on the same logical root —
    /// e.g. the queue call holding the transferor's leg — would answer with
    /// the transferor's dialog and poison the stamp).
    #[serde(default)]
    pub endpoint_matched: bool,
}

impl TransferTargetDialog {
    /// Build from a dialog id (local resolution path).
    pub fn from_dialog_id(
        id: &rsipstack::dialog::DialogId,
        remote_registered: bool,
        root_session_id: impl Into<String>,
    ) -> Self {
        Self {
            call_id: id.call_id.clone(),
            local_tag: id.local_tag.clone(),
            remote_tag: id.remote_tag.clone(),
            remote_registered,
            root_session_id: root_session_id.into(),
            endpoint_matched: false,
        }
    }

    /// Mark the answer as endpoint-matched (the leg's remote user IS the
    /// dialed target) — the peer-scan acceptance requires this.
    pub fn endpoint_matched(mut self) -> Self {
        self.endpoint_matched = true;
        self
    }
}

/// The party that already answered the replaced (consult) session, as
/// reported by `CallCommand::QueryAnsweredConsultTarget` — the attended-
/// REFER gate's input for choosing between the R1 app hand-off and the
/// RFC 3891 takeover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnsweredConsultTarget {
    /// User part of the answered leg's endpoint (e.g. the dispatched
    /// agent's extension; an application leg carries its target user).
    pub endpoint_user: String,
    /// Full endpoint for diagnostics.
    pub endpoint: String,
}

/// Declared intent of a session-originated dial (`CallCommand::LegAdd`).
///
/// Set by the DIALING side (the app / API that issues the command) so the
/// session knows how to treat the new leg without inferring from session
/// context: queue-dispatched agent legs and consult legs get the primary
/// session id as their SIP Call-ID and an explicit RWI `leg_role`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegPurpose {
    /// Queue / skill-group dispatch: the dialed party is a CC agent.
    Agent,
    /// Consult (attended transfer) leg: agent B consulting target C.
    Consult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferOutcome {
    /// Legacy catch-all when the transfer target never connected.
    NotConnected,
    /// Target connected and later ended (caller may resume IVR).
    TargetEnded,
    /// Connected target was ended by its configured segment-duration limit.
    MaxDuration,
    /// CPA: callee busy / rejected the call (SIP 486/600/603…).
    Busy,
    /// CPA: ring timeout / temporarily unavailable (SIP 408/480…).
    NoAnswer,
    /// CPA: other 4xx/5xx/6xx dial failure.
    Failed,
    /// CPA: request cancelled before answer (SIP 487).
    Cancelled,
}

/// Optional deadlines for a synchronous SIP transfer; omitted values preserve existing policy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferTimeouts {
    pub connect_timeout_ms: Option<std::num::NonZeroU64>,
    pub max_duration_ms: Option<std::num::NonZeroU64>,
}

impl TransferOutcome {
    /// Map a SIP final response status to a CPA-oriented transfer outcome.
    pub fn from_sip_status(status: u16) -> Self {
        match status {
            486 | 600 | 603 => Self::Busy,
            487 => Self::Cancelled,
            408 | 480 | 484 | 485 | 604 => Self::NoAnswer,
            0 => Self::NotConnected,
            _ if (400..700).contains(&status) => Self::Failed,
            _ => Self::NotConnected,
        }
    }

    /// Best-effort parse of dial/REFER error strings that embed a SIP status.
    pub fn from_error_message(msg: &str) -> Self {
        // Prefer explicit "status NNN" / "failed: NNN " patterns from transfer.rs.
        for token in msg.split(|c: char| !c.is_ascii_digit()) {
            if token.len() == 3
                && let Ok(code) = token.parse::<u16>()
                && (400..700).contains(&code)
            {
                return Self::from_sip_status(code);
            }
        }
        if msg.to_ascii_lowercase().contains("timeout")
            || msg.to_ascii_lowercase().contains("timed out")
        {
            return Self::NoAnswer;
        }
        Self::NotConnected
    }
}

/// Type aliases for the CallCommand channel ends.
pub type CallCommandTx = mpsc::Sender<CallCommand>;
pub type CallCommandRx = mpsc::Receiver<CallCommand>;

/// Where an outgoing leg was dialed (its INVITE options), so a request can
/// be sent to the same device outside the call's dialog.
pub struct DeviceDialTarget(pub Box<rsipstack::dialog::invitation::InviteOption>);

impl std::fmt::Debug for DeviceDialTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DeviceDialTarget")
            .field(&self.0.callee.to_string())
            .finish()
    }
}

/// Unified command for session control
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CallCommand {
    /// Internal typed live queue query; unavailable through wire command adapters.
    #[serde(skip)]
    QueueDispatchDiagnostic {
        request: crate::call::app::QueueDiagnosticRequest,
    },

    /// Internal self-command: the retained-commit UPDATE the session sent to
    /// the registration node came back refused (any failed
    /// `accept_attended_commit` gate → 409/481). The actor closes the
    /// retained outcome promise it kept when reporting (the consumer of the
    /// `retained` outcome would otherwise wait for the never-armed handoff
    /// fact until the session ends). Never serialized onto the wire.
    #[serde(skip)]
    RetainedCommitRejected {
        leg: crate::call::domain::LegId,
    },

    /// Recovery-only origination, revalidated by the session when actually executed.
    #[serde(skip)]
    QueueRecoveryDial {
        request_id: String,
        app_execution_id: u64,
        deadline: tokio::time::Instant,
        command: Box<CallCommand>,
    },

    /// Internal application source; never accepted or emitted by wire adapters.
    #[serde(skip)]
    FromApplication { command: Box<CallCommand> },
    // ============================================================================
    // Basic Call Control
    // ============================================================================
    /// Answer an incoming call leg
    Answer {
        /// The leg to answer
        leg_id: LegId,
    },

    /// Reject an incoming call leg
    Reject {
        /// The leg to reject
        leg_id: LegId,
        /// Optional rejection reason
        reason: Option<String>,
    },

    /// Start ringing indication (send 180 Ringing)
    Ring {
        /// The leg to ring
        leg_id: LegId,
        /// Ringback policy (how to handle ringback tone)
        ringback: Option<RingbackPolicy>,
    },

    /// Hangup the session or a specific leg
    Hangup(HangupCommand),

    /// Bridge two legs together
    Bridge {
        /// First leg (A-leg)
        leg_a: LegId,
        /// Second leg (B-leg)
        leg_b: LegId,
        /// Bridge mode
        mode: P2PMode,
    },

    /// Remove a leg from its bridge
    Unbridge {
        /// The leg to unbridge
        leg_id: LegId,
    },

    /// Bridge two legs from different sessions (cross-session P2P).
    /// Used when downgrading from a conference to P2P after transfer completion.
    BridgeCrossSession {
        /// First session ID
        session_a: String,
        /// First leg ID within session_a
        leg_a: LegId,
        /// Second session ID
        session_b: String,
        /// Second leg ID within session_b
        leg_b: LegId,
    },

    /// Transfer a leg to a target (blind transfer)
    Transfer {
        /// The leg to transfer
        leg_id: LegId,
        /// Transfer target (SIP URI or endpoint)
        target: String,
        /// Whether this is an attended transfer
        attended: bool,
    },

    /// Run an internal blind transfer and report its actual execution result.
    TransferWithCompletion {
        leg_id: LegId,
        target: String,
        headers: HashMap<String, String>,
        #[serde(skip)]
        completion: Option<oneshot::Sender<std::result::Result<(), String>>>,
    },

    TransferAwaitResult {
        leg_id: LegId,
        target: String,
        headers: HashMap<String, String>,
        #[serde(default)]
        timeouts: Option<TransferTimeouts>,
    },

    /// Customer-anchored blind transfer (CC `POST /cc/calls/{id}/transfer`).
    ///
    /// The CUSTOMER — the party that keeps talking — is preserved while the
    /// AGENT leg is released. The target is handed the call in-session
    /// (IVR / queue / route point / conference / voicemail / …) or dialed
    /// (SIP). The session resolves the agent leg from the CC attribution
    /// (`resolved_agent_id` / the hook-published `agent_id`) with a
    /// single-stamped-leg fallback, so the API shares the SIP REFER strategy
    /// (`handle_blind_transfer`) instead of hard-coding `caller` == customer.
    BlindTransferCustomer {
        target: String,
        #[serde(default)]
        headers: HashMap<String, String>,
        /// Require unresolved destinations to match a configured application or forwarding route.
        #[serde(default)]
        application_only: bool,
        /// The agent whose client issued this transfer (CTI operator). The
        /// session resolves the TRANSFEROR leg from this identity first —
        /// never from positional caller/callee roles: on agent-dialed calls
        /// the agent IS the caller, and an A2A session's CC attribution may
        /// name the callee instead.
        #[serde(default, skip)]
        operator_agent: Option<String>,
        /// The CTI request's `call_id` — the operator's OWN dialog Call-ID.
        /// Highest-priority transferor hint: the operation names the leg it
        /// acts on, independent of stamps or CC attribution.
        #[serde(default, skip)]
        operator_leg_hint: Option<String>,
        #[serde(skip)]
        completion: Option<oneshot::Sender<crate::call::runtime::CommandResult>>,
    },

    /// Complete an attended transfer
    TransferComplete {
        /// The consultation leg
        consult_leg: LegId,
    },

    /// Cancel an attended transfer
    TransferCancel {
        /// The consultation leg to hangup
        consult_leg: LegId,
    },

    /// Complete a cross-session attended transfer by migrating a leg into a conference.
    /// This is used in the BC -> ABC conference flow where leg_c from session2
    /// needs to be migrated into a conference that also includes legs from session1.
    TransferCompleteCrossSession {
        /// The session ID containing the leg to migrate
        from_session: String,
        /// The leg ID within from_session to migrate
        leg_id: LegId,
        /// The target conference ID to migrate the leg into
        into_conference: String,
    },

    /// Mark this logical call as transferred (inbound REFER blind transfer,
    /// consultative transfer / 3-way merge). Sticky; post-call hooks (CSAT
    /// survey) suppress surveys on transferred legs.
    MarkTransferred,

    /// Update the queue metadata on the session ("排了哪个队列就设置哪个"):
    /// after an overflow / escalation stage joins another skill group, the
    /// queue app pushes the newly-joined group so CDR, agent screen-pop and
    /// REST context queries reflect the CURRENT queue. Fields absent (None)
    /// are left unchanged. Existing non-queue context fields (ivr_node_id,
    /// ticket_id, customer_id) are always preserved.
    UpdateQueueMeta {
        /// Machine queue id to set (e.g. the overflow group id).
        queue_name: Option<String>,
        /// Display label to set.
        queue_label: Option<String>,
        /// Current skill-group id to set.
        skill_group_id: Option<String>,
    },

    /// Pin the CC agent attribution for a leg the queue is about to dial.
    ///
    /// Written by the queue app BEFORE the agent INVITE goes out so that the
    /// session-level `call_ringing` event — emitted on the agent leg's 180,
    /// possibly before the CC session hook runs — is enriched with the
    /// `agent_id`/`agent_name` context. Fields absent (None) are left
    /// unchanged.
    PinAgentMeta {
        /// Agent id being dialed (registry identity, e.g. `"1001"`).
        agent_id: Option<String>,
        /// Display name, when known.
        agent_name: Option<String>,
    },

    /// Hang up the original direct/queue agent, resolving the legacy callee alias.
    /// Notifies agent-disconnect hooks when leaving for blind or attended transfer.
    HangupAgentLeg,

    /// Place a leg on hold
    Hold {
        /// The leg to hold
        leg_id: LegId,
        /// Optional music source to play while on hold
        music: Option<MediaSource>,
    },

    /// Release a leg from hold
    Unhold {
        /// The leg to unhold
        leg_id: LegId,
    },

    /// Play audio to a leg or all legs
    Play {
        /// Target leg (None = all legs)
        leg_id: Option<LegId>,
        /// Audio source
        source: MediaSource,
        /// Playback options
        options: Option<PlayOptions>,
    },

    /// Stop audio playback
    StopPlayback {
        /// Target leg (None = all legs)
        leg_id: Option<LegId>,
    },

    /// Send DTMF digits
    SendDtmf {
        /// Target leg
        leg_id: LegId,
        /// DTMF digits to send
        digits: String,
    },

    /// Start recording
    StartRecording {
        /// Recording configuration
        config: RecordConfig,
    },

    /// Pause recording
    PauseRecording,

    /// Resume recording
    ResumeRecording,

    /// Stop recording
    StopRecording,

    /// Stop a recording segment only if the active segment is an agent
    /// segment started with the given label (agent id). The ownership check
    /// runs inside the session loop, so any other active recorder (policy
    /// full-call recording, manual RWI record, survey segment) is left
    /// untouched.
    ///
    /// Fire-and-forget by design: this is sent from session hooks that run
    /// INLINE inside the session command loop
    /// (`handle_start_return_app` → `on_agent_disconnected`), so it must
    /// never wait for a reply — a probe-style round trip deadlocks against
    /// the very loop that would answer it.
    StopRecordingSegment {
        /// The label the segment was started with (agent id).
        label: String,
    },

    /// Close an agent segment on the upstream peer without blocking the session loop.
    /// The peer must confirm finalization of this recording identity.
    #[serde(skip)]
    StopPeerRecordingSegment {
        label: String,
        unique_id: String,
    },

    /// Query the session-owned media bridge for its current recorder state.
    /// This is an internal request/reply command and is never serialized.
    #[serde(skip)]
    QueryRecorderStatus {
        reply: oneshot::Sender<anyhow::Result<crate::media::media_recorder::RecorderStatus>>,
    },

    /// Resolve which session leg owns a SIP dialog. Used by the inbound-REFER
    /// blind-transfer path to identify the transferor (REFER sending) leg.
    /// Internal request/reply command, never serialized.
    #[serde(skip)]
    QueryLegByDialog {
        /// Dialog identifier (Display form) the REFER arrived on.
        dialog_id: String,
        reply: oneshot::Sender<Option<LegId>>,
    },

    /// Whether dialing `target` would be refused because it is a known local
    /// user with no registration (the `LegAdd` check). Lets an app skip an
    /// offline target instead of dialing it. Internal request/reply command,
    /// never serialized.
    #[serde(skip)]
    ProbeOfflineTarget {
        target: String,
        reply: oneshot::Sender<bool>,
    },

    /// Read the upstream dialog of a trusted cluster child that is still
    /// serving its inherited leg. Returns (SIP Call-ID, peer, declared role).
    /// Correlation headers alone never establish upstream control ownership.
    #[serde(skip)]
    QueryPeerDialog {
        reply: oneshot::Sender<Option<(String, std::net::SocketAddr, String)>>,
    },

    /// Explicitly start enabled quality inspection; idempotent when running.
    StartQualityCheck,
    /// Explicitly stop inspection. CC subtitle subscribers never issue this.
    StopQualityCheck,
    /// Re-target the running inspection's audio sides (quality service
    /// `{"type":"switch"}`): stop removed sides, connect missing ones.
    /// Requires the inspection to be running; missing media legs are skipped.
    QualitySwitchSides {
        sides: crate::call::quality::QualitySides,
    },

    /// Append an event to the session's call trace timeline.
    ///
    /// Used by call applications (voicemail, IVR, ...) to contribute
    /// diagnostic trace entries that end up in the call-record
    /// `metadata["trace"]` JSON array.
    Trace {
        /// The trace event to append.
        event: crate::call_errors::TraceEvent,
    },

    /// Report a standardized, call-affecting error.
    ///
    /// The session logs it at the level implied by `severity`, appends a
    /// `TraceKind::Error` entry to the CDR `metadata["trace"]`, and emits the
    /// unified `call_error` RWI event. This is the in-session analogue of
    /// [`crate::call_errors::emit_call_error`] for pre-session failures.
    ReportCallError {
        /// Subsystem stage, e.g. `queue`, `cc`, `ivr_step`, `tts`, `rest_api`.
        stage: String,
        /// Owning subsystem (`CallErrInfo::app`).
        app: String,
        /// Stable hierarchical registry code.
        code: String,
        /// `info` | `warn` | `error`.
        severity: crate::call_errors::ErrSeverity,
        /// Human-readable message (registry default or runtime override).
        message: String,
        /// Canonical SIP status, if any.
        sip_status: Option<u16>,
        /// Structured runtime detail.
        detail: Option<serde_json::Value>,
    },

    /// Supervisor listen mode (monitoring only)
    SupervisorListen {
        /// Supervisor's leg (or supervisor session ID for cross-session monitoring)
        supervisor_leg: LegId,
        /// Target leg to monitor
        target_leg: LegId,
        /// Optional supervisor session ID when monitoring from a different session
        supervisor_session_id: Option<String>,
    },

    /// Supervisor whisper mode (can talk to agent only)
    SupervisorWhisper {
        /// Supervisor's leg (or supervisor session ID for cross-session monitoring)
        supervisor_leg: LegId,
        /// Target leg (agent)
        target_leg: LegId,
        /// Optional supervisor session ID when monitoring from a different session
        supervisor_session_id: Option<String>,
        /// Which leg of the target session hears the supervisor ("caller" /
        /// "callee"). `None` resolves like listen (callee, then caller).
        /// Cross-session only: every other leg is isolated from the
        /// supervisor's uplink, so this leg is the only one that hears it.
        agent_leg: Option<String>,
        /// Execution receipt for the dispatching control plane (RWI). The
        /// session sends the real `CommandResult` once the mode change has
        /// been applied; `None` degrades to fire-and-forget.
        #[serde(skip)]
        reply: Option<oneshot::Sender<crate::call::runtime::CommandResult>>,
    },

    /// Supervisor barge mode (join conversation)
    SupervisorBarge {
        /// Supervisor's leg (or supervisor session ID for cross-session monitoring)
        supervisor_leg: LegId,
        /// Target leg (agent)
        target_leg: LegId,
        /// Optional supervisor session ID when monitoring from a different session
        supervisor_session_id: Option<String>,
        /// Execution receipt for the dispatching control plane (RWI). The
        /// session sends the real `CommandResult` once the mode change has
        /// been applied; `None` degrades to fire-and-forget.
        #[serde(skip)]
        reply: Option<oneshot::Sender<crate::call::runtime::CommandResult>>,
    },

    /// Supervisor takeover mode (replace agent)
    SupervisorTakeover {
        /// Supervisor's leg (or supervisor session ID for cross-session monitoring)
        supervisor_leg: LegId,
        /// Target leg (agent to be replaced)
        target_leg: LegId,
        /// Optional supervisor session ID when monitoring from a different session
        supervisor_session_id: Option<String>,
        /// Execution receipt for the dispatching control plane (RWI). The
        /// session sends the real `CommandResult` once the takeover (agent
        /// kick included) has been applied; `None` degrades to
        /// fire-and-forget.
        #[serde(skip)]
        reply: Option<oneshot::Sender<crate::call::runtime::CommandResult>>,
    },

    /// Stop supervisor mode
    SupervisorStop {
        /// Supervisor's leg
        supervisor_leg: LegId,
    },

    /// Start a realtime (AI voice) WebSocket bridge on the caller leg.
    ///
    /// The session connects to the endpoint (upgrade headers carry the
    /// credential — never the URL), taps the caller's decoded PCM via the
    /// MediaBridge and injects endpoint audio back. Transcripts / function
    /// calls / barge-in are surfaced as RWI `realtime_event`s. See
    /// `crate::call::realtime`.
    RealtimeStart {
        /// Fully resolved connection parameters (preset merged).
        params: crate::call::realtime::RealtimeParams,
    },

    /// Stop the active realtime bridge (app exit / replacement).
    RealtimeStop {
        /// Why the bridge is stopping (trace + event payload).
        reason: Option<String>,
    },

    /// Start an application (IVR, Voicemail, etc.)
    StartApp {
        /// Application name
        app_name: String,
        /// Application parameters
        params: Option<serde_json::Value>,
        /// Whether to auto-answer the call
        auto_answer: bool,
    },

    /// Start an application selected by routing with invocation-local metadata.
    StartAppWithRouteContext {
        /// Application name
        app_name: String,
        /// Application parameters
        params: Option<serde_json::Value>,
        /// Whether to auto-answer the call
        auto_answer: bool,
        /// Matched route identity, headers, and variables
        route_context: crate::call::app::AppRouteContext,
    },

    /// Stop the current application
    StopApp {
        /// Reason for stopping
        reason: Option<String>,
    },

    /// Inject an event into the running application
    InjectAppEvent {
        /// The event to inject
        event: AppEvent,
    },

    /// Handle a re-INVITE
    HandleReInvite {
        /// Target leg
        leg_id: LegId,
        /// New SDP
        sdp: String,
    },

    /// Mute a specific track
    MuteTrack {
        /// Track ID
        track_id: String,
    },

    /// Unmute a specific track
    UnmuteTrack {
        /// Track ID
        track_id: String,
    },

    /// Send a SIP MESSAGE request
    SendSipMessage {
        /// Content-Type header value
        content_type: String,
        /// Message body
        body: String,
    },

    /// Send a SIP NOTIFY request
    SendSipNotify {
        /// Event header value
        event: String,
        /// Content-Type header value
        content_type: String,
        /// Notify body
        body: String,
    },

    /// Resolve where a ringing outgoing leg was dialed, so the caller can
    /// ask the device itself to answer (`NOTIFY` with `Event: talk`).
    /// `leg_id: None` picks the only ringing leg; several ringing legs are
    /// ambiguous and rejected. Replies with the leg's dial options (no SDP).
    #[serde(skip)]
    DeviceAnswerTarget {
        leg_id: Option<String>,
        reply: oneshot::Sender<std::result::Result<DeviceDialTarget, String>>,
    },

    /// Join a conference mixer (for supervisor monitor, attended-transfer, or 3-way calling)
    JoinMixer {
        /// Mixer ID / conference room ID
        mixer_id: String,
        /// When true (e.g. `supervisor.listen`), mute this participant's uplink
        /// in the mixer immediately after joining so it hears the mix without
        /// being heard. When false the participant is explicitly unmuted, so
        /// re-joining with `muted: false` upgrades a muted listen join into
        /// an audible barge join.
        muted: bool,
        /// Participant legs (already registered in the mixer) that must NOT
        /// hear this participant's uplink — the `supervisor.whisper`
        /// isolation. `None` restores the fully-audible mix (barge) by
        /// clearing any prior per-route isolation for this participant.
        hide_from: Option<Vec<LegId>>,
    },

    /// Join a specific leg of this session into a conference mixer.
    ///
    /// Used by consult-transfer merge to bridge exactly the right leg per
    /// session: session_a's "caller" leg (the customer A) and session_b's
    /// "callee" leg (the expert C). The plain `JoinMixer` variant
    /// hard-codes the callee leg, which would bridge B instead of A and
    /// leave the conference silent once B exits.
    JoinMixerLeg {
        /// Mixer ID / conference room ID
        mixer_id: String,
        /// Which leg of this session to bridge ("caller" or "callee").
        leg_id: LegId,
    },

    /// The shared room ended; its owning session must hang up the participant.
    /// REFER-Replaces chain: the REPLACED (consult) session hands its frozen
    /// recording segments and record identity to the replacement session
    /// through the handoff channel, then suppresses its own CDR row. A
    /// failed/closed receiver keeps the old record authoritative.
    #[serde(skip)]
    SuppressCallRecord {
        recordings: crate::call::RecordingHandoff,
        reply: tokio::sync::oneshot::Sender<bool>,
    },

    /// REFER-Replaces chain: the relayed replacement never reached a final
    /// REFER NOTIFY within the watchdog window. The session releases the
    /// pending state and fails the transfer with the referrer kept intact.
    #[serde(skip)]
    RelayedReferTimeout,

    /// REFER-Replaces takeover: resolve the replaced session's dialog toward
    /// the transfer target. The target UA faces THIS dialog, so the Replaces
    /// header on the outbound target-leg INVITE must carry its identity for
    /// the RFC 3891 auto-answer to match.
    #[serde(skip)]
    QueryTransferTargetDialog {
        /// Extension of the transfer target (matches the leg's remote user).
        target_user: String,
        reply: oneshot::Sender<Option<super::TransferTargetDialog>>,
    },

    /// Attended-REFER gate (queue/IVR feature-code Refer-To): report the
    /// party that already ANSWERED the replaced consult session, if any.
    /// `None` while the consult is still inside the application (IVR
    /// prompt / queue ringing — nobody picked up yet); `Some` once a real
    /// leg (typically a queue-dispatched agent) is Connected/Hold. The
    /// caller decides the R1 hand-off vs the RFC 3891 takeover from this.
    #[serde(skip)]
    QueryAnsweredConsultTarget {
        reply: oneshot::Sender<Option<super::AnsweredConsultTarget>>,
    },

    #[serde(skip)]
    ConferenceEnded {
        conference_id: String,
        /// Whether the room ended because the attended transfer committed
        /// (owner kept the room alive to the talk edge / explicit teardown).
        /// `false` on an uncommitted end: the owning session rolls the room
        /// back and restores the customer to their held pre-transfer state.
        transfer_committed: bool,
        /// An attended transfer carries the departing owner's terminal
        /// reason onto the surviving leg (e.g. the inbound caller's BYE);
        /// `None` for ordinary SIP rooms, which have their own lifecycle.
        hangup_reason: Option<crate::callrecord::CallRecordHangupReason>,
    },

    /// Ask the owning session to attach the peer of an established SIP dialog.
    /// Replies with the joined leg ID and (when available) its INVITE dialog ID.
    #[serde(skip)]
    JoinConferencePeer {
        conference_id: String,
        dialog_id: rsipstack::dialog::DialogId,
        reply: oneshot::Sender<Result<(LegId, Option<rsipstack::dialog::DialogId>), String>>,
    },

    /// Bind the attended-transfer partner session: after the transferor
    /// departs, the in-session bridged peer is the retired consult dialog and
    /// the real peer leg lives in the partner session. Hold/unhold for the
    /// room peer routes to the partner via its own proven propagate path.
    #[serde(skip)]
    BindTransferPartner {
        cmd_tx: CallCommandTx,
        partner_session: String,
        root_session_id: String,
        direction: crate::call::DialDirection,
        /// The transferor's agent identity (when the REFER rode an agent's
        /// dialog) — the departing seat named on `call_transfer_retained`.
        transferor_agent: Option<String>,
        /// The original parties captured by the dispatching node, carried to
        /// the retained participant's registration node.
        original_parties: Option<crate::rwi::RootCallInfo>,
        their_leg: LegId,
        /// Resolves once the owner session has bound its side (Ok) or can
        /// no longer accept the binding (Err). The REFER waits on this —
        /// the local room binding completes it; peer delivery of the commit
        /// UPDATE runs on its own afterwards.
        completion: Option<oneshot::Sender<Result<(), String>>>,
        /// Whether THIS (the receiving) session's room leg is the retained
        /// (consult target) leg. Decided by the sender, which knows which
        /// dialog the REFER rode and which session is the consult session.
        /// `false`: the receiver only binds the cross-session hold path and
        /// the commit duty runs in the session that holds the retained leg
        /// (production 2026-11-26: the commit rode the binding blindly and
        /// died on the customer-side leg).
        execute_commit: bool,
    },

    /// Join the caller leg into a conference room, waiting for the leg to be
    /// media-ready first (room dial-in via app=conference). Processed after
    /// any queued Answer command, so the caller leg is Connected by the time
    /// the join runs.
    JoinConference {
        /// Conference room ID
        conf_id: String,
    },

    /// Leave the current conference mixer
    LeaveMixer,

    /// Send a SIP OPTIONS ping
    SendSipOptionsPing,

    /// Add a new SIP leg to the session
    LegAdd {
        /// Existing leg whose identity/codecs are used for this independent dial.
        #[serde(default)]
        source_leg: Option<LegId>,
        /// SIP URI target
        target: String,
        /// Optional leg ID (auto-generated if not provided)
        leg_id: Option<LegId>,
        /// Extra SIP headers (name, value) to inject into the outgoing INVITE
        /// (e.g. CC `Call-Info` / `User-to-User` screen-pop context from the
        /// queue location enricher). Kept as plain pairs because `rsipstack`
        /// headers are not serde-serializable and `CallCommand` is serialized
        /// for cluster forwarding.
        #[serde(default)]
        headers: Vec<(String, String)>,
        /// Declared dial intent (`Agent` / `Consult`), set by the dialing app.
        /// `None` for unspecific dynamic legs. Drives the agent-leg Call-ID
        /// scheme (primary session id) and the RWI `leg_role` attribution.
        #[serde(default)]
        purpose: Option<LegPurpose>,
    },

    /// Add a leg whose media peer answers a remote SDP offer (e.g. a WebRTC
    /// client joining over RWI) instead of dialing SIP. The leg is connected
    /// once the local answer is committed and is never bridged implicitly.
    /// Internal request/reply command, never serialized.
    #[serde(skip)]
    LegAddOffer {
        /// Optional leg ID (auto-generated if not provided)
        leg_id: Option<LegId>,
        /// Remote SDP offer
        offer: String,
        /// The added leg and the local SDP answer, or why the leg was refused
        reply: oneshot::Sender<std::result::Result<(LegId, String), String>>,
    },

    /// Remove a leg from the session
    LegRemove {
        /// Leg ID to remove
        leg_id: LegId,
        /// Why the leg is being removed — carried onto the per-leg
        /// `call_hangup` emitted for a leg that never connected (e.g.
        /// `"ring_timeout"` when the queue cancels a ringing agent leg,
        /// `"stage_switch"` for an escalation stage switch, `"superseded"`
        /// for a superseded parallel dial). `None` renders as
        /// `"cancelled"`.
        #[serde(default)]
        reason: Option<String>,
    },

    /// Leg dial completed successfully (async notification)
    /// Leg connected (async notification)
    LegConnected {
        /// Leg ID that connected
        leg_id: LegId,
        /// Answer SDP from the leg (for codec resolution)
        answer_sdp: Option<String>,
        /// Call-ID of the connected dialog (used to attach a real dialog to
        /// the session's MediaBridge leg in UAC mode).
        dialog_id: Option<String>,
    },

    /// Leg received 180 Ringing (async notification from the dynamic-leg
    /// INVITE task). Lets the session fire `on_call_ringing` session hooks so
    /// the CC addon publishes the agent attribution enriching the core
    /// `call_ringing` for queue-dialed agents.
    LegRinging {
        /// Leg ID that is ringing
        leg_id: LegId,
    },

    /// Connected leg ended normally through SIP BYE (async notification).
    LegEnded {
        leg_id: LegId,
        reason: String,
    },

    /// Leg dial failed (async notification)
    LegFailed {
        /// Leg ID that failed
        leg_id: LegId,
        /// Failure reason
        reason: String,
    },

    /// Application exited (async notification sent by app runtime when the
    /// running CallApp event loop finishes, for any reason).
    AppExited {
        /// Immutable runtime generation of the application that exited.
        app_execution_id: u64,
    },

    /// Start the post-disconnect return app (if any) after agent/B-leg hangs
    /// up.  The handler reads `meta.transfer_return_app` and dispatches via
    /// `ensure_app_running`.  CSAT hooks (`on_agent_disconnected`) take
    /// precedence over the stored return spec.
    StartReturnApp,

    /// The TTS/voip WebSocket bridge disconnected. Clears the voip bridge
    /// handle and re-evaluates the media path — a pending caller↔agent route
    /// must not stay blocked by a bridge that is already gone.
    VoipBridgeClosed,

    /// Restore the MediaBridge route after an announcement/playback finished
    /// (re-activates fast-path relay or transcode). Issued internally when a
    /// playback handle's `done` resolves.
    ResumeMedia,

    /// Fast-path relay arming failed (e.g. a WebRTC leg's DTLS/SRTP transport
    /// never became ready). Fall back to transcoding so the call keeps media.
    /// Issued by the relay-arm-failure monitor spawned alongside the bridge.
    RelayArmFailure,

    /// Send a SIP INFO request to a specific dialog with a custom body and
    /// content-type.  Used by the IVR-exec flow to deliver the result back
    /// to the cc-phone agent.
    SendInfo {
        /// Dialog leg ID to send to (e.g. "callee").
        leg_id: LegId,
        /// Content-Type header value.
        content_type: String,
        /// Body bytes.
        body: Vec<u8>,
    },

    /// Send an in-dialog SIP UPDATE request to the dialog identified by
    /// `leg_id` with custom headers and an optional body (for example,
    /// RFC 4916 connected-line `P-Asserted-Identity` updates).
    #[serde(skip)]
    SendUpdate {
        /// Dialog leg ID to send to (e.g. "caller", "callee", or a named leg).
        leg_id: LegId,
        /// Additional SIP headers as `(name, value)` pairs.
        headers: Vec<(String, String)>,
        /// Optional request body bytes.
        body: Option<Vec<u8>>,
    },
}

/// Generic descriptor for an app to start as the "return" destination after a
/// connected B-leg (agent / bridge) disconnects.
///
/// Stored in [`crate::proxy::proxy_call::call_meta::CallMeta`] and consumed by
/// the `CallCommand::StartReturnApp` handler.  Structurally identical to
/// `CallCommand::StartApp` minus `auto_answer` — `(app_name, params)` is the
/// lingua franca for app construction throughout the codebase.
#[derive(Debug, Clone)]
pub struct ReturnAppSpec {
    /// Application name, e.g. `"ivr"`, `"voicemail"`, `"queue"`, `"csat_survey"`.
    pub app_name: String,
    /// Application-specific parameters (same shape as `CallCommand::StartApp::params`).
    pub params: serde_json::Value,
}

impl ReturnAppSpec {
    /// Build an IVR return spec from an IVR file name and optional extra params
    /// (e.g. `return_menu`, `return_step_id`).
    pub fn ivr(ivr_file: impl Into<String>, extra_params: HashMap<String, String>) -> Self {
        let mut app_params = serde_json::json!({"file": ivr_file.into()});
        if !extra_params.is_empty() {
            app_params["ivr_params"] = serde_json::json!(extra_params);
        }
        Self {
            app_name: "ivr".to_string(),
            params: app_params,
        }
    }
}

/// Point-to-point bridge mode
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum P2PMode {
    /// Standard audio bridge
    #[default]
    Audio,
    /// Video bridge
    Video,
    /// Audio and video
    AudioVideo,
}

/// Audio playback options
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayOptions {
    /// Whether to loop the audio
    pub loop_playback: bool,
    /// Whether to wait for completion before returning
    pub await_completion: bool,
    /// Whether to interrupt on DTMF
    pub interrupt_on_dtmf: bool,
    /// Optional track ID for tracking
    pub track_id: Option<String>,
    /// Whether to send progress (183) before playing
    pub send_progress: bool,
    /// Play on the target leg only, without mirroring the announcement onto
    /// the opposite leg (caller-exclusive prompts).
    #[serde(default)]
    pub side_only: bool,
}

impl Default for PlayOptions {
    fn default() -> Self {
        Self {
            loop_playback: false,
            await_completion: false,
            interrupt_on_dtmf: true,
            track_id: None,
            send_progress: false,
            side_only: false,
        }
    }
}

/// Recording configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordConfig {
    /// Output file path. Empty → SipSession generates a segment path from
    /// `segment_type` / `segment_id` and the root session id.
    pub path: String,
    /// Maximum recording duration
    pub max_duration_secs: Option<u32>,
    /// Whether to play a beep before recording
    pub beep: bool,
    /// Audio format
    pub format: Option<String>,
    /// Output channel count. `None`/`2` = stereo (both legs interleaved),
    /// `Some(1)` = mono.
    #[serde(default)]
    pub channels: Option<u16>,
    /// When `Some(true)` and `channels == Some(1)`, write only the caller's
    /// ingress (leg A) into the mono output at full amplitude. Used by
    /// voicemail, where the egress leg is silence during the message.
    #[serde(default)]
    pub mono_caller_only: Option<bool>,
    /// Segment kind for mid-call slices (`ivr`, `consult`, `full`, …).
    #[serde(default)]
    pub segment_type: Option<String>,
    /// Segment id (short uuid when omitted by the caller).
    #[serde(default)]
    pub segment_id: Option<String>,
    /// Label appended to auto-generated segment file names
    /// (`{session_id}_{seq}_{label}.wav`). When empty the session resolves it
    /// from its extensions (`agent_id` → `ivr`) and finally falls back to
    /// `segment_type`.
    #[serde(default)]
    pub label: Option<String>,
    /// Deliver `RecordingComplete` to the CallApp (default true). Mid-call
    /// IVR `record_start` sets this false so `record_stop` does not advance
    /// the step provider.
    #[serde(default)]
    pub notify_app: Option<bool>,
    /// Recording-level unique identifier (UUID v4) minted by the caller so
    /// the `record_started` reply can reference the same id the session will
    /// carry on `record_stopped` / `recording_metadata_available`. When
    /// `None` the session generates one.
    #[serde(default)]
    pub unique_id: Option<String>,
    /// Discard this segment when it stops: the file is deleted and no
    /// recording event / CDR entry is produced. Used by the outbound
    /// pre-answer ringback segment, which is kept only when the call is
    /// never answered.
    #[serde(default)]
    pub discard: Option<bool>,
}

impl Default for RecordConfig {
    fn default() -> Self {
        Self {
            path: String::new(),
            max_duration_secs: None,
            beep: false,
            format: None,
            channels: None,
            mono_caller_only: None,
            segment_type: None,
            segment_id: None,
            label: None,
            notify_app: None,
            unique_id: None,
            discard: None,
        }
    }
}

/// Application event for injection
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppEvent {
    /// DTMF digit received
    Dtmf { digit: String },
    /// Audio playback completed
    AudioComplete { track_id: String, interrupted: bool },
    /// Recording completed
    RecordingComplete { recording_id: String, path: String },
    /// Custom event
    Custom {
        name: String,
        data: serde_json::Value,
    },
    /// Timeout event
    Timeout { timer_id: String },
}

impl CallCommand {
    /// Check if this command requires media capabilities
    pub fn requires_media(&self) -> bool {
        matches!(
            self,
            CallCommand::Play { .. }
                | CallCommand::StartRecording { .. }
                | CallCommand::StartQualityCheck
                | CallCommand::QualitySwitchSides { .. }
                | CallCommand::SupervisorListen { .. }
                | CallCommand::SupervisorWhisper { .. }
                | CallCommand::SupervisorBarge { .. }
                | CallCommand::SupervisorTakeover { .. }
                | CallCommand::Hold { music: Some(_), .. }
        )
    }

    /// Check if this is a signaling-only command (works in bypass mode)
    pub fn is_signaling_only(&self) -> bool {
        matches!(
            self,
            CallCommand::Answer { .. }
                | CallCommand::Reject { .. }
                | CallCommand::Hangup(_)
                | CallCommand::Transfer { .. }
                | CallCommand::TransferWithCompletion { .. }
                | CallCommand::TransferAwaitResult { .. }
                | CallCommand::Hold { music: None, .. }
                | CallCommand::Unhold { .. }
                | CallCommand::Trace { .. }
                | CallCommand::ReportCallError { .. }
                | CallCommand::UpdateQueueMeta { .. }
                | CallCommand::PinAgentMeta { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_command_requires_media() {
        let play = CallCommand::Play {
            leg_id: None,
            source: MediaSource::file("test.wav"),
            options: None,
        };
        assert!(play.requires_media());

        let answer = CallCommand::Answer {
            leg_id: LegId::new("leg-1"),
        };
        assert!(!answer.requires_media());
    }

    #[test]
    fn call_command_signaling_only() {
        let answer = CallCommand::Answer {
            leg_id: LegId::new("leg-1"),
        };
        assert!(answer.is_signaling_only());

        // Fire-and-forget metadata updates work in bypass mode too.
        assert!(
            CallCommand::UpdateQueueMeta {
                queue_name: Some("l2".into()),
                queue_label: None,
                skill_group_id: Some("l2".into()),
            }
            .is_signaling_only()
        );
        assert!(
            !CallCommand::UpdateQueueMeta {
                queue_name: None,
                queue_label: None,
                skill_group_id: None,
            }
            .requires_media()
        );

        let play = CallCommand::Play {
            leg_id: None,
            source: MediaSource::file("test.wav"),
            options: None,
        };
        assert!(!play.is_signaling_only());
    }

    #[test]
    fn transfer_outcome_from_sip_status_cpa() {
        assert_eq!(TransferOutcome::from_sip_status(486), TransferOutcome::Busy);
        assert_eq!(
            TransferOutcome::from_sip_status(408),
            TransferOutcome::NoAnswer
        );
        assert_eq!(
            TransferOutcome::from_sip_status(487),
            TransferOutcome::Cancelled
        );
        assert_eq!(
            TransferOutcome::from_sip_status(503),
            TransferOutcome::Failed
        );
        assert_eq!(
            TransferOutcome::from_error_message("B-leg transfer failed: 486 Busy - "),
            TransferOutcome::Busy
        );
        assert_eq!(
            TransferOutcome::from_error_message("REFER timed out"),
            TransferOutcome::NoAnswer
        );
    }
}
