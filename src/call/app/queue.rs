//! Queue Application — built-in **call queue executor** (execution layer:
//! hold music, ring agents, bridge, fallback media). Contact-center decision
//! logic (agent selection, ACD strategy, escalation/SLA policy, cluster
//! scheduling) belongs in the CC addon; CC-flavoured [`QueueConfig`] fields
//! exist only for injection by the CC adapter. Without `addon-cc`, static
//! `agents` + sequential/parallel dialing still work.
//!
//! # State Machine
//!
//! ```text
//! Init → Answering ──→ DialingAgents ──→ Connected → Done
//!           │                │
//!           │                ├─ Busy/NoAnswer → Retry/Fallback
//!           │                │
//!           ├─ WaitingForAgent (skill-group wait retention) ──→ DialingAgents
//!           │         │ hold/comfort + queue_retry / max_wait
//!           │         └─ abandon / timeout → Fallback
//!           └─ HoldMusic ◄───┘ (while waiting)
//! ```

use dashmap::DashMap;
use super::agent_registry::{
    AgentRegistry, AgentRingPolicy, AssignFailReason, AssignFailedAlert, PresenceState,
    RoutingStrategy,
};
use super::{AppAction, ApplicationContext, CallApp, CallAppType, CallController, PlaybackToken};
use crate::call::{
    DialStrategy, FailureAction, Location, QueueFallbackAction, QueueHoldConfig, QueuePlan,
    VoicePrompts,
};
use crate::callrecord::CallRecordHangupReason;
use crate::models::call_record::extract_sip_username;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

#[path = "queue_diagnostics.rs"]
mod diagnostics;
pub use diagnostics::{QueueDiagnosticRequest, QueueDispatchDiagnostic};

// ===================================================================
// Queue Statistics (built-in)
// ===================================================================

// ===================================================================
// Queue Configuration Extensions
// ===================================================================

/// No-answer action for CC queues (business policy; executed by CC addon).
///
/// Kept on [`QueueConfig`] so the executor can surface the configured action
/// to hooks; selection of which action applies belongs to CC / ACD policy.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum NoAnswerAction {
    /// Transfer to voicemail.
    #[default]
    Voicemail,
    /// Hangup the call.
    Hangup,
    /// Create a callback task.
    Callback,
    /// Fallback to another skill group.
    FallbackSkill,
    /// Go back to IVR.
    BackToIvr,
}

/// Extended queue configuration.
///
/// Executor fields (`name`, `hold`, `agents`, `strategy`, `ring_timeout`, …)
/// are core. Fields below the "CC injection" marker are populated by the CC
/// adapter / dialplan assembly — do not grow new ACD algorithms here.
#[derive(Debug, Clone)]
pub struct QueueConfig {
    /// Queue name/identifier.
    pub name: String,
    /// Whether to answer immediately or wait for agent.
    pub accept_immediately: bool,
    /// Hold music configuration.
    pub hold: Option<QueueHoldConfig>,
    /// Fallback action when all agents fail.
    pub fallback: Option<QueueFallbackAction>,
    /// Agent locations to dial (static configuration).
    pub agents: Vec<Location>,
    /// Dialing strategy.
    pub strategy: DialStrategy,
    /// Ring timeout per agent.
    pub ring_timeout: Option<Duration>,
    /// Enable skill-based routing.
    pub skill_routing_enabled: bool,
    /// Required skills for this queue.
    pub required_skills: Vec<String>,
    /// SLA threshold in seconds.
    pub sla_threshold_secs: u64,
    /// Max wait time before fallback.
    pub max_wait_secs: u64,
    /// Enable queue position announcements.
    pub announce_position: bool,
    /// Retry interval for no-answer.
    pub retry_interval_secs: u64,
    /// Max retry attempts.
    pub max_retries: u32,
    /// Enable autonomous routing (auto-assign agents).
    pub autonomous_routing: bool,
    /// Routing strategy for agent selection.
    pub routing_strategy: RoutingStrategy,
    /// No-answer action.
    pub no_answer_action: NoAnswerAction,
    /// Fallback skill group.
    pub fallback_skill_group: Option<String>,
    /// Enable SLA monitoring.
    pub sla_monitoring: bool,
    /// Enable metrics collection.
    pub metrics_enabled: bool,
    /// Built-in voice prompts for queue events.
    pub voice_prompts: Option<VoicePrompts>,
    // ── Escalation ──
    /// Escalation mode: Replace or Cumulative.
    pub escalation_mode: EscalationMode,
    /// Escalation timeline: ordered steps of (threshold_secs, skill_group_id).
    pub escalation_timeline: Vec<EscalationStep>,
    /// Primary skill-group id when this queue routes into a skill group
    /// (`skill-group:{id}` target). Present only for skill-group queues —
    /// escalation resolves the primary group ∪ overflow groups as one
    /// candidate set through the agent registry.
    pub skill_group: Option<String>,
    /// Per-call ACD queue priority (higher preempts earlier waiters, 0 =
    /// default). Copied from [`crate::call::QueuePlan::priority`] at the app
    /// factory; feeds `fifo_register_wait`, inline-ACD enqueue and the
    /// `queue_joined` / `queue_overflow_joined` event payloads.
    pub priority: u32,
}

/// Escalation mode for overflow/skill-group escalation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationMode {
    /// Replace current skill group with the next one.
    Replace,
    /// Add new skill group agents alongside existing ones (cumulative).
    Cumulative,
    /// Sequential rotation: wait `threshold_secs` in the current queue, then
    /// LEAVE it (queue_left{overflow}) and re-queue into the next overflow
    /// skill group — one group at a time, in step order. Thresholds are
    /// per-stage dwell times (the stage timer resets at every switch); the
    /// final group is kept until the global max_wait fires.
    Sequential,
}

impl Default for EscalationMode {
    fn default() -> Self {
        Self::Replace
    }
}

/// A single step in the escalation timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EscalationStep {
    /// Wait threshold in seconds before this step triggers.
    pub threshold_secs: u64,
    /// Skill group to add (or switch to, depending on mode).
    pub add_skill_group: String,
    /// Widen with fair (round-robin) ordering across the union of the
    /// primary group and the escalation target group. When false (default),
    /// escalation keeps the primary group's ordering and appends the new
    /// group's agents.
    #[serde(default)]
    pub fair: bool,
}

/// The escalation plan resolved for a queue target by the agent registry
/// (addon). Produced by [`AgentRegistry::escalation_plan_for`] and injected
/// into [`QueueConfig`] at the assembly point.
#[derive(Debug, Clone, PartialEq)]
pub struct EscalationPlan {
    /// Escalation mode (replace vs cumulative widening).
    pub mode: EscalationMode,
    /// Ordered escalation steps.
    pub steps: Vec<EscalationStep>,
}

impl Default for EscalationPlan {
    fn default() -> Self {
        Self {
            mode: EscalationMode::Replace,
            steps: Vec::new(),
        }
    }
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            accept_immediately: true,
            hold: None,
            fallback: None,
            agents: Vec::new(),
            strategy: DialStrategy::Sequential(Vec::new()),
            // `None` = not explicitly configured: the effective timeout falls
            // back to the CC desk policy / registry default (30 s). A `Some`
            // value here would silently shadow the desk-behavior ring policy
            // for every default-constructed queue.
            ring_timeout: None,
            skill_routing_enabled: false,
            required_skills: Vec::new(),
            sla_threshold_secs: 20,
            max_wait_secs: 7200,
            announce_position: false,
            retry_interval_secs: 5,
            max_retries: 2,
            autonomous_routing: false,
            routing_strategy: RoutingStrategy::LongestIdle,
            no_answer_action: NoAnswerAction::Voicemail,
            fallback_skill_group: None,
            sla_monitoring: false,
            metrics_enabled: false,
            voice_prompts: None,
            escalation_mode: EscalationMode::Replace,
            escalation_timeline: Vec::new(),
            skill_group: None,
            priority: 0,
        }
    }
}

impl QueueConfig {
    /// Convert to a QueuePlan.
    pub fn to_plan(&self) -> QueuePlan {
        QueuePlan {
            accept_immediately: self.accept_immediately,
            passthrough_ringback: false,
            hold: self.hold.clone(),
            fallback: self.fallback.clone(),
            dial_strategy: Some(self.strategy.clone()),
            ring_timeout: self.ring_timeout,
            label: Some(self.name.clone()),
            voice_prompts: self.voice_prompts.clone(),
            queue_name: self.name.clone(),
            priority: self.priority,
        }
    }
}

// ===================================================================
// Queue Application
// ===================================================================

/// Internal state of the Queue state machine.
#[derive(Debug, Clone, PartialEq)]
pub enum QueueState {
    /// Initial state before `on_enter`.
    Init,
    /// Answering the call (if accept_immediately is true).
    Answering,
    /// Playing hold music while waiting for an agent.
    PlayingHold { attempt: u32 },
    /// Skill-group wait retention: hold/comfort while polling for an Idle agent.
    /// No agent INVITE has been sent yet.
    WaitingForAgent,
    /// Playing the pre-connect transfer prompt while the agent is being
    /// dialed. `connected_agent` is set when the agent answers mid-prompt.
    PlayingTransferPrompt { connected_agent: Option<String> },
    /// Playing the busy prompt before executing fallback.
    PlayingBusyPrompt,
    /// Playing the no-answer prompt before executing fallback.
    PlayingNoAnswerPrompt,
    /// Dialing agents (sequential or parallel).
    DialingAgents { attempt: u32 },
    /// Call connected to an agent.
    Connected { agent_uri: String },
    /// Playing the caller-only service prompt after connect; exits on completion.
    PlayingServicePrompt { agent_uri: String },
    /// Executing fallback action.
    ExecutingFallback,
    /// Playing comfort/reassurance prompt during hold.
    PlayingComfortPrompt,
    /// Playing final-destination prompt before fallback.
    PlayingFinalPrompt,
    /// Terminal state.
    Done,
}

/// Reason why an agent is unavailable.
#[derive(Debug, Clone, Copy, PartialEq)]
enum AgentUnavailableReason {
    Busy,
    NoAnswer,
}

/// Typed contract for the session → [`QueueApp`] custom events
/// (`AppEvent::Custom`). The wire format is `(name, JSON object)`; this enum
/// is the single place where event names and payload keys are defined, so a
/// typo on either side is a compile error.
pub(crate) enum QueueSignal {
    /// An agent leg is ringing (offer extended).
    AgentRinging {
        leg_id: String,
        agent_uri: String,
        agent_id: Option<String>,
    },
    /// An agent leg answered.
    AgentConnected {
        leg_id: Option<String>,
        agent_uri: String,
        agent_id: Option<String>,
    },
    /// An agent leg rejected the call (e.g. 486).
    AgentBusy {
        leg_id: Option<String>,
        agent_uri: Option<String>,
        agent_id: String,
        reason: String,
    },
    /// An agent leg did not answer in time.
    AgentNoAnswer {
        leg_id: Option<String>,
        agent_uri: Option<String>,
        agent_id: String,
        reason: String,
    },
    /// Kick sequential dialing after the app started.
    DialNext,
    /// Every candidate was unavailable.
    AllAgentsBusy,
}

impl QueueSignal {
    fn event_name(&self) -> &'static str {
        match self {
            QueueSignal::AgentRinging { .. } => "agent_ringing",
            QueueSignal::AgentConnected { .. } => "agent_connected",
            QueueSignal::AgentBusy { .. } => "agent_busy",
            QueueSignal::AgentNoAnswer { .. } => "agent_no_answer",
            QueueSignal::DialNext => "dial_next_agent",
            QueueSignal::AllAgentsBusy => "all_agents_busy",
        }
    }

    /// The `ControllerEvent::Custom` wire pair for this signal.
    pub fn to_custom(&self) -> (String, serde_json::Value) {
        let data = match self {
            QueueSignal::AgentRinging { leg_id, agent_uri, agent_id } => {
                serde_json::json!({
                    "leg_id": leg_id,
                    "agent_uri": agent_uri,
                    "agent_id": agent_id,
                })
            }
            QueueSignal::AgentConnected { leg_id, agent_uri, agent_id } => {
                serde_json::json!({
                    "leg_id": leg_id,
                    "agent_uri": agent_uri,
                    "agent_id": agent_id,
                })
            }
            QueueSignal::AgentBusy { leg_id, agent_uri, agent_id, reason }
            | QueueSignal::AgentNoAnswer { leg_id, agent_uri, agent_id, reason } => {
                serde_json::json!({
                    "leg_id": leg_id,
                    "agent_uri": agent_uri,
                    "agent_id": agent_id,
                    "reason": reason,
                })
            }
            QueueSignal::DialNext | QueueSignal::AllAgentsBusy => serde_json::json!({}),
        };
        (self.event_name().to_string(), data)
    }

    /// Parse an incoming custom event. Unknown names yield `None` (the app
    /// ignores them).
    fn from_custom(name: &str, data: &serde_json::Value) -> Option<Self> {
        let get = |key: &str| data.get(key).and_then(|v| v.as_str().map(str::to_string));
        match name {
            "agent_ringing" => Some(QueueSignal::AgentRinging {
                leg_id: get("leg_id").unwrap_or_default(),
                agent_uri: get("agent_uri").unwrap_or_default(),
                agent_id: get("agent_id"),
            }),
            "agent_connected" => Some(QueueSignal::AgentConnected {
                leg_id: get("leg_id"),
                agent_uri: get("agent_uri")?,
                agent_id: get("agent_id"),
            }),
            "agent_busy" => Some(QueueSignal::AgentBusy {
                leg_id: get("leg_id"),
                agent_uri: get("agent_uri"),
                agent_id: get("agent_id").unwrap_or_default(),
                reason: get("reason").unwrap_or_default(),
            }),
            "agent_no_answer" => Some(QueueSignal::AgentNoAnswer {
                leg_id: get("leg_id"),
                agent_uri: get("agent_uri"),
                agent_id: get("agent_id").unwrap_or_default(),
                reason: get("reason").unwrap_or_default(),
            }),
            "dial_next_agent" => Some(QueueSignal::DialNext),
            "all_agents_busy" => Some(QueueSignal::AllAgentsBusy),
            _ => None,
        }
    }
}

/// Async dial-target locality check: REMOVED — `queue_agent_*` events are
/// single-source (only the queue node emits them; the agent node never does),
/// so they carry `leg_role: "agent"` unconditionally regardless of where the
/// agent is registered. The call-node/agent-node split only applies to the
/// `call_*` leg lifecycle events (see `Leg::remote_registered`).

/// A built-in Queue application for call distribution.
///
/// Routes incoming calls to available agents using configured dialing
/// strategies, with hold music and fallback handling.
///
/// # CC Features (built-in, configurable)
///
/// - **Skill-based routing**: Enable `skill_routing_enabled` and set `required_skills`
/// - **Agent state tracking**: Use `BuiltInAgentRegistry` to track agent states
/// - **SLA monitoring**: Built-in statistics tracking
/// - **Queue announcements**: Position and wait time announcements
/// - **Retry logic**: Configurable retry intervals and max attempts
/// Owned enricher + per-call context captured by
/// `SipSession::start_queue_app` (the enrich context needs the caller /
/// queue / skill-group values only the session has at app start). The
/// queue app re-applies the enricher whenever it (re)builds its dial list
/// dynamically — wait-retention assignment and `resolve_agents` build
/// bare `Location`s that would otherwise reach the agent INVITE without
/// the screen-pop `Call-Info` / `User-to-User` headers.
#[derive(Clone)]
pub struct QueueLocationEnricherSetup {
    pub enricher: Arc<dyn crate::proxy::call::QueueLocationEnricher>,
    pub session_id: String,
    pub queue_name: String,
    pub queue_id: String,
    pub caller: String,
    pub callee: String,
    pub direction: String,
    pub skill_group_id: Option<String>,
    pub ivr_node_id: Option<String>,
    pub caller_headers: Vec<rsipstack::sip::Header>,
}

struct ResolvedAgents {
    locations: Vec<Location>,
    skill_group: Option<String>,
}

struct PendingAgentOffer {
    uri: String,
    leg_id: String,
    agent_id: String,
    skill_group: Option<String>,
    attempt: u32,
}

impl PendingAgentOffer {
    fn add_trace_attribution(&self, detail: &mut serde_json::Value) {
        detail["leg_id"] = serde_json::json!(self.leg_id);
        detail["attempt"] = serde_json::json!(self.attempt);
        if let Some(group) = &self.skill_group {
            detail["skill_group"] = serde_json::json!(group);
        }
    }
}
/// Session-variable key under which a queue entry records its terminal
/// (`abandoned` / `connected`) once its `queue_left` has been emitted. The
/// session reads it on a caller hangup to decide whether an entry that lost
/// its app (bare-error exit) still owes the abandoned terminal.
pub const QUEUE_TERMINAL_VAR: &str = "queue_terminal";

/// One queue invocation. Only replacement waits for cleanup. A caller BYE
/// and a command failure can arrive in either order, including during release.
#[derive(Default)]
pub(crate) struct QueueEntry {
    pub(crate) invocation_id: Option<u64>,
    pub(crate) finished: tokio_util::sync::CancellationToken,
    exit: parking_lot::Mutex<QueueExit>,
}

#[derive(Default)]
struct QueueExit {
    hungup_at: Option<chrono::DateTime<chrono::Utc>>,
    failed: Option<FailedQueue>,
}

struct FailedQueue {
    display_id: String,
    dispatch_id: Option<String>,
    groups: Vec<String>,
    enqueued_at: Option<Instant>,
}

impl QueueEntry {
    pub(crate) async fn caller_hung_up(
        &self,
        ctx: &ApplicationContext,
        registry: Option<&Arc<dyn AgentRegistry>>,
        at: chrono::DateTime<chrono::Utc>,
    ) {
        let failed = {
            let mut exit = self.exit.lock();
            exit.hungup_at.get_or_insert(at);
            exit.failed.take()
        };
        if let Some(queue) = failed {
            complete_open_entry_on_caller_hangup(
                &ctx.session_vars,
                ctx.rwi_gateway.as_ref(),
                registry,
                &ctx.call_info.session_id,
                &queue.display_id,
                queue.dispatch_id.as_deref(),
                &queue.groups,
                queue.enqueued_at.map_or(0, |t| t.elapsed().as_secs()),
                at,
            )
            .await;
        }
    }
}

/// Complete a queue entry whose app died with a bare error before emitting
/// a terminal, now that the caller has hung up: the entry is an abandonment.
/// The [`QUEUE_TERMINAL_VAR`] marker is claimed atomically — `true` when
/// THIS call emitted the abandoned pair, `false` when the entry already
/// closed (its app emitted a terminal) or never opened. Both terminals carry
/// `hungup_at`, the caller's BYE instant (vendor review 2026-12-28, Q2 third
/// shape: "command error first, caller hangup confirmed later").
pub(crate) async fn complete_open_entry_on_caller_hangup(
    session_vars: &DashMap<String, String>,
    gateway: Option<&crate::rwi::RwiGatewayRef>,
    registry: Option<&Arc<dyn AgentRegistry>>,
    call_id: &str,
    queue_id: &str,
    dispatch_id: Option<&str>,
    skill_groups: &[String],
    waited_secs: u64,
    hungup_at: chrono::DateTime<chrono::Utc>,
) -> bool {
    let Some(mut marker) = session_vars.get_mut(QUEUE_TERMINAL_VAR) else {
        return false;
    };
    if marker.as_str() != "open" {
        return false;
    }
    *marker = "abandoned".into();
    drop(marker);
    if let Some(gateway) = gateway {
        gateway.read().broadcast_at(
            &crate::rwi::event::QueueLeft {
                call_id: call_id.to_string(),
                queue_id: queue_id.to_string(),
                reason: Some("abandoned".to_string()),
                skill_groups: (!skill_groups.is_empty()).then(|| skill_groups.to_vec()),
            },
            hungup_at,
        );
    }
    if let (Some(registry), Some(dispatch_id)) = (registry, dispatch_id) {
        registry
            .notify_call_abandoned_at(call_id, dispatch_id, waited_secs, skill_groups, Some(hungup_at))
            .await;
    }
    true
}

pub struct QueueApp {
    /// The queue plan configuration.
    plan: QueuePlan,
    /// Extended queue configuration.
    config: QueueConfig,
    ring_policy: Option<AgentRingPolicy>,
    /// Current state machine state.
    state: QueueState,
    /// Current hold music playback handle (if any).
    hold_playback: Option<PlaybackToken>,
    /// Whether we've already answered the call.
    answered: bool,
    /// Current agent index for sequential dialing.
    current_agent_idx: usize,
    /// Number of dial attempts made.
    dial_attempts: u32,
    /// Dynamically fetched agents from DbRegistry.
    dynamic_agents: Option<ResolvedAgents>,
    /// Optional AgentRegistry for dynamic routing.
    agent_registry: Option<Arc<dyn AgentRegistry>>,
    /// Enricher + per-call context captured by `SipSession::start_queue_app`.
    /// Dynamic dial-list re-resolution (wait-retention assignment /
    /// `resolve_agents`) builds bare locations — without this hook the
    /// agent INVITE loses the screen-pop `Call-Info` / `User-to-User`
    /// headers on those paths.
    location_enricher: Option<QueueLocationEnricherSetup>,
    /// Call ID for tracking.
    call_id: String,
    /// Caller identity (CallInfo.caller) captured at `on_enter` — written to
    /// the shared-queue row so the monitor's queued list can show the number
    /// instead of falling back to the call id.
    caller: String,
    /// When the call entered the queue.
    pub(crate) enqueued_at: Option<Instant>,
    /// Queue entry before candidate resolution, used for CDR wait durations.
    trace_enqueued_at: Option<Instant>,
    /// Counts offers across poll rotations and escalation stages.
    trace_attempt: u32,
    /// In-flight offers. When the first agent answers, the rest are cancelled.
    pending_agents: Vec<PendingAgentOffer>,
    /// Agent legs CANCELLED at ring timeout. Their late signaling (200 OK
    /// racing the CANCEL, the resulting 487 leg-failure, a delayed 180) must
    /// not re-enter the dialing state machine: the timeout handler already
    /// resolved agent presence and moved the call on (wait retention / next
    /// agent / fallback). Cleared per leg when the stale signal is consumed.
    timed_out_legs: HashSet<String>,
    /// Agent legs that have returned 180 Ringing. Queue music is restored only
    /// after every ringing leg has stopped, which matters for parallel offers.
    ringing_agent_legs: HashSet<String>,
    // ── Comfort announcement ──
    /// Comfort prompt playback state.
    comfort_index: usize,
    last_comfort_played: Option<Instant>,
    // ── Escalation ──
    /// Skill groups already escalated (to avoid duplicates).
    pub(crate) escalated_groups: Vec<String>,
    /// Overflow / escalation stage the call is CURRENTLY queued in. `None`
    /// while still in the primary group; Replace and Sequential retain only
    /// the current stage, while Cumulative keeps the joined groups.
    pub(crate) current_group: Option<String>,
    /// When the current overflow stage started (sequential mode). Stage
    /// thresholds are evaluated against this timer, which resets at every
    /// switch; `enqueued_at` remains the global max_wait base.
    pub(crate) stage_started_at: Option<Instant>,
    /// RWI gateway captured from the application context (for queue lifecycle
    /// webhook events). Captured in `on_enter` so that `on_exit` (which has no
    /// context) can still emit abandon events.
    rwi_gateway: Option<crate::rwi::RwiGatewayRef>,
    /// Session-level variable bag shared with the session. The entry's
    /// terminal is recorded under [`QUEUE_TERMINAL_VAR`] so the session can
    /// tell an entry that still owes a terminal (the app died with a bare
    /// error before emitting one) from one that already closed.
    session_vars: Option<Arc<DashMap<String, String>>>,
    /// Dropping the app releases the replacement barrier even on a failed start.
    entry: Option<(Arc<QueueEntry>, tokio_util::sync::DropGuard)>,
    /// Business time of the lifecycle cause that ended this entry (the
    /// caller's BYE instant for an abandonment), handed over by the event
    /// loop through `on_exit_at`. Terminal events are stamped with it so
    /// they report WHEN the hangup happened, not when the cleanup emitted
    /// them (vendor review 2026-12-28: a late-stamped abandonment lost the
    /// downstream routing-point terminal).
    terminal_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Transfer prompt already started for this queue entry (no replays on
    /// agent retries / escalation re-dials).
    transfer_prompt_played: bool,
    transfer_prompt_enabled: bool,
    comfort_prompt_enabled: bool,
    busy_prompt_enabled: bool,
    agent_ringback_enabled: bool,
    no_answer_prompt_enabled: bool,
    /// In-flight prompt tokens; completions are matched by track id so stale
    /// events cannot advance the wrong state.
    transfer_token: Option<PlaybackToken>,
    service_token: Option<PlaybackToken>,
    busy_token: Option<PlaybackToken>,
    no_answer_token: Option<PlaybackToken>,
    comfort_token: Option<PlaybackToken>,
    final_token: Option<PlaybackToken>,
    abandoned_recorded: bool,
    /// Set once `execute_fallback` runs. The fallback owns the call from that
    /// point — wait-retention re-entries and retry polls racing the fallback
    /// (round-exhausted completing while the fallback prompt/failure action is
    /// in flight) must NOT re-dial or re-park the caller, or the fallback
    /// hangup/transfer is lost and the leg lingers forever.
    fallback_executed: bool,
    /// Agent ids this queue entry has dialed (resolve-time or wait-retention
    /// assignments). Used at connect/exit to release *phantom* states: an
    /// agent the queue marked Busy/Ringing for this call that never actually
    /// connected (e.g. rejected with 486 while another agent answered).
    attempted_agents: Vec<String>,
    /// Agent ids this call rang that never answered (ring timeout / late
    /// no-answer signal). Wait-retention polls exclude them when picking the
    /// next offer so a no-answer round-trip rotates to a FRESH agent; once
    /// every resolved candidate is in the set a new rotation starts over the
    /// original list. Never cleared on requeue (that is the point) — only
    /// when a full rotation completes. Distinct from `attempted_agents`,
    /// which is transient phantom-release bookkeeping and is drained by
    /// `release_phantom_agents`.
    no_answer_agents: Vec<String>,
    /// The caller device's own agent identity, resolved once on entry. When
    /// set, every dispatch round excludes it — never self-dispatch
    /// (production 2026-11-15: 1003 dialed *81support and ACD handed the
    /// call BACK to 1003; the customer talked to themselves). NOT resolved
    /// for transfer-in queue entries: a single-step transfer back into the
    /// transferrer's own skill group carries the transferrer's identity as
    /// the caller ANI, and the transfer's explicit routing means that
    /// identity is a legitimate — sometimes the only — dispatch target
    /// (production 2026-11-26; the guard is suppressed via
    /// [`QueueApp::without_self_dispatch_guard`]).
    caller_agent_id: Option<String>,
    /// Whether the caller self-dispatch exclusion is active for this entry.
    /// On for direct queue dials, off for transfer-in entries (see
    /// `caller_agent_id`).
    self_dispatch_guard: bool,
    /// Whether the `max_wait_timeout` has been armed for this queue entry.
    /// Re-entering wait retention (e.g. after a failed dial round) must NOT
    /// re-arm it — `set_timeout` replaces timers, which would extend the
    /// caller's promised max wait on every failed cycle.
    max_wait_armed: bool,
    /// The one-shot post-escalation ring grace was already granted — without
    /// this the `max_wait_timeout` handler would re-grant it forever and the
    /// call could never fall back after a fully-triggered overflow chain.
    max_wait_grace_used: bool,
    /// `queue_joined` was already broadcast by `SipSession::start_queue_app`
    /// (before agent resolution) so it stays the FIRST queue event. When set,
    /// `on_enter` must not emit a duplicate.
    joined_emitted_externally: bool,
    /// ACD re-entry counter. 1 = first join (the on_enter / start_queue_app
    /// emission carries no `attempt`); each re-entry after an agent miss
    /// (no-answer / cancel / reject) that keeps the call queued increments it
    /// and emits `queue_joined{attempt: n}`.
    join_attempt: u32,
    targeted_recovery: bool,
    recovery_requests: std::collections::VecDeque<(String, Vec<String>)>,
}

impl QueueApp {
    /// Create a new `QueueApp` from a [`QueuePlan`] and [`QueueConfig`].
    pub fn new(plan: QueuePlan, config: QueueConfig) -> Self {
        Self {
            plan,
            config,
            ring_policy: None,
            state: QueueState::Init,
            hold_playback: None,
            answered: false,
            current_agent_idx: 0,
            dial_attempts: 0,
            dynamic_agents: None,
            agent_registry: None,
            location_enricher: None,
            call_id: String::new(),
            caller: String::new(),
            caller_agent_id: None,
            self_dispatch_guard: true,
            enqueued_at: None,
            trace_enqueued_at: None,
            trace_attempt: 0,
            pending_agents: Vec::new(),
            timed_out_legs: HashSet::new(),
            ringing_agent_legs: HashSet::new(),
            comfort_index: 0,
            last_comfort_played: None,
            escalated_groups: Vec::new(),
            current_group: None,
            stage_started_at: None,
            rwi_gateway: None,
            session_vars: None,
            entry: None,
            terminal_at: None,
            transfer_prompt_played: false,
            transfer_prompt_enabled: true,
            comfort_prompt_enabled: true,
            busy_prompt_enabled: true,
            agent_ringback_enabled: false,
            no_answer_prompt_enabled: true,
            transfer_token: None,
            service_token: None,
            busy_token: None,
            no_answer_token: None,
            comfort_token: None,
            final_token: None,
            abandoned_recorded: false,
            fallback_executed: false,
            attempted_agents: Vec::new(),
            no_answer_agents: Vec::new(),
            max_wait_armed: false,
            max_wait_grace_used: false,
            joined_emitted_externally: false,
            join_attempt: 1,
            targeted_recovery: false,
            recovery_requests: std::collections::VecDeque::new(),
        }
    }

    /// Set the AgentRegistry for dynamic routing.
    pub fn with_agent_registry(mut self, registry: Arc<dyn AgentRegistry>) -> Self {
        self.agent_registry = Some(registry);
        self
    }

    /// Set the call ID for tracking.
    pub fn with_call_id(mut self, call_id: String) -> Self {
        self.call_id = call_id;
        self
    }

    /// Hand the RWI gateway over at construction, BEFORE the event loop
    /// task starts. `on_enter` also captures it from the application context,
    /// but a caller hangup that cancels the loop before `on_enter` reaches
    /// that line would otherwise leave `on_exit` without a gateway and the
    /// abandoned `queue_left` terminal would never be emitted (vendor review
    /// 2026-12-28, Q2: CCF queue 59 blocks without it). Mirrors the IVR
    /// app's `with_rwi_gateway` in the builtin app factory.
    pub fn with_rwi_gateway(mut self, gateway: Option<crate::rwi::RwiGatewayRef>) -> Self {
        self.rwi_gateway = gateway;
        self
    }

    /// Share the session's variable bag so the entry's terminal can be
    /// recorded for the session (see [`QUEUE_TERMINAL_VAR`]).
    pub fn with_session_vars(mut self, vars: Arc<DashMap<String, String>>) -> Self {
        self.session_vars = Some(vars);
        self
    }

    pub(crate) fn with_queue_entry(mut self, ctx: &ApplicationContext) -> Self {
        let entry = Arc::new(QueueEntry {
            invocation_id: ctx.invocation.as_ref().map(|app| app.app_execution_id),
            ..Default::default()
        });
        ctx.session_extensions.write().insert(entry.clone());
        let guard = entry.finished.clone().drop_guard();
        self.entry = Some((entry, guard));
        self
    }

    /// Attach the queue location enricher + per-call context. See
    /// [`QueueLocationEnricherSetup`].
    pub fn with_location_enricher(mut self, setup: QueueLocationEnricherSetup) -> Self {
        self.location_enricher = Some(setup);
        self
    }

    /// Mark that `queue_joined` was already broadcast upstream
    /// (`SipSession::start_queue_app`, before agent resolution) — `on_enter`
    /// must not emit it again.
    pub fn with_joined_emitted_externally(mut self) -> Self {
        self.joined_emitted_externally = true;
        self
    }

    /// Suppress the caller self-dispatch exclusion for this entry: the queue
    /// was reached through a transfer (single-step / blind REFER), so the
    /// caller ANI is the transferrer's identity and their device is a
    /// legitimate — sometimes the only — dispatch target (production
    /// 2026-11-26: transferring a call back into the transferrer's own
    /// skill group; the identity is inherited, not self-dialed). Direct
    /// queue dials keep the guard (production 2026-11-15 no-self-dispatch).
    pub fn without_self_dispatch_guard(mut self) -> Self {
        self.self_dispatch_guard = false;
        self
    }

    pub(crate) fn with_trace_enqueued_at(mut self, joined_at: Option<Instant>) -> Self {
        self.trace_enqueued_at = joined_at;
        self
    }

    /// Set the escalation plan and primary skill group resolved by the
    /// agent registry at the assembly point. Steps are taken verbatim; an
    /// empty plan leaves escalation disabled.
    pub fn with_escalation_plan(mut self, plan: EscalationPlan, skill_group: String) -> Self {
        self.config.escalation_mode = plan.mode;
        self.config.escalation_timeline = plan.steps;
        self.config.skill_group = Some(skill_group);
        self
    }

    /// Set the primary skill-group id without an escalation plan. Used when
    /// the queue dials a `skill-group:{id}` target but no agent registry is
    /// attached — the id still reaches post-call hooks (CSAT/wrapup/
    /// hold-music) via ApplicationContext.
    pub fn with_skill_group(mut self, skill_group: String) -> Self {
        if self.config.skill_group.is_none() {
            self.config.skill_group = Some(skill_group);
        }
        self
    }

    /// Broadcast a queue lifecycle RWI event via the gateway (if captured).
    /// Mirrors the ACD engine bridge in `cc/mod.rs` (`broadcast`) so that queue
    /// events look identical regardless of which subsystem generated them.
    fn emit_rwi<E: crate::rwi::RwiEventSpec>(&self, event: &E) {
        if let Some(ref gw) = self.rwi_gateway {
            let gw = gw.read();
            gw.broadcast(event);
        }
    }

    /// `emit_rwi` with the entry's business time when it has one: the wire
    /// `timestamp` reports the hangup instant, not the emission instant.
    fn emit_rwi_at<E: crate::rwi::RwiEventSpec>(
        &self,
        event: &E,
        at: Option<chrono::DateTime<chrono::Utc>>,
    ) {
        if let Some(ref gw) = self.rwi_gateway {
            let gw = gw.read();
            match at {
                Some(at) => gw.broadcast_at(event, at),
                None => gw.broadcast(event),
            }
        }
    }

    /// A `queue_left` that pairs the join WITHOUT closing the entry: used
    /// when the app dies for a reason that is not the caller's (a bare
    /// error) — the entry stays owed, so the session-side completion can
    /// still report the abandonment once the caller actually hangs up.
    fn emit_queue_left_pairing(&self, queue_id: String, reason: &str) {
        let groups = self.all_skill_groups();
        self.emit_rwi_at(
            &crate::rwi::event::QueueLeft {
                call_id: self.call_id.clone(),
                queue_id,
                reason: Some(reason.to_string()),
                skill_groups: if groups.is_empty() {
                    None
                } else {
                    Some(groups)
                },
            },
            self.terminal_at,
        );
    }

    /// Emit the entry's TERMINAL `queue_left` (abandoned / connected) and
    /// record it for the session. Overflow stage changes are not terminals
    /// and keep plain `emit_rwi`.
    ///
    /// Returns whether THIS call emitted. The entry marker is swapped
    /// atomically: an entry the session-side completion already closed
    /// (`abandoned`) is not announced twice, whatever order the two emitters
    /// run in; an absent marker (no session bookkeeping) or `open` emits.
    fn emit_queue_left_terminal(&self, queue_id: String, reason: &str) -> bool {
        if let Some(vars) = &self.session_vars {
            let previous = vars.insert(QUEUE_TERMINAL_VAR.to_string(), reason.to_string());
            if previous.as_deref().is_some_and(|value| value != "open") {
                debug!(
                    call_id = %self.call_id,
                    previous = ?previous,
                    "Queue: entry already closed by another emitter; terminal not repeated"
                );
                return false;
            }
        }
        let groups = self.all_skill_groups();
        self.emit_rwi_at(
            &crate::rwi::event::QueueLeft {
                call_id: self.call_id.clone(),
                queue_id,
                reason: Some(reason.to_string()),
                skill_groups: if groups.is_empty() {
                    None
                } else {
                    Some(groups)
                },
            },
            self.terminal_at,
        );
        true
    }

    /// Notify the agent dispatcher that a queued call was abandoned before any
    /// agent answered. Only meaningful for skill-group-routed queues; the CC
    /// addon translates this into `skill_group_call_abandoned`. The event
    /// carries ALL skill groups the call was queued in (primary + overflow
    /// stages).
    async fn notify_abandoned(&self, wait_secs: u64) {
        if !self.skill_events_enabled() {
            return;
        }
        if let Some(ref registry) = self.agent_registry {
            let groups = self.all_skill_groups();
            let _ = registry
                .notify_call_abandoned_at(
                    &self.call_id,
                    self.skill_queue_id(),
                    wait_secs,
                    &groups,
                    self.terminal_at,
                )
                .await;
        }
    }

    /// Notify the agent dispatcher that a sequential overflow stage switched
    /// from `from_group` to `to_group` (waiting-depth accounting stays paired).
    async fn notify_group_switch(&self, from_group: &str, to_group: &str) {
        if !self.skill_events_enabled() {
            return;
        }
        if let Some(ref registry) = self.agent_registry {
            let _ = registry
                .notify_group_switch(&self.call_id, from_group, to_group)
                .await;
        }
    }

    /// Notify the agent dispatcher that a queued call exceeded its max wait
    /// time. CC addon translates this into `skill_group_service_unavailable`.
    async fn notify_timeout(&self, wait_secs: u64) {
        if !self.skill_events_enabled() {
            return;
        }
        if let Some(ref registry) = self.agent_registry {
            let _ = registry
                .notify_call_timeout(&self.call_id, self.skill_queue_id(), wait_secs)
                .await;
        }
    }

    /// Notify the agent dispatcher that a dialled agent leg timed out
    /// without answering (the queue retries). CC addon translates this into
    /// `skill_group_agent_no_answer` (per-round retry analytics).
    async fn notify_no_answer(&self, agent_id: &str, attempt: u32, leg_id: &str) {
        if !self.skill_events_enabled() {
            return;
        }
        if let Some(ref registry) = self.agent_registry {
            let _ = registry
                .notify_agent_no_answer(
                    &self.call_id,
                    self.skill_queue_id(),
                    agent_id,
                    attempt,
                    leg_id,
                )
                .await;
        }
    }

    /// Notify the agent dispatcher that a dialled agent leg REJECTED the
    /// call (486; the queue re-dials). CC addon translates this into
    /// `skill_group_agent_rejected` (per-round retry analytics).
    async fn notify_rejected(&self, agent_id: &str, attempt: u32, leg_id: &str) {
        if !self.skill_events_enabled() {
            return;
        }
        if let Some(ref registry) = self.agent_registry {
            let _ = registry
                .notify_agent_rejected(
                    &self.call_id,
                    self.skill_queue_id(),
                    agent_id,
                    attempt,
                    leg_id,
                )
                .await;
        }
    }

    /// Notify the agent dispatcher that a queued call CONNECTED to an agent
    /// — the queue's success terminal. CC addon translates this into
    /// `skill_group_agent_connected` + `skill_group_call_left{connected}`.
    async fn notify_connected(&self, agent_id: &str, leg_id: &str) {
        if !self.skill_events_enabled() {
            return;
        }
        if let Some(ref registry) = self.agent_registry {
            let wait_secs = self.enqueued_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
            let _ = registry
                .notify_call_connected(
                    &self.call_id,
                    self.skill_queue_id(),
                    agent_id,
                    leg_id,
                    wait_secs,
                )
                .await;
        }
    }

    /// Notify the agent dispatcher that a queued call could not be serviced
    /// and a fallback action executed. CC addon translates this into
    /// `skill_group_service_unavailable`.
    async fn notify_fallback(&self, reason: &str, action: &str) {
        if !self.skill_events_enabled() {
            return;
        }
        if let Some(ref registry) = self.agent_registry {
            let _ = registry
                .notify_call_fallback(&self.call_id, self.skill_queue_id(), reason, action)
                .await;
        }
    }

    /// Whether skill-group lifecycle hooks should fire.
    fn skill_events_enabled(&self) -> bool {
        self.config.skill_routing_enabled || self.config.skill_group.is_some()
    }

    /// Queue / skill-group id reported to the dispatcher (prefer skill group).
    ///
    /// After a sequential overflow switch the dispatcher must attribute
    /// abandon/timeout events to the stage group the call is queued in NOW,
    /// not the primary group it originally joined.
    fn skill_queue_id(&self) -> &str {
        if let Some(group) = self.current_group.as_deref() {
            return group;
        }
        self.config
            .skill_group
            .as_deref()
            .unwrap_or(self.config.name.as_str())
    }

    /// All skill groups this call has been queued in, primary first, in join
    /// order, deduplicated. Reported on terminal `queue_left` events and to
    /// the dispatcher so consumers see the COMPLETE skill-group picture even
    /// after overflow switches.
    fn all_skill_groups(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some(primary) = self.config.skill_group.as_deref() {
            if !primary.is_empty() {
                out.push(primary.to_string());
            }
        }
        for group in &self.escalated_groups {
            if !out.contains(group) {
                out.push(group.clone());
            }
        }
        out
    }

    /// Skill-group queues with a registry may wait for Idle agents (wait retention).
    fn allows_wait_retention(&self) -> bool {
        self.config.skill_group.is_some() && self.agent_registry.is_some()
    }

    fn arm_max_wait_timeout(&mut self, ctrl: &mut CallController) {
        if self.max_wait_armed {
            // Already armed (initial entry or earlier wait-retention round) —
            // keep the original deadline so failed dial rounds cannot extend
            // the caller's promised max wait.
            return;
        }
        // 0 = infinite loop wait (acceptance: keep comfort/retry until caller
        // hangs up; do not auto-fallback on a wall-clock max_wait).
        if self.config.max_wait_secs == 0 {
            info!(
                queue = %self.config.name,
                "Queue: max_wait_secs=0 — infinite wait (no max_wait_timeout)"
            );
            return;
        }
        self.max_wait_armed = true;
        ctrl.set_timeout(
            "max_wait_timeout",
            Duration::from_secs(self.config.max_wait_secs),
        );
    }

    /// Exclusions for the next dispatch round: the ring-timeout/no-answer
    /// rotation plus THE CALLER'S OWN identity (never self-dispatch — the
    /// caller device can itself be a registered agent). The caller identity
    /// is only resolved for direct queue dials; a transfer-in entry carries
    /// the transferrer's identity as caller ANI and must stay dispatchable.
    fn dispatch_exclusions(&self) -> Vec<String> {
        let mut excluded = self.no_answer_agents.clone();
        if let Some(id) = &self.caller_agent_id
            && !excluded.contains(id)
        {
            excluded.push(id.clone());
        }
        excluded
    }

    /// Resolve the caller URI to its agent identity once (the caller device
    /// can itself be a registered agent — self-dispatch: 1003 dialed
    /// *81support and ACD handed the call BACK to 1003, production
    /// 2026-11-15). A non-agent caller — or a transfer-in entry, where the
    /// caller ANI is the transferrer and their device is a legitimate
    /// target — leaves this empty.
    async fn resolve_caller_agent_id(&mut self) {
        if self.caller_agent_id.is_some() || !self.self_dispatch_guard {
            return;
        }
        if let Some(registry) = &self.agent_registry
            && let Some(record) = registry.find_agent_by_uri(&self.caller).await
        {
            info!(
                call_id = %self.call_id,
                agent_id = %record.agent_id,
                %self.caller,
                "Queue: caller is itself a registered agent — excluded from dispatch (no self-dispatch)"
            );
            self.caller_agent_id = Some(record.agent_id);
        }
    }

    /// Remember an agent id this queue entry dialed (for phantom release).
    fn record_attempted_agent(&mut self, agent_id: String) {
        if agent_id.is_empty() {
            return;
        }
        if !self.attempted_agents.contains(&agent_id) {
            self.attempted_agents.push(agent_id);
        }
    }

    /// Remember an agent that rang for THIS call without being answered, so
    /// wait-retention polls prefer a fresh candidate (no-answer rotation).
    fn record_no_answer_agent(&mut self, agent_id: String) {
        if agent_id.is_empty() || self.no_answer_agents.contains(&agent_id) {
            return;
        }
        self.no_answer_agents.push(agent_id);
    }

    /// Resolve the registry agent_id behind a dialed URI (falls back to the
    /// URI user part).
    async fn agent_id_for_uri(&self, uri: &str) -> String {
        // Browser Contacts have temporary user parts; the registration owns the agent identity.
        let registered_uri = self.get_agents().into_iter()
            .find(|location| location.aor.to_string() == uri)
            .and_then(|location| location.registered_aor.as_ref())
            .map(ToString::to_string);
        let uri = registered_uri.as_deref().unwrap_or(uri);
        if let Some(ref registry) = self.agent_registry {
            let agents = registry.list_agents().await;
            if let Some(a) = agents.iter().find(|a| a.uri == uri) {
                return a.agent_id.clone();
            }
        }
        extract_sip_username(uri).unwrap_or_else(|| uri.to_string())
    }

    /// Pin the CC agent attribution (PinAgentMeta) BEFORE the LegAdd so the
    /// leg-level `call_ringing` carries `agent_id` without racing the CC
    /// session hook. Fire-and-forget.
    async fn pin_agent_for_dial(
        &mut self,
        ctrl: &CallController,
        agent_id: &str,
        uri: &str,
        skill_group: Option<&str>,
    ) -> u32 {
        self.trace_attempt += 1;
        if agent_id.is_empty() {
            return self.trace_attempt;
        }
        let name = self.resolve_agent_display_name(uri).await;
        ctrl.pin_agent_meta(Some(agent_id.to_string()), Some(name.clone()));
        // Record the agent assignment in the CDR trace so the timeline shows
        // WHICH agent the queue offered the call to (id + display name) and
        // the queue / skill group it was dispatched from. Complements the
        // RWI `queue_agent_offered` event; the terminal answer/reject traces
        // then close the story.
        let queue = self.config.name.clone();
        let label = if name.is_empty() {
            agent_id.to_string()
        } else {
            format!("{} ({})", name, agent_id)
        };
        let mut detail = serde_json::json!({
            "agent_id": agent_id,
            "attempt": self.trace_attempt,
        });
        if !name.is_empty() {
            detail["agent_name"] = serde_json::Value::String(name);
        }
        if !queue.is_empty() {
            detail["queue_name"] = serde_json::Value::String(queue.clone());
        }
        if let Some(group) = skill_group {
            detail["skill_group"] = serde_json::json!(group);
        }
        ctrl.record_trace(
            crate::call_errors::TraceEvent::new(
                crate::call_errors::TraceKind::Queue,
                format!("Offering call to agent {}", label),
            )
            .severity(crate::call_errors::ErrSeverity::Info)
            .detail(detail),
        );
        self.trace_attempt
    }

    fn trace_wait_at(&self, at: Instant) -> Option<Duration> {
        self.trace_enqueued_at
            .or(self.enqueued_at)
            .map(|joined| at.saturating_duration_since(joined))
    }

    /// Record the caller's queue wait and attribution for the leg that answered.
    fn connected_trace_event(
        &self,
        agent_id: &str,
        offer: Option<&PendingAgentOffer>,
        connected_at: Instant,
    ) -> crate::call_errors::TraceEvent {
        let agent_id = offer.map_or(agent_id, |offer| offer.agent_id.as_str());
        let mut detail = serde_json::json!({ "agent_id": agent_id });
        if !self.config.name.is_empty() {
            detail["queue_name"] = serde_json::json!(self.config.name);
        }
        if let Some(offer) = offer {
            offer.add_trace_attribution(&mut detail);
        }
        let wait = self.trace_wait_at(connected_at);
        if let Some(wait) = wait {
            detail["wait_secs"] = serde_json::json!(wait.as_secs());
        }
        let mut ev = crate::call_errors::TraceEvent::new(
            crate::call_errors::TraceKind::Queue,
            format!("Agent {} connected", agent_id),
        )
        .severity(crate::call_errors::ErrSeverity::Info)
        .detail(detail);
        ev.duration_ms = wait.map(|wait| wait.as_millis() as i64);
        ev
    }

    fn terminal_offer_trace_detail(
        &self,
        agent_id: &str,
        offer: Option<&PendingAgentOffer>,
    ) -> serde_json::Value {
        let mut detail = serde_json::json!({
            "agent_id": agent_id,
            "queue_id": self.config.name,
        });
        if let Some(offer) = offer {
            offer.add_trace_attribution(&mut detail);
        }
        detail
    }

    /// Build the terminal CDR trace entry for an exhausted queue wait: the
    /// caller waited out max_wait and the fallback path is about to own the
    /// call. Mirrors the `queue_wait_timeout` RWI event.
    fn max_wait_trace_event(&self, at: Instant) -> crate::call_errors::TraceEvent {
        let queue = self.config.name.clone();
        let skill_group = self.skill_queue_id().to_string();
        let wait = self.trace_wait_at(at);
        let mut detail = serde_json::json!({ "wait_secs": wait.unwrap_or_default().as_secs() });
        if !queue.is_empty() {
            detail["queue_name"] = serde_json::Value::String(queue.clone());
        }
        if !skill_group.is_empty() && skill_group != queue {
            detail["skill_group"] = serde_json::Value::String(skill_group);
        }
        let mut ev = crate::call_errors::TraceEvent::new(
            crate::call_errors::TraceKind::Queue,
            "Queue wait timed out",
        )
        .severity(crate::call_errors::ErrSeverity::Warn)
        .detail(detail);
        ev.duration_ms = wait.map(|wait| wait.as_millis() as i64);
        ev
    }

    /// Build the CDR trace entry for an escalation step firing: the stage
    /// wait crossed `threshold_secs` and the call joined another skill group
    /// (Replace / Cumulative / Sequential alike). Complements the
    /// `queue_overflow_joined` RWI event so the CDR timeline shows overflow
    /// stages too, not just the RWI stream. `duration_ms` rides the STAGE
    /// clock (per-stage dwell in Sequential mode), same as `wait_secs`.
    fn overflow_trace_event(
        &self,
        skill_group: &str,
        mode: &EscalationMode,
        threshold_secs: u64,
        wait: Duration,
    ) -> crate::call_errors::TraceEvent {
        let detail = serde_json::json!({
            "skill_group": skill_group,
            "mode": format!("{:?}", mode),
            "threshold_secs": threshold_secs,
            "wait_secs": wait.as_secs(),
            "queue_name": self.config.name,
        });
        let mut ev = crate::call_errors::TraceEvent::new(
            crate::call_errors::TraceKind::Queue,
            format!("Overflowed to skill group '{}'", skill_group),
        )
        .severity(crate::call_errors::ErrSeverity::Info)
        .detail(detail);
        ev.duration_ms = Some(wait.as_millis() as i64);
        ev
    }

    /// Release phantom agent states bound to THIS call (never-connected
    /// Ringing reservations / phantom Busy from rejections).
    ///
    /// - `Ringing{call_id}` → Idle (agent never answered; leg cancelled or
    ///   originate failed) — immediately schedulable again.
    /// - `Busy{call_id}` → Wrapup (agent rejected; short unschedulable via
    ///   the backend's wrapup timer) — bounded recovery, never stuck Busy.
    ///
    /// `exclude` skips the agent that actually connected (its real lifecycle
    /// is owned by the call-session hooks).
    /// Sweep every agent the registry holds reserved for THIS call into the
    /// attempted set, so `release_phantom_agents` covers them. Runs from
    /// `on_enter` (adopting the ACD's pre-app reservation) and again from
    /// `on_exit` — a cancel that wins before `on_enter` got there must still
    /// release the seat (idempotent: `record_attempted_agent` dedupes).
    async fn adopt_pre_app_reservations(&mut self) {
        let Some(registry) = self.agent_registry.clone() else {
            return;
        };
        for agent_id in registry.agents_ringing_for_call(&self.call_id).await {
            // The ACD reserved the caller before this app started (the
            // caller device can itself be a registered agent — production
            // 2026-11-15: 1003 dialed *81support and was handed back to
            // itself). The reservation is released instead of adopted so
            // the excluded caller never gets rung. Transfer-in entries
            // keep the guard off.
            if self.caller_agent_id.as_deref() == Some(agent_id.as_str()) {
                registry
                    .release_unanswered_reservation(&agent_id, &self.call_id)
                    .await;
                info!(call_id = %self.call_id, agent_id = %agent_id,
                    "Queue: excluded caller from pre-app reservation");
                continue;
            }
            info!(
                agent = %agent_id,
                "Queue: adopting pre-app reservation into attempted set"
            );
            self.record_attempted_agent(agent_id);
        }
    }

    async fn release_phantom_agents(&mut self, exclude: Option<&str>) {
        if self.attempted_agents.is_empty() {
            return;
        }
        let Some(ref registry) = self.agent_registry else {
            self.attempted_agents.clear();
            return;
        };
        let attempted = std::mem::take(&mut self.attempted_agents);
        for agent_id in attempted {
            if Some(agent_id.as_str()) == exclude {
                continue;
            }
            let released = registry.release_call(&agent_id, &self.call_id).await;
            if released {
                info!(
                    agent = %agent_id,
                    call_id = %self.call_id,
                    "Queue: released phantom agent state bound to this call"
                );
            }
        }
    }

    fn arm_queue_retry(&self, ctrl: &mut CallController) {
        let secs = self.config.retry_interval_secs.max(1);
        ctrl.set_timeout("queue_retry", Duration::from_secs(secs));
    }

    /// Enter wait-retention: answer, play hold/comfort, poll for Idle agents.
    async fn enter_waiting_for_agent(
        &mut self,
        ctrl: &mut CallController,
    ) -> anyhow::Result<AppAction> {
        // Idempotent re-entry: the app is ALREADY in wait retention. Restarting
        // hold music / retention prompts / the announce here would duplicate
        // them, so drop any stale dispatch claim and make sure the poll timer
        // stays armed instead.
        //
        // The timer matters: `try_offer_from_wait` CANCELS `queue_retry` right
        // before dialing, so a poll round whose resolved agents all became
        // unavailable (or a late `dial_next_agent` kick from the session)
        // depends on this re-entry to keep the clock running.
        if matches!(
            self.state,
            QueueState::WaitingForAgent | QueueState::PlayingComfortPrompt
        ) {
            if let Some(ref registry) = self.agent_registry {
                registry.fifo_release_dispatch(&self.call_id).await;
            }
            self.arm_queue_retry(ctrl);
            return Ok(AppAction::Continue);
        }
        info!(
            queue = %self.config.name,
            skill_group = ?self.config.skill_group,
            "Queue: no Idle agents — entering wait retention"
        );
        // Self-heal: an agent stuck on a dead session would keep the queue
        // empty until the periodic watchdog tick.
        if !self.targeted_recovery
            && let Some(ref registry) = self.agent_registry
        {
            let released = registry.reconcile_dead_call_bindings().await;
            if released > 0 {
                info!(
                    queue = %self.config.name,
                    released,
                    "Queue: reconciled dead agent bindings before wait retention"
                );
            }
        }
        if !self.answered {
            ctrl.answer().await?;
            self.answered = true;
        }
        // ── FIFO gate bookkeeping ────────────────────────────────────────
        // Release a leftover "dispatching" claim (dial round exhausted);
        // then synchronously (re-)register the waiting row so every node's
        // gate sees this call BEFORE its first poll — the async event tap
        // alone is lossy under backpressure. Both are idempotent: an
        // existing row keeps its original enqueued_at → queue position is
        // preserved across dial-fail round-trips.
        //
        // The row write is UNCONDITIONAL (see `AgentRegistry::fifo_register_wait`
        // docs): the monitor's queued list, longest-wait alerts and 30s queue
        // snapshots all read it, so a wait-retention call must never skip it
        // (gating it on `strict_fifo` used to hide entire queues). Skill-group
        // rows use the group id — what the dispatch gate queries and what the
        // monitor joins on; `allows_wait_retention` guarantees a skill group
        // here, the display id is only a safety net.
        if let Some(ref registry) = self.agent_registry {
            registry.fifo_release_dispatch(&self.call_id).await;
            let row_group = self
                .current_group
                .clone()
                .or_else(|| self.config.skill_group.clone())
                .unwrap_or_else(|| self.config.name.clone());
            // Carry the per-call priority so higher-priority waiters
            // preempt earlier default-priority ones in the gate order
            // (priority DESC, then enqueued_at ASC); the caller id keeps
            // the monitor's queued list showing the real number.
            registry
                .fifo_register_wait(
                    &row_group,
                    &self.call_id,
                    &self.caller,
                    crate::call::clamp_priority_u32_to_i32(self.config.priority),
                )
                .await;
        }
        self.state = QueueState::WaitingForAgent;
        self.ringing_agent_legs.clear();
        self.start_hold_music(ctrl).await?;
        if self.config.announce_position {
            self.announce_position(ctrl).await?;
        }
        // First comfort/retention prompt as soon as practical.
        self.maybe_play_comfort_or_ewt(ctrl).await?;
        self.arm_max_wait_timeout(ctrl);
        self.arm_queue_retry(ctrl);
        if let Some(delay) = self.next_escalation_check_delay() {
            ctrl.set_timeout("escalation_check", delay);
        }
        Ok(AppAction::Continue)
    }

    /// Poll for an Idle agent while in wait retention; dial when one appears.
    async fn try_offer_from_wait(
        &mut self,
        ctrl: &mut CallController,
    ) -> anyhow::Result<AppAction> {
        // Comfort playback may temporarily own the state while an offer rings.
        if self.call_already_connected() || !self.pending_agents.is_empty() {
            return Ok(AppAction::Continue);
        }
        if self.fallback_executed {
            debug!(
                queue = %self.config.name,
                "Queue: fallback already executed — skipping wait-retention offer"
            );
            return Ok(AppAction::Continue);
        }
        if !matches!(
            self.state,
            QueueState::WaitingForAgent
                | QueueState::PlayingComfortPrompt
                | QueueState::PlayingHold { .. }
        ) {
            return Ok(AppAction::Continue);
        }

        // Poll groups in a fixed order:
        // - Replace / Sequential overflow: ONLY the current stage group. The previous
        //   stage was dequeued at the switch (`queue_left` + group-switch
        //   accounting) — polling it would resurrect the departed queue.
        // - Cumulative: the primary group first, then every group
        //   whose escalation step already triggered. `check_escalation`
        //   consumes each step ONE-SHOT (`escalated_groups`) even when the
        //   widened resolve came back empty (overflow group all busy at the
        //   trigger), and the escalation timer stops re-arming once every
        //   step has fired — without widening the poll here, those overflow
        //   agents would never be offered again even after turning Idle.
        //   The widened poll is the recovery path for that window.
        let poll_groups: Vec<String> = if let Some(stage) = self.current_group.clone() {
            vec![stage]
        } else {
            let mut groups = self
                .config
                .skill_group
                .clone()
                .into_iter()
                .collect::<Vec<_>>();
            for group in &self.escalated_groups {
                if !groups.contains(group) {
                    groups.push(group.clone());
                }
            }
            groups
        };
        if poll_groups.is_empty() {
            self.arm_queue_retry(ctrl);
            return Ok(AppAction::Continue);
        }
        let Some(ref registry) = self.agent_registry else {
            self.arm_queue_retry(ctrl);
            return Ok(AppAction::Continue);
        };

        let priority = crate::call::clamp_priority_u32_to_i32(self.config.priority);
        // The first group keeps the legacy poll verbatim (exclusion rotation +
        // targeted self-heal): it is the queue the call is booked under.
        // Escalated overflow groups are opportunistic widening — plain polls
        // with the same exclusion rotation, taken only when the first group
        // came back empty this tick.
        let mut poll_iter = poll_groups.iter();
        let poll_group = poll_iter.next().expect("poll list is non-empty");
        let mut selected_group = poll_group;
        let target = format!("skill-group:{}", poll_group);
        let mut uris = registry
            .resolve_target_with_exclusions(
                &target,
                None,
                &self.call_id,
                priority,
                &self.dispatch_exclusions(),
            )
            .await;
        if uris.is_empty() {
            // Self-heal, then re-poll: heals this caller within one poll
            // instead of waiting for the periodic watchdog.
            if !self.targeted_recovery && registry.reconcile_dead_call_bindings().await > 0 {
                info!(
                    queue = %self.config.name,
                    skill_group = %poll_group,
                    "Queue: dead agent bindings healed — re-polling candidates"
                );
                uris = registry
                    .resolve_target_with_exclusions(
                        &target,
                        None,
                        &self.call_id,
                        priority,
                        &self.dispatch_exclusions(),
                    )
                    .await;
            }
        }
        // Escalated overflow groups (cumulative/replace recovery): offer an
        // agent from them only after the call's own group had no candidate
        // this tick. Each keeps its own FIFO gate (plain resolve path).
        if uris.is_empty() {
            for overflow_group in poll_iter {
                let overflow_target = format!("skill-group:{}", overflow_group);
                let candidate = registry
                    .resolve_target_with_exclusions(
                        &overflow_target,
                        None,
                        &self.call_id,
                        priority,
                        &self.dispatch_exclusions(),
                    )
                    .await;
                if !candidate.is_empty() {
                    info!(
                        queue = %self.config.name,
                        skill_group = %overflow_group,
                        "Queue: escalated overflow group has an Idle agent — offering"
                    );
                    selected_group = overflow_group;
                    uris = candidate;
                    break;
                }
            }
        }
        // Start a new rotation only after every joined group has had a
        // chance to reserve a candidate that has not already no-answered.
        // The fresh rotation drops the no-answer exclusions but KEEPS the
        // caller exclusion — a rotation reset must never dispatch the call
        // back to the caller's own device (self-dispatch).
        if uris.is_empty() && !self.no_answer_agents.is_empty() {
            let caller_exclusion = self
                .caller_agent_id
                .iter()
                .cloned()
                .collect::<Vec<_>>();
            for group in &poll_groups {
                uris = registry
                    .resolve_target_with_exclusions(
                        &format!("skill-group:{group}"),
                        None,
                        &self.call_id,
                        priority,
                        &caller_exclusion,
                    )
                    .await;
                if !uris.is_empty() {
                    selected_group = group;
                    self.no_answer_agents.clear();
                    break;
                }
            }
        }
        if uris.is_empty() {
            debug!(skill_group = %poll_group, "Queue: wait retention poll — still no Idle agent");
            self.arm_queue_retry(ctrl);
            return Ok(AppAction::Continue);
        }

        info!(
            skill_group = %poll_group,
            agents = uris.len(),
            "Queue: Idle agent available — leaving wait retention"
        );
        ctrl.cancel_timeout("queue_retry");

        let locations: Vec<Location> = uris
            .iter()
            .map(|uri| Location {
                aor: uri.parse().unwrap_or_default(),
                contact_raw: Some(uri.clone()),
                ..Default::default()
            })
            .collect();
        let locations = self.enrich_locations(locations).await;
        self.dynamic_agents = Some(ResolvedAgents {
            locations,
            skill_group: Some(selected_group.clone()),
        });
        self.current_agent_idx = 0;
        self.dial_attempts = 0;

        if !matches!(self.state, QueueState::PlayingComfortPrompt) {
            self.start_hold_music(ctrl).await?;
        }
        self.dial_next_agent(ctrl).await
    }

    /// Get the next action based on fallback configuration.
    async fn execute_fallback(&mut self, ctrl: &mut CallController) -> anyhow::Result<AppAction> {
        self.state = QueueState::ExecutingFallback;
        self.fallback_executed = true;

        let (action, info) = match &self.plan.fallback {
            Some(QueueFallbackAction::Failure(failure_action)) => (
                self.get_fallback_action(failure_action),
                &crate::proxy::proxy_call::error_catalog::QUEUE_ALL_AGENTS_UNAVAILABLE,
            ),
            Some(QueueFallbackAction::Redirect { target }) => (
                {
                    info!(call_id = %self.call_id, target = %target, "Queue: fallback redirect");
                    AppAction::Transfer(target.to_string())
                },
                &crate::proxy::proxy_call::error_catalog::QUEUE_REDIRECT_FAILED,
            ),
            None => (
                AppAction::Hangup {
                    reason: Some(CallRecordHangupReason::ServerUnavailable),
                    code: Some(486),
                },
                &crate::proxy::proxy_call::error_catalog::QUEUE_ALL_AGENTS_UNAVAILABLE_DEFAULT,
            ),
        };

        // Unified error: log at severity + `call_error` RWI + CDR trace entry.
        ctrl.report_call_error(
            "queue",
            info,
            Some(serde_json::json!({
                "queue": self.config.name,
                "wait_secs": self.enqueued_at.map(|t| t.elapsed().as_secs()),
            })),
        );

        let action_label = match &action {
            AppAction::Transfer(t) => format!("transfer:{}", t),
            AppAction::Hangup { .. } => "hangup".to_string(),
            _ => "other".to_string(),
        };

        // Notify the skill-group dispatcher that the call could not be serviced.
        let reason = "no_agent";
        self.notify_fallback(reason, &action_label).await;

        // Emit RWI queue lifecycle event: a fallback action was executed.
        self.emit_rwi(&crate::rwi::event::QueueFallbackExecuted {
            call_id: self.call_id.clone(),
            queue_id: self.config.name.clone(),
            action: action_label,
            reason: reason.to_string(),
        });

        Ok(action)
    }

    /// Get fallback action without executing it.
    fn get_fallback_action(&self, action: &FailureAction) -> AppAction {
        match action {
            FailureAction::Hangup { code, reason } => {
                info!(call_id = %self.call_id, ?code, ?reason, "Queue: hangup fallback");
                AppAction::Hangup {
                    reason: reason
                        .as_ref()
                        .map(|_| CallRecordHangupReason::ServerUnavailable),
                    code: code.as_ref().map(|c| c.code()),
                }
            }
            FailureAction::PlayThenHangup {
                audio_file: _,
                use_early_media: _,
                status_code,
                reason,
            } => {
                info!(call_id = %self.call_id, "Queue: play then hangup fallback");
                AppAction::Hangup {
                    reason: reason
                        .as_ref()
                        .map(|_| CallRecordHangupReason::ServerUnavailable),
                    code: Some(status_code.code()),
                }
            }
            FailureAction::Transfer(endpoint) => {
                info!(call_id = %self.call_id, target = ?endpoint, "Queue: transfer fallback");
                match endpoint {
                    crate::call::TransferEndpoint::Uri(uri) => AppAction::Transfer(uri.to_string()),
                    crate::call::TransferEndpoint::Queue(queue_name) => {
                        AppAction::Transfer(format!("queue:{}", queue_name))
                    }
                    crate::call::TransferEndpoint::RoutePoint(route_point) => {
                        AppAction::Transfer(format!("toivr:{}", route_point))
                    }
                    crate::call::TransferEndpoint::Ivr(ivr_name) => {
                        AppAction::Transfer(format!("ivr:{}", ivr_name))
                    }
                    crate::call::TransferEndpoint::Voicemail(ext) => {
                        AppAction::Transfer(format!("voicemail:{}", ext))
                    }
                    crate::call::TransferEndpoint::Conference(id) => {
                        AppAction::Transfer(format!("conference:{}", id))
                    }
                    crate::call::TransferEndpoint::Realtime(preset) => {
                        AppAction::Transfer(format!("realtime:{}", preset))
                    }
                }
            }
        }
    }

    /// Start or restart hold music.
    async fn start_hold_music(&mut self, ctrl: &mut CallController) -> anyhow::Result<()> {
        if let Some(ref hold) = self.plan.hold
            && let Some(ref audio_file) = hold.audio_file
        {
            debug!(file = %audio_file, "Queue: starting hold music");
            self.hold_playback = Some(ctrl.play_audio(audio_file, true).await?);
        }
        Ok(())
    }

    /// Replace queue music with the ringback callers expect after an agent's
    /// leg has actually returned 180 Ringing.
    async fn start_agent_ringback(&mut self, ctrl: &mut CallController) -> anyhow::Result<()> {
        debug!(file = %crate::call::DEFAULT_QUEUE_HOLD_AUDIO, "Queue: starting agent ringback");
        self.transfer_token = None;
        self.comfort_token = None;
        self.state = QueueState::DialingAgents {
            attempt: self.dial_attempts,
        };
        // Keep ringback active until the answer or timeout path replaces it.
        self.hold_playback = Some(
            ctrl.play_audio_with_options(crate::call::DEFAULT_QUEUE_HOLD_AUDIO, None, true, true)
                .await?,
        );
        Ok(())
    }

    /// Get agent locations from dial strategy or dynamic agents.
    fn get_agents(&self) -> Vec<&Location> {
        if let Some(ref agents) = self.dynamic_agents {
            return agents.locations.iter().collect();
        }
        match &self.plan.dial_strategy {
            Some(DialStrategy::Sequential(locations)) => locations.iter().collect(),
            Some(DialStrategy::Parallel(locations)) => locations.iter().collect(),
            None => Vec::new(),
        }
    }

    fn current_dial_skill_group(&self) -> Option<String> {
        match &self.dynamic_agents {
            Some(agents) => agents.skill_group.clone(),
            None => self.config.skill_group.clone(),
        }
    }

    /// Re-apply the queue location enricher to a dynamically (re)built dial
    /// list. `SipSession::start_queue_app` enriches the plan's own locations;
    /// every later re-resolution (`resolve_agents`, wait-retention
    /// assignment) builds bare `Location`s that need this to keep the
    /// screen-pop `Call-Info` / `User-to-User` headers on the agent INVITE.
    async fn enrich_locations(&self, locations: Vec<Location>) -> Vec<Location> {
        let Some(setup) = &self.location_enricher else {
            return locations;
        };
        let ctx = crate::proxy::call::QueueEnrichContext {
            session_id: &setup.session_id,
            queue_name: &setup.queue_name,
            queue_id: &setup.queue_id,
            caller: &setup.caller,
            callee: &setup.callee,
            direction: &setup.direction,
            skill_group_id: setup.skill_group_id.as_deref(),
            ivr_node_id: setup.ivr_node_id.as_deref(),
            caller_headers: &setup.caller_headers,
        };
        setup.enricher.enrich(locations, &ctx).await
    }

    /// Structural guarantee for EVERY queue-originated agent INVITE:
    /// `User-to-User` (queue/skill-group context) is always present,
    /// `Call-Info;purpose=render` whenever screen-pop URLs are configured.
    ///
    /// Locations already enriched (plan / dynamic lists) pass through
    /// unchanged; raw-URI dials (escalation `dial_agents`, autonomous
    /// auto-select, overflow) are enriched on the fly.
    async fn leg_headers_for(&mut self, uri: &str) -> Vec<rsipstack::sip::Header> {
        if self.pending_agents.is_empty() {
            self.ring_policy = self.agent_registry.as_ref()
                .and_then(|registry| registry.agent_ring_policy());
        }
        let mut headers = self.enriched_leg_headers_for(uri).await;
        // Only the backend's explicit client mode opts an offer into expiry events.
        headers.retain(|header| {
            crate::call::sip::ring_timeout_offer(std::slice::from_ref(header)).is_none()
        });
        if let Some(policy) = self.ring_policy.as_ref().filter(|policy| !policy.server_owned)
            && let Some(registry) = &self.agent_registry
            && let Some(token) = registry.prepare_client_ring_offer(uri, &self.call_id, policy).await
        {
            headers.push(rsipstack::sip::Header::Other(
                "Call-Info".into(),
                format!("<{token}>;purpose=ring-timeout"),
            ));
        }
        headers
    }

    async fn enriched_leg_headers_for(&self, uri: &str) -> Vec<rsipstack::sip::Header> {
        if let Some(loc) = self
            .get_agents()
            .into_iter()
            .find(|l| l.aor.to_string() == uri)
            && let Some(headers) = &loc.headers
            && headers.iter().any(|h| h.name().eq_ignore_ascii_case("User-to-User"))
        {
            return headers.clone();
        }
        let loc = Location {
            aor: uri.parse().unwrap_or_default(),
            contact_raw: Some(uri.to_string()),
            ..Default::default()
        };
        let enriched = self.enrich_locations(vec![loc]).await;
        enriched
            .into_iter()
            .next()
            .and_then(|l| l.headers)
            .unwrap_or_default()
    }

    /// Check if we should use parallel dialing.
    /// NOTE: an explicit `Parallel` dial strategy is honored even for
    /// skill-group queues — it is an operator opt-in to ring-all. The default
    /// (sequential) mode offers ONE agent at a time; the no-answer rotation
    /// (`no_answer_agents` filter + per-agent wait-retention re-entry) applies
    /// to that default path.
    fn is_parallel(&self) -> bool {
        matches!(self.plan.dial_strategy, Some(DialStrategy::Parallel(_)))
    }

    /// True once an agent answered this call (direct connect, during the
    /// transfer prompt, or while the service prompt is playing).
    fn call_already_connected(&self) -> bool {
        matches!(
            self.state,
            QueueState::Connected { .. }
                | QueueState::PlayingServicePrompt { .. }
                | QueueState::PlayingTransferPrompt {
                    connected_agent: Some(_)
                }
        )
    }

    /// Check via the agent registry whether the agent behind `uri` can still
    /// receive this call. An agent is dialable when it is `Idle` with spare
    /// concurrency, or when it was reserved FOR THIS CALL (resolve-time
    /// reservation moves the primary agent `Idle → Ringing`). Returns `None`
    /// when availability cannot be determined (no registry attached, or the
    /// agent cannot be identified) so callers keep the legacy dial behavior.
    pub(crate) async fn agent_availability(
        registry: &dyn AgentRegistry,
        uri: &str,
        own_call_id: &str,
    ) -> Option<bool> {
        let agents = registry.list_agents().await;
        let agent_id = agents
            .iter()
            .find(|a| a.uri == uri)
            .map(|a| a.agent_id.clone())
            .or_else(|| extract_sip_username(uri))?;
        let agent = registry.get_agent(&agent_id).await?;
        // Schedulable = capacity AND actually Idle. The queue's sequential
        // target list is a snapshot resolved at dispatch start; an agent that
        // moved to Wrapup (no-answer cooldown / just finished), Away, Dnd or
        // Offline since then must NOT be re-dialled from the stale list —
        // presence changed, the resolve-time Idle filter no longer holds.
        // (Ringing reserved for OUR call = our own in-flight reservation.)
        if agent.has_capacity() && matches!(agent.presence, PresenceState::Idle) {
            return Some(true);
        }
        if matches!(
            &agent.presence,
            PresenceState::Ringing {
                call_id: Some(reserved_for),
            } if reserved_for == own_call_id
        ) {
            return Some(true);
        }
        Some(false)
    }

    /// Resolve agents dynamically if agent registry is available.
    async fn resolve_agents(&mut self) {
        // The caller identity resolves before any registry borrow: the
        // caller device can itself be a registered agent (self-dispatch —
        // production 2026-11-15: 1003 dialed *81support and ACD handed the
        // call BACK to 1003) and every dispatch round must exclude it.
        // Transfer-in entries keep the guard off (see
        // `without_self_dispatch_guard`).
        self.resolve_caller_agent_id().await;
        if let Some(ref registry) = self.agent_registry {
            let queue_id = self.config.name.as_str();

            // Skill-group queues MUST re-resolve through the CC adapter's
            // dispatch route, never via `find_available_agents`: that helper
            // is a skill-filtered listing with NO strict-FIFO gate, NO ACD
            // policy and NO `skill_group_*` announcements. Production
            // evidence (call cdb5ab9c…, 2026-10-21 03:21): the adapter
            // resolve had just answered `acd_blocked`, yet this path dialled
            // the agent anyway — `queue_agent_offered` with NO
            // `skill_group_agent_assigned`, breaking the offered ≤ assigned
            // parity that dequeue analytics (and `assert_skill_group_parity`)
            // depend on. The adapter route emits the same event family as
            // the pre-resolve: an assignment when it dispatches, a
            // queued/no-agent announcement otherwise (the call then stays in
            // wait retention and polls like any deferred caller).
            // Plain backends (memory / test registries) declare no skill-group
            // dispatch support and keep the legacy listing below.
            if registry.supports_skill_group_dispatch()
                && let Some(skill_group) = self
                    .current_group
                    .clone()
                    .or_else(|| self.config.skill_group.clone())
            {
                let priority = crate::call::clamp_priority_u32_to_i32(self.config.priority);
                let target = format!("skill-group:{}", skill_group);
                // dial-time exclusion: never self-dispatch — the caller's own device is
                // excluded from the offer set (the caller device can itself be
                // a registered agent).
                let caller_exclusion = self
                    .caller_agent_id
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>();
                let uris = registry
                    .resolve_target_with_exclusions(
                        &target,
                        None,
                        &self.call_id,
                        priority,
                        &caller_exclusion,
                    )
                    .await;
                if !uris.is_empty() {
                    let locations: Vec<Location> = uris
                        .into_iter()
                        .map(|uri| Location {
                            aor: uri.parse().unwrap_or_default(),
                            contact_raw: Some(uri),
                            ..Default::default()
                        })
                        .collect();
                    let locations = self.enrich_locations(locations).await;
                    info!(
                        "Queue: resolved {} dynamic agents for queue '{}' (skill group {})",
                        locations.len(),
                        queue_id,
                        skill_group
                    );
                    self.dynamic_agents = Some(ResolvedAgents {
                        locations,
                        skill_group: Some(skill_group),
                    });
                }
                return;
            }

            let skills = &self.config.required_skills;

            let agents = registry.find_available_agents(skills).await;
            if !agents.is_empty() {
                let locations: Vec<Location> = agents
                    .into_iter()
                    .map(|agent| Location {
                        aor: agent.uri.parse().unwrap_or_default(),
                        contact_raw: Some(agent.uri),
                        ..Default::default()
                    })
                    .collect();
                let locations = self.enrich_locations(locations).await;

                info!(
                    "Queue: resolved {} dynamic agents for queue '{}'",
                    locations.len(),
                    queue_id
                );
                self.dynamic_agents = Some(ResolvedAgents {
                    locations,
                    skill_group: self.config.skill_group.clone(),
                });
            }
        }
    }

    /// Effective voice prompts: the escalation plan overrides the queue config.
    fn prompts(&self) -> Option<&VoicePrompts> {
        self.plan
            .voice_prompts
            .as_ref()
            .or(self.config.voice_prompts.as_ref())
    }

    /// Answer the call if not already answered and a busy prompt is configured
    /// (playing it requires a media path).
    async fn answer_if_busy_prompt(&mut self, ctrl: &mut CallController) -> anyhow::Result<()> {
        if self.busy_prompt_enabled
            && !self.answered
            && self
                .prompts()
                .and_then(|p| p.busy_prompt.as_ref())
                .is_some()
        {
            ctrl.answer().await?;
            self.answered = true;
        }
        Ok(())
    }

    fn effective_ring_timeout(&self) -> Duration {
        const DEFAULT_RING_SECS: u64 = 30;
        let desk = self
            .agent_registry
            .as_ref()
            .and_then(|registry| registry.agent_ring_timeout());
        // Timer ownership: an explicitly configured desk window (≠ the 30 s
        // default) is the operator's deliberate choice and WINS over the
        // queue-configured per-ring timeout. A queue-configured timeout wins
        // only over the desk DEFAULT — otherwise the default would silently
        // shadow every queue's `wait_timeout_secs`.
        if let Some(configured) = self.config.ring_timeout
            && desk.is_none_or(|t| t == Duration::from_secs(DEFAULT_RING_SECS))
        {
            return configured;
        }
        if !self.pending_agents.is_empty() && let Some(policy) = &self.ring_policy {
            return policy.timeout;
        }
        desk.unwrap_or(Duration::from_secs(DEFAULT_RING_SECS))
    }

    /// Arm the per-agent ring timeout (default 30s).
    fn arm_ring_timeout(&self, ctrl: &mut CallController) {
        ctrl.set_timeout("agent_ring_timeout", self.effective_ring_timeout());
    }

    /// Announce queue position.
    ///
    /// Plays `voice_prompts.position_prompt` if configured; otherwise emits a
    /// warning so operators know the announcement was requested but unconfigured.
    async fn announce_position(&self, ctrl: &mut CallController) -> anyhow::Result<()> {
        let prompts = self.prompts();

        if let Some(path) = prompts.and_then(|p| p.position_prompt.as_ref()) {
            debug!(file = %path, "Queue: playing position announcement");
            ctrl.play_audio(path.clone(), false).await?;
        } else {
            warn!(
                queue = %self.config.name,
                "Queue: announce_position is enabled but voice_prompts.position_prompt \
                 is not configured — skipping announcement"
            );
        }
        Ok(())
    }

    /// Handle agent unavailable (busy or no answer).
    /// The call re-enters the queue after an agent attempt failed (no-answer
    /// / cancel / reject) and keeps queuing in the SAME queue — next
    /// candidate or another wait-retention round. Announce the re-entry with
    /// `queue_joined{attempt: n}` so consumers that keyed on `queue_joined`
    /// see the call is queued again; the first join keeps the pre-field
    /// wire payload (no `attempt`). A skill-GROUP switch is a different
    /// contract (`queue_left` + `queue_overflow_joined`) and never lands
    /// here.
    fn emit_queue_rejoined(&mut self) {
        self.join_attempt = self.join_attempt.saturating_add(1);
        let groups = self.all_skill_groups();
        self.emit_rwi(&crate::rwi::event::QueueJoined {
            call_id: self.call_id.clone(),
            queue_id: self.config.name.clone(),
            skill_groups: if groups.is_empty() {
                None
            } else {
                Some(groups)
            },
            priority: (self.config.priority != 0).then_some(self.config.priority),
            attempt: (self.join_attempt > 1).then_some(self.join_attempt),
            agent_id: None,
        });
    }

    /// Tries next agent if available; otherwise plays fallback prompt.
    async fn handle_agent_unavailable(
        &mut self,
        ctrl: &mut CallController,
        reason: AgentUnavailableReason,
        failed_leg_id: Option<&str>,
    ) -> anyhow::Result<AppAction> {
        // Never react to agent failures after a call is already connected —
        // a late ring timeout or a stale leg-failed notification (e.g. from a
        // parallel leg cancelled by `agent_connected`) must not dial another
        // agent into the bridged call nor abandon it.
        if self.call_already_connected() {
            warn!(
                ?reason,
                state = ?self.state,
                "Queue: ignoring agent-unavailable after connect"
            );
            return Ok(AppAction::Continue);
        }
        let ringback_ended = if let Some(failed_leg_id) = failed_leg_id {
            self.ringing_agent_legs.remove(failed_leg_id)
        } else if !self.is_parallel() {
            let was_ringing = !self.ringing_agent_legs.is_empty();
            self.ringing_agent_legs.clear();
            was_ringing
        } else {
            false
        };
        if self.is_parallel() {
            if let Some(failed_leg_id) = failed_leg_id {
                let pending_before = self.pending_agents.len();
                self.pending_agents
                    .retain(|offer| offer.leg_id != failed_leg_id);
                if self.pending_agents.len() == pending_before {
                    warn!(
                        %failed_leg_id,
                        "Queue: failed parallel leg was not in the pending agent list"
                    );
                }
            } else if !self.pending_agents.is_empty() {
                self.pending_agents.pop();
            }

            if !self.pending_agents.is_empty() {
                info!(
                    remaining_agents = self.pending_agents.len(),
                    "Queue: parallel agent failed; waiting for remaining agents"
                );
                if ringback_ended && self.ringing_agent_legs.is_empty() {
                    self.start_hold_music(ctrl).await?;
                }
                return Ok(AppAction::Continue);
            }

            if self.allows_wait_retention() {
                // Skill-group queue: the resolved round is exhausted — go back
                // to wait retention (another agent may appear) instead of
                // killing the call with the busy prompt.
                info!("Queue: parallel round exhausted — returning to wait retention");
                self.release_phantom_agents(None).await;
                self.dynamic_agents = None;
                self.current_agent_idx = 0;
                self.emit_queue_rejoined();
                return self.enter_waiting_for_agent(ctrl).await;
            }

            return self
                .play_unavailable_prompt_and_then_fallback(ctrl, reason)
                .await;
        }
        // A sequential terminal ends the sole offer even when the next
        // action is wait retention rather than another immediate dial.
        self.pending_agents.clear();
        ctrl.cancel_timeout("agent_ring_timeout");
        self.current_agent_idx += 1;
        self.dial_attempts += 1;

        // Skill-group queues: a ring NO-ANSWER round-trips the call through
        // wait retention after EVERY failed agent instead of burning the rest
        // of the resolved round. The next poll offers a fresh candidate (the
        // just-failed agent is excluded via `no_answer_agents`), exactly one
        // agent rings at a time, and the webhook observes
        // `queue_joined{attempt:n}` per assignment. Explicit rejections
        // (Busy/486) now share that exclusion — the rejecting agent is also
        // recorded in `no_answer_agents` for the round and reconciled via
        // `note_agent_rejected` (break restore / cooldown), because a client
        // auto-rejecting while the server shows idle is presence drift, and
        // re-dialing it loops (see test_queue_rejected_rwi_e2e). Non-skill-
        // group queues keep the legacy dial-next behavior entirely.
        if matches!(reason, AgentUnavailableReason::NoAnswer) && self.allows_wait_retention() {
            if self.fallback_executed {
                debug!(
                    queue = %self.config.name,
                    "Queue: fallback already executed — skipping wait-retention re-entry"
                );
                return Ok(AppAction::Continue);
            }
            info!("Queue: agent no-answer — returning to wait retention for the next offer");
            self.release_phantom_agents(None).await;
            self.dynamic_agents = None;
            self.current_agent_idx = 0;
            self.emit_queue_rejoined();
            return self.enter_waiting_for_agent(ctrl).await;
        }

        if self.allows_wait_retention()
            && !self.fallback_executed
            && !self.abandoned_recorded
            && self
                .agent_registry
                .as_ref()
                .is_some_and(|registry| registry.supports_skill_group_dispatch())
        {
            // A rejection ended the assignment round. The next agent must be
            // admitted by the dispatcher, rather than taken from its old suffix.
            self.emit_queue_rejoined();
            if ringback_ended && self.ringing_agent_legs.is_empty() {
                self.start_hold_music(ctrl).await?;
            }
            return self.dial_next_agent(ctrl).await;
        }
        let agents = self.get_agents();
        if self.current_agent_idx >= agents.len() {
            if self.fallback_executed {
                debug!(
                    queue = %self.config.name,
                    "Queue: fallback already executed — skipping wait-retention re-entry"
                );
                return Ok(AppAction::Continue);
            }
            if self.allows_wait_retention() {
                // Skill-group queue: every resolved agent failed — return to
                // wait retention and poll for the next Idle agent instead of
                // falling back (the call keeps its queue position).
                info!("Queue: agent round exhausted — returning to wait retention");
                self.release_phantom_agents(None).await;
                self.dynamic_agents = None;
                self.current_agent_idx = 0;
                self.emit_queue_rejoined();
                return self.enter_waiting_for_agent(ctrl).await;
            }
            return self
                .play_unavailable_prompt_and_then_fallback(ctrl, reason)
                .await;
        }

        // More agents remain in the SAME resolve round — dial the next one
        // immediately (a 486 rejection continues the round: the next candidate
        // of the SAME resolve rings without a new skill_group announcement).
        // This is a round CONTINUATION, not a re-entry: no
        // `queue_joined{attempt}` here (it would break the queue_joined ↔
        // skill_group_call_joined parity — the round's join was announced
        // once at its first result-bearing activity).
        if ringback_ended && self.ringing_agent_legs.is_empty() {
            self.start_hold_music(ctrl).await?;
        }
        self.dial_next_agent(ctrl).await
    }

    /// Record abandoned call, then play the busy/no-answer prompt (if
    /// configured for the given reason) before fallback.
    async fn play_unavailable_prompt_and_then_fallback(
        &mut self,
        ctrl: &mut CallController,
        reason: AgentUnavailableReason,
    ) -> anyhow::Result<AppAction> {
        let queue_id = self.config.name.clone();
        let wait_secs = self.enqueued_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
        let abandon_log = match reason {
            AgentUnavailableReason::Busy => {
                "Queue: call abandoned, playing busy prompt or fallback"
            }
            AgentUnavailableReason::NoAnswer => {
                "Queue: call abandoned, playing no-answer prompt or fallback"
            }
        };

        self.abandoned_recorded = true;

        info!(
            queue = %queue_id,
            wait_secs,
            "{abandon_log}"
        );

        // Emit the terminal `queue_left{abandoned}`, then notify the
        // skill-group dispatcher — only when THIS call emitted (the
        // session-side completion may already have done both).
        if self.emit_queue_left_terminal(queue_id.clone(), "abandoned") {
            self.notify_abandoned(wait_secs).await;
        }

        let prompts = self.prompts();
        let prompt_path = match reason {
            // Skip only the announcement; queue failure handling must still run.
            AgentUnavailableReason::Busy if !self.busy_prompt_enabled => None,
            AgentUnavailableReason::Busy => prompts.and_then(|p| p.busy_prompt.as_ref()),
            AgentUnavailableReason::NoAnswer if !self.no_answer_prompt_enabled => None,
            AgentUnavailableReason::NoAnswer => prompts.and_then(|p| p.no_answer_prompt.as_ref()),
        };
        // The fallback MUST run even when the prompt cannot be played (e.g.
        // the audio file is missing in a minimal deployment): the continuation
        // lives in the media_play_finished handler, which never fires for a
        // track that failed to start — leaving the caller parked forever with
        // the fallback pending.
        let mut prompt_played = false;
        if let Some(path) = prompt_path {
            match ctrl.play_audio(path.clone(), false).await {
                Ok(token) => {
                    match reason {
                        AgentUnavailableReason::Busy => {
                            self.state = QueueState::PlayingBusyPrompt;
                            self.busy_token = Some(token);
                        }
                        AgentUnavailableReason::NoAnswer => {
                            self.state = QueueState::PlayingNoAnswerPrompt;
                            self.no_answer_token = Some(token);
                        }
                    }
                    prompt_played = true;
                }
                Err(e) => {
                    warn!(
                        queue = %queue_id,
                        path = %path,
                        error = %e,
                        "Queue: fallback prompt failed to start — executing fallback directly"
                    );
                }            }
        }
        if !prompt_played {
            return self.play_final_destination_prompt_or_fallback(ctrl).await;
        }
        Ok(AppAction::Continue)
    }

    /// Try to play the final_destination_prompt before fallback.
    /// If no prompt is configured, falls through to execute_fallback directly.
    /// A prompt that fails to start also falls through — the fallback hangup /
    /// transfer must never be lost to an unplayable file.
    async fn play_final_destination_prompt_or_fallback(
        &mut self,
        ctrl: &mut CallController,
    ) -> anyhow::Result<AppAction> {
        let final_destination_prompt = self
            .prompts()
            .and_then(|p| p.final_destination_prompt.clone());
        if let Some(path) = final_destination_prompt {
            match ctrl.play_audio(path.clone(), false).await {
                Ok(token) => {
                    info!("Queue: playing final destination prompt before fallback");
                    self.state = QueueState::PlayingFinalPrompt;
                    self.final_token = Some(token);
                    return Ok(AppAction::Continue);
                }
                Err(e) => {
                    warn!(
                        path = %path,
                        error = %e,
                        "Queue: final destination prompt failed to start — executing fallback directly"
                    );
                }
            }
        }
        self.execute_fallback(ctrl).await
    }

    /// Check and play comfort prompts between hold music loops.
    async fn maybe_play_comfort_or_ewt(&mut self, ctrl: &mut CallController) -> anyhow::Result<()> {
        // Suppress wait announcements at both queue entry and music completion.
        if !self.comfort_prompt_enabled {
            return Ok(());
        }
        let now = Instant::now();

        // 1. Comfort prompts
        let comfort_prompts = self
            .prompts()
            .map(|p| p.comfort_prompts.clone())
            .unwrap_or_default();
        if !comfort_prompts.is_empty() {
            let elapsed = self.last_comfort_played.map(|t| now.duration_since(t));
            let idx = self.comfort_index % comfort_prompts.len();
            let prompt = &comfort_prompts[idx];
            let should_play = match elapsed {
                Some(d) => d.as_secs() >= prompt.interval_secs as u64,
                None => true, // play first comfort immediately after hold loop
            };
            if should_play {
                debug!(
                    comfort_idx = idx,
                    file = %prompt.audio_file,
                    "Queue: playing comfort prompt"
                );
                self.state = QueueState::PlayingComfortPrompt;
                let token = ctrl.play_audio(prompt.audio_file.clone(), false).await?;
                self.comfort_token = Some(token);
                self.comfort_index += 1;
                self.last_comfort_played = Some(now);
                return Ok(());
            }
        }

        Ok(())
    }

    /// Dial the next agent in a sequential dialing strategy.
    async fn dial_next_agent(&mut self, ctrl: &mut CallController) -> anyhow::Result<AppAction> {
        if self.fallback_executed {
            debug!(
                queue = %self.config.name,
                "Queue: fallback already executed — skipping agent dial"
            );
            return Ok(AppAction::Continue);
        }
        let skill_group_dispatch = !self.is_parallel()
            && self.config.skill_group.is_some()
            && self
                .agent_registry
                .as_ref()
                .is_some_and(|registry| registry.supports_skill_group_dispatch());
        // Skip agents that became unavailable since this queue's target list
        // was resolved (e.g. reserved by or busy on another concurrent call)
        // so sequential fallback never INVITEs an agent already on a call.
        // Without a registry (static agent lists) keep the legacy behavior.
        if let Some(registry) = self.agent_registry.clone()
            && (!skill_group_dispatch || self.current_agent_idx == 0)
        {
            loop {
                let Some(next_uri) = self
                    .get_agents()
                    .get(self.current_agent_idx)
                    .map(|l| l.aor.to_string())
                else {
                    break;
                };
                // Never ring the caller: the next seat in the rotation may be
                // the caller's own device (the caller extension can itself be
                // a member of the skill group — production 2026-11-15
                // self-dispatch). Transfer-in entries keep the guard off.
                let next_agent_id = self.agent_id_for_uri(&next_uri).await;
                let is_the_caller = self
                    .caller_agent_id
                    .as_ref()
                    .is_some_and(|caller| next_agent_id == *caller);
                let next_uri_unavailable = is_the_caller
                    || matches!(
                        Self::agent_availability(registry.as_ref(), &next_uri, &self.call_id).await,
                        Some(false)
                    );
                if next_uri_unavailable {
                    info!(call_id = %self.call_id, agent = %next_uri, "Queue: skipping agent (no longer available)");
                    self.current_agent_idx += 1;
                    self.dial_attempts += 1;
                    if skill_group_dispatch {
                        self.record_no_answer_agent(next_agent_id);
                        break;
                    }
                } else {
                    break;
                }
            }
        }
        if skill_group_dispatch && self.current_agent_idx > 0 {
            if self.abandoned_recorded
                || matches!(
                    self.state,
                    QueueState::PlayingBusyPrompt
                        | QueueState::PlayingNoAnswerPrompt
                        | QueueState::PlayingFinalPrompt
                        | QueueState::ExecutingFallback
                        | QueueState::Done
                )
            {
                return Ok(AppAction::Continue);
            }
            let group = self
                .current_group
                .clone()
                .or_else(|| self.config.skill_group.clone())
                .expect("skill-group dispatch has a group");
            let registry = self
                .agent_registry
                .as_ref()
                .expect("skill-group dispatch has a registry")
                .clone();
            self.pending_agents.clear();
            ctrl.cancel_timeout("agent_ring_timeout");
            let uris = registry
                .resolve_target_with_exclusions(
                    &format!("skill-group:{group}"),
                    None,
                    &self.call_id,
                    crate::call::clamp_priority_u32_to_i32(self.config.priority),
                    &self.dispatch_exclusions(),
                )
                .await;
            info!(call_id = %self.call_id, skill_group = %group, excluded_agent_ids = ?self.no_answer_agents,
                    target_count = uris.len(), "Queue: re-resolved sequential retry");
            self.current_agent_idx = 0;
            if uris.is_empty() {
                // A later poll may start another rotation; synchronous failures
                // must not clear exclusions and spin through the same agents.
                self.release_phantom_agents(None).await;
                self.dynamic_agents = None;
                return self.enter_waiting_for_agent(ctrl).await;
            }
            let locations = uris
                .into_iter()
                .map(|uri| Location {
                    aor: uri.parse().unwrap_or_default(),
                    contact_raw: Some(uri),
                    ..Default::default()
                })
                .collect();
            self.dynamic_agents = Some(ResolvedAgents {
                locations: self.enrich_locations(locations).await,
                skill_group: Some(group),
            });
        }
        let agents = self.get_agents();
        if self.current_agent_idx >= agents.len() {
            warn!("Queue: no more agents to dial");
            // The session injects this kick for skill-group queues regardless
            // of the pre-resolve result, so a LATE kick can arrive in any
            // state. Only a dial round that genuinely exhausted its list may
            // proceed past this point; a kick arriving during the busy /
            // no-answer / final prompts, the fallback itself or a terminal
            // state must not replay the prompt nor double-execute the
            // fallback (`play_unavailable_prompt_and_then_fallback` re-runs it
            // — it has no `abandoned_recorded` early return).
            if self.abandoned_recorded
                || matches!(
                    self.state,
                    QueueState::PlayingBusyPrompt
                        | QueueState::PlayingNoAnswerPrompt
                        | QueueState::PlayingFinalPrompt
                        | QueueState::ExecutingFallback
                        | QueueState::Done
                )
            {
                debug!(
                    queue = %self.config.name,
                    state = ?self.state,
                    abandoned_recorded = self.abandoned_recorded,
                    "Queue: late dial kick after fallback started — ignoring"
                );
                return Ok(AppAction::Continue);
            }
            if self.allows_wait_retention() {
                self.dynamic_agents = None;
                self.current_agent_idx = 0;
                self.pending_agents.clear();
                ctrl.cancel_timeout("agent_ring_timeout");
                return self.enter_waiting_for_agent(ctrl).await;
            }
            return self
                .play_unavailable_prompt_and_then_fallback(ctrl, AgentUnavailableReason::Busy)
                .await;
        }
        // Dial by addr-spec (RFC 3261 Request-URI). `contact_raw` is the raw
        // Contact header value (a `contact-addr` with `<...>` and contact-params)
        // and is not valid as a dial target; `aor` is the registered URI.
        let uri = agents[self.current_agent_idx].aor.to_string();
        // Mark "dispatching" in the shared queue: claimed rows stop counting
        // as waiters, so later calls can take OTHER idle agents (no
        // head-of-line blocking). Idempotent across the dial episode; an
        // exhausted round releases the claim when it re-enters wait retention.
        if let Some(ref registry) = self.agent_registry {
            registry.fifo_begin_dispatch(&self.call_id).await;
        }
        let leg_headers = self.leg_headers_for(&uri).await;
        info!(
            "Queue: dialing next agent {} (idx={})",
            uri, self.current_agent_idx
        );
        let attempt_agent_id = self.agent_id_for_uri(&uri).await;
        self.record_attempted_agent(attempt_agent_id.clone());
        // In sequential mode only one agent rings at a time; clear stale
        // entries so the ring-timeout handler sees the correct agent.
        if !self.is_parallel() {
            self.pending_agents.clear();
        }
        let skill_group = self.current_dial_skill_group();
        let attempt = self
            .pin_agent_for_dial(ctrl, &attempt_agent_id, &uri, skill_group.as_deref())
            .await;
        match ctrl
            .originate_call_with_headers(&uri, Some(self.call_id.clone()), leg_headers, Some(crate::call::domain::LegPurpose::Agent))
            .await
        {
            Ok(call_id) => {
                self.pending_agents.push(PendingAgentOffer {
                    uri,
                    leg_id: call_id,
                    agent_id: attempt_agent_id,
                    skill_group,
                    attempt,
                });
            }
            Err(e) => {
                warn!(call_id = %self.call_id, agent = %uri, error = %e, "Queue: failed to dial agent");
                // The resolve-time reservation (Idle → Ringing) is still held:
                // the INVITE never went out, so the agent must be released
                // immediately or it stays Ringing forever.
                if let Some(ref registry) = self.agent_registry
                    && if self.targeted_recovery {
                        registry.release_unanswered_reservation(&attempt_agent_id, &self.call_id).await
                    } else {
                        registry.release_call(&attempt_agent_id, &self.call_id).await
                    }
                {
                    info!(call_id = %self.call_id, agent = %uri, "Queue: released reservation after originate failure");
                }
                // Advance to the next agent instead of falling back immediately.
                self.current_agent_idx += 1;
                self.dial_attempts += 1;
                if skill_group_dispatch {
                    self.record_no_answer_agent(attempt_agent_id);
                    return Box::pin(self.dial_next_agent(ctrl)).await;
                }
                if self.current_agent_idx >= self.get_agents().len() {
                    return self
                        .play_unavailable_prompt_and_then_fallback(
                            ctrl,
                            AgentUnavailableReason::Busy,
                        )
                        .await;
                }
                return Box::pin(self.dial_next_agent(ctrl)).await;
            }
        }
        self.arm_ring_timeout(ctrl);
        self.state = QueueState::DialingAgents {
            attempt: self.dial_attempts,
        };
        self.maybe_start_transfer_prompt(ctrl).await?;
        Ok(AppAction::Continue)
    }

    /// Compute the delay until the next `escalation_check` wake-up.
    ///
    /// Targets the earliest step whose threshold has not been reached yet
    /// (and whose group has not already been escalated), clamped to
    /// `[1s, 10s]` so short thresholds fire promptly while long thresholds
    /// degrade to the historical 10s polling cadence. Returns `None` when
    /// every step has already triggered — the timer then stops re-arming.
    pub(crate) fn next_escalation_check_delay(&self) -> Option<Duration> {
        let wait = self.stage_wait().as_secs();
        let next = self
            .config
            .escalation_timeline
            .iter()
            .filter(|s| !self.escalated_groups.contains(&s.add_skill_group))
            .map(|s| s.threshold_secs)
            .min()?;
        let remaining = next.saturating_sub(wait);
        Some(Duration::from_secs(remaining.clamp(1, 10)))
    }

    /// Seconds the CURRENT escalation stage has been running.
    ///
    /// Sequential mode measures per-stage dwell (`stage_started_at`, reset at
    /// every overflow switch) so each `threshold_secs` means "stay N seconds
    /// in the current queue". Replace/Cumulative keep the legacy
    /// entry-relative timeline — their thresholds remain "seconds since
    /// enqueue", which is what existing configurations expect.
    fn stage_wait(&self) -> Duration {
        let started = match self.config.escalation_mode {
            EscalationMode::Sequential => self.stage_started_at.or(self.enqueued_at),
            _ => self.enqueued_at,
        };
        started.map_or(Duration::ZERO, |t| t.elapsed())
    }

    /// Check escalation timeline and add/switch skill groups.
    ///
    /// Every mode that joins a new overflow group announces it: `UpdateQueueMeta`
    /// moves the session's reported skill group to the newly joined one
    /// ("排了哪个队列就设置哪个") and `queue_overflow_joined` tells external
    /// systems the call queued into the overflow group. Dial behavior differs:
    /// - Cumulative: dial the new group's agents ALONGSIDE existing legs; the
    ///   call remains queued in the primary group too.
    /// - Replace: cancel existing legs, dial the new group only.
    /// - Sequential: LEAVE the current group first (`queue_left{overflow}` +
    ///   dispatcher group-switch accounting), then re-queue into the new one —
    ///   one stage at a time, per-stage dwell measured from the switch.
    async fn check_escalation(&mut self, ctrl: &mut CallController) -> anyhow::Result<()> {
        // A comfort prompt is also a waiting state, but must not replace a live offer.
        if self.config.escalation_timeline.is_empty() || !self.pending_agents.is_empty() {
            return Ok(());
        }
        // Only escalate while actually parked in the queue's waiting states.
        // After max_wait/abandon the call is owned by the fallback path (or
        // gone entirely) — originating escalation legs there produces ghost
        // rings nobody collects.
        //
        // `DialingAgents` and `PlayingTransferPrompt { connected_agent: None
        // }` are deliberately NOT in the list: an in-flight agent offer (leg
        // dialing/ringing, prompt playing before the answer) must run to its
        // terminal first — escalating then would either cancel a ringing leg
        // mid-ring (sequential / replace re-assign) or pile more legs onto a
        // call that already has an agent's phone ringing (cumulative). Ring
        // terminal (no-answer / reject / timeout) returns the call to a
        // waiting state, and the next re-armed check fires the pending step
        // immediately.
        if !matches!(
            self.state,
            QueueState::WaitingForAgent
                | QueueState::PlayingHold { .. }
                | QueueState::PlayingComfortPrompt
        ) {
            debug!(state = ?self.state, "Queue: escalation check skipped — not waiting");
            return Ok(());
        }
        let stage_wait = self.stage_wait();
        let wait_secs = stage_wait.as_secs();

        for step in self.config.escalation_timeline.clone() {
            if wait_secs >= step.threshold_secs
                && !self.escalated_groups.contains(&step.add_skill_group)
            {
                info!(
                    call_id = %self.call_id,
                    queue = %self.config.name,
                    wait_secs,
                    threshold = step.threshold_secs,
                    skill_group = %step.add_skill_group,
                    mode = ?self.config.escalation_mode,
                    "Queue: escalation triggered"
                );

                // ── Sequential: leave the CURRENT group before joining the new one.
                if matches!(self.config.escalation_mode, EscalationMode::Sequential) {
                    let from_group = self.skill_queue_id().to_string();
                    if from_group != step.add_skill_group {
                        // Dispatcher: paired waiting-depth accounting
                        // (dequeue `from`, enqueue the new stage). Runs
                        // BEFORE queue_left so the row move lands first.
                        self.notify_group_switch(&from_group, &step.add_skill_group)
                            .await;
                        // RWI: the call left the queue/stage it was queued in.
                        // skill_groups lists everything queued SO FAR (up to
                        // and including the stage being left).
                        let groups = self.all_skill_groups();
                        self.emit_rwi(&crate::rwi::event::QueueLeft {
                            call_id: self.call_id.clone(),
                            queue_id: self.config.name.clone(),
                            reason: Some("overflow".to_string()),
                            skill_groups: if groups.is_empty() {
                                None
                            } else {
                                Some(groups)
                            },
                        });
                    }
                }

                // ── Common: the call has now joined another skill group.
                ctrl.update_queue_meta(None, None, Some(step.add_skill_group.clone()));
                self.emit_rwi(&crate::rwi::event::QueueOverflowJoined {
                    call_id: self.call_id.clone(),
                    queue_id: self.config.name.clone(),
                    skill_group: step.add_skill_group.clone(),
                    // The tap re-registers the shared-queue row on this event
                    // (MoveOverflow = delete + insert) — carry the priority or
                    // the call would silently drop back to the default tier.
                    priority: (self.config.priority != 0).then_some(self.config.priority),
                });

                // CDR trace: the stage wait crossed an escalation threshold
                // and the call joined another skill group — the CDR timeline
                // shows overflow stages too, not just the RWI stream.
                ctrl.record_trace(self.overflow_trace_event(
                    &step.add_skill_group,
                    &self.config.escalation_mode,
                    step.threshold_secs,
                    stage_wait,
                ));

                if let Some(ref registry) = self.agent_registry {
                    let (agent_uris, offer_group) = match self.config.skill_group.as_deref() {
                        Some(sg) => {
                            // Skill-group queue: resolve the primary group and
                            // the escalation target as ONE candidate set so the
                            // addon can order the union fairly (round-robin)
                            // when the step is marked fair. Replace / Sequential
                            // modes exclude the primary group entirely (the
                            // call no longer waits on the previous stage).
                            let primary = format!("skill-group:{}", sg);
                            let include_primary =
                                matches!(self.config.escalation_mode, EscalationMode::Cumulative);
                            registry
                                .resolve_escalation_targets_with_group(
                                    &primary,
                                    &[step.add_skill_group.clone()],
                                    &self.call_id,
                                    step.fair,
                                    include_primary,
                                    &self.dispatch_exclusions(),
                                )
                                .await
                        }
                        None => {
                            let skill_uri = format!("skill-group:{}", step.add_skill_group);
                            (
                                registry.resolve_target(&skill_uri).await,
                                Some(step.add_skill_group.clone()),
                            )
                        }
                    };
                    // The union may include agents already being dialed for the
                    // primary group — never dial a duplicate leg. Sequential
                    // modes never overlap (the previous stage's legs are
                    // cancelled below first), the filter is harmless there.
                    let agent_uris: Vec<String> = agent_uris
                        .into_iter()
                        .filter(|uri| {
                            !self
                                .pending_agents
                                .iter()
                                .any(|offer| &offer.uri == uri)
                        })
                        .collect();

                    // ── Single-call invariant (单呼) ──────────────────────────
                    // A queued call has at most ONE in-flight agent leg. The
                    // resolve atomically reserved exactly one agent and put
                    // it at the head of the union — dial THAT one only. The
                    // rest of the union stays a re-resolvable pool: after the
                    // offer's ring terminal the wait-retention poll (which
                    // covers primary + already-triggered overflow groups)
                    // offers the next candidate one at a time. The old
                    // ring-all widening (dial the whole union = 群振) is
                    // retired — cumulative widening means the CANDIDATE POOL
                    // widens, never "more legs ring simultaneously".
                    let dial_head: &[String] = &agent_uris[..agent_uris.len().min(1)];

                    match self.config.escalation_mode {
                        EscalationMode::Cumulative => {
                            // Pool widened: dial the reserved head alongside
                            // existing legs (there may be none pending).
                            self.dial_agents(
                                ctrl,
                                dial_head,
                                offer_group.as_deref(),
                                "Queue: cumulative escalation - added agent",
                                "Queue: cumulative escalation - failed to add agent",
                            )
                            .await;
                        }
                        EscalationMode::Replace => {
                            // Cancel existing legs and dial the new stage's head.
                            Self::cancel_pending_legs(self, ctrl).await;
                            self.dial_agents(
                                ctrl,
                                dial_head,
                                offer_group.as_deref(),
                                "Queue: replace escalation - dialed agent",
                                "Queue: replace escalation - failed to dial agent",
                            )
                            .await;
                        }
                        EscalationMode::Sequential => {
                            // Stage switch: drop the previous stage's legs,
                            // dial ONLY the new stage's head candidate, then
                            // move the stage timer. When the new group
                            // resolves to zero candidates the switch still
                            // counts (the call IS queued there) — wait
                            // retention keeps polling the new group and the
                            // next escalation check advances the chain.
                            Self::cancel_pending_legs(self, ctrl).await;
                            self.dial_agents(
                                ctrl,
                                dial_head,
                                offer_group.as_deref(),
                                "Queue: sequential overflow - dialed agent",
                                "Queue: sequential overflow - failed to dial agent",
                            )
                            .await;
                        }
                    }
                }

                if !matches!(self.config.escalation_mode, EscalationMode::Cumulative) {
                    self.current_group = Some(step.add_skill_group.clone());
                }
                if matches!(self.config.escalation_mode, EscalationMode::Sequential) {
                    self.stage_started_at = Some(Instant::now());
                }

                self.escalated_groups.push(step.add_skill_group.clone());
                break; // Only trigger one escalation step per check
            }
        }

        Ok(())
    }

    /// Cancel every in-flight agent leg (Replace / Sequential stage switch).
    async fn cancel_pending_legs(&mut self, ctrl: &mut CallController) {
        if !self.pending_agents.is_empty() {
            let old_legs: Vec<String> = self
                .pending_agents
                .iter()
                .map(|offer| offer.leg_id.clone())
                .collect();
            ctrl.remove_legs(&old_legs, "stage_switch");
            self.pending_agents.clear();
        }
        if !self.ringing_agent_legs.is_empty() {
            self.ringing_agent_legs.clear();
            if let Err(error) = self.start_hold_music(ctrl).await {
                warn!(error = %error, "Queue: failed to restore hold music after cancelling agent legs");
            }
        }
        // The ring timeout armed for the OLD group's dial must die with the
        // legs — a stale fire after the group switch drains the NEW group's
        // freshly dialed legs as bogus no-answers.
        ctrl.cancel_timeout("agent_ring_timeout");
        // Also reset dynamic agents for the new skill group
        self.dynamic_agents = None;
        self.current_agent_idx = 0;
        self.dial_attempts = 0;
    }

    fn track_matches(token: Option<&PlaybackToken>, track_id: &str) -> bool {
        token.is_none_or(|t| t.track_id == track_id)
    }

    /// Consume `token` if it matches `track_id` (a stale completion is logged
    /// and left untouched). Returns true when the token was consumed.
    fn take_if_matching(token: &mut Option<PlaybackToken>, track_id: &str, label: &str) -> bool {
        if !Self::track_matches(token.as_ref(), track_id) {
            debug!(track_id = %track_id, "Queue: ignoring stale audio completion ({label})");
            return false;
        }
        *token = None;
        true
    }

    /// Originate calls to every agent in `uris`, pushing successful legs onto
    /// `pending_agents`; originate failures are logged and skipped.
    async fn dial_agents(
        &mut self,
        ctrl: &mut CallController,
        uris: &[String],
        skill_group: Option<&str>,
        success_log: &str,
        failure_log: &str,
    ) {
        let mut originated = false;
        for uri in uris {
            let agent_id = self.agent_id_for_uri(uri).await;
            self.record_attempted_agent(agent_id.clone());
            let attempt = self.pin_agent_for_dial(ctrl, &agent_id, uri, skill_group).await;
            let leg_headers = self.leg_headers_for(uri).await;
            match ctrl
                .originate_call_with_headers(uri, Some(self.call_id.clone()), leg_headers, Some(crate::call::domain::LegPurpose::Agent))
                .await
            {
                Ok(call_id) => {
                    info!(agent = %uri, call_id = %call_id, "{success_log}");
                    self.pending_agents.push(PendingAgentOffer {
                        uri: uri.clone(),
                        leg_id: call_id,
                        agent_id,
                        skill_group: skill_group.map(str::to_owned),
                        attempt,
                    });
                    originated = true;
                }
                Err(e) => {
                    warn!(agent = %uri, error = %e, "{failure_log}");
                }
            }
        }
        // Legs that neither answer nor reject must not hang until max_wait:
        // arm the ring timeout for this dial batch too (escalation-originated
        // legs previously had none at all).
        if originated {
            self.state = QueueState::DialingAgents { attempt: self.dial_attempts };
            ctrl.cancel_timeout("queue_retry");
            self.arm_ring_timeout(ctrl);
        }
    }

    /// Play the transfer prompt on the first originate of this queue entry:
    /// the caller hears it while the agent is being dialed, before any
    /// connection. Caller-only; replaces the hold music.
    async fn maybe_start_transfer_prompt(
        &mut self,
        ctrl: &mut CallController,
    ) -> anyhow::Result<()> {
        // Apply the global policy before resolving queue or escalation prompts.
        if !self.transfer_prompt_enabled || self.transfer_prompt_played {
            return Ok(());
        }
        let prompts = self.prompts();
        let Some(path) = prompts.and_then(|p| p.transfer_prompt.clone()) else {
            return Ok(());
        };
        self.transfer_prompt_played = true;

        // Playing the prompt replaces hold music on the caller peer.
        self.hold_playback = None;
        info!(
            queue = %self.config.name,
            file = %path,
            "Queue: playing transfer prompt before connecting agent"
        );
        let token = ctrl.play_audio_caller_only(path, false).await?;
        self.transfer_token = Some(token);
        self.state = QueueState::PlayingTransferPrompt {
            connected_agent: None,
        };
        Ok(())
    }

    /// Display name of the answering agent (registry lookup by URI, falling
    /// back to the URI user part).
    async fn resolve_agent_display_name(&self, agent_uri: &str) -> String {
        let user_part = extract_sip_username(agent_uri).unwrap_or_else(|| agent_uri.to_string());
        let Some(ref registry) = self.agent_registry else {
            return user_part;
        };
        let agents = registry.list_agents().await;
        agents
            .iter()
            .find(|a| a.uri == agent_uri)
            .or_else(|| {
                agents
                    .iter()
                    .find(|a| extract_sip_username(&a.uri).as_deref() == Some(user_part.as_str()))
            })
            .map(|a| {
                if a.display_name.is_empty() {
                    user_part.clone()
                } else {
                    a.display_name.clone()
                }
            })
            .unwrap_or(user_part)
    }

    /// Post-connect flow: play the caller-only service prompt when configured,
    /// otherwise exit. The app exits once the prompt finishes.
    async fn play_service_prompt_or_exit(
        &mut self,
        ctrl: &mut CallController,
        agent_uri: String,
    ) -> anyhow::Result<AppAction> {
        if !self.answered {
            ctrl.answer().await?;
            self.answered = true;
        }

        let prompts = self.prompts();
        let Some(template) = prompts.and_then(|p| p.service_prompt.clone()) else {
            self.state = QueueState::Connected {
                agent_uri: agent_uri.clone(),
            };
            let queue_id = self.config.name.clone();
            let wait_secs = self.enqueued_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
            info!(
                queue = %queue_id,
                agent = %agent_uri,
                wait_secs,
                "Queue: call connected to agent (exiting app, bridge is established by SipSession)"
            );
            return Ok(AppAction::Exit);
        };

        let agent_name = self.resolve_agent_display_name(&agent_uri).await;
        // Template = local audio path or http(s) URL; the agent name is
        // percent-encoded inside URLs.
        let is_url = template.starts_with("http://") || template.starts_with("https://");
        let replacement = if is_url {
            urlencoding::encode(&agent_name).into_owned()
        } else {
            agent_name.clone()
        };
        let path = template.replace("{agent}", &replacement);

        info!(
            queue = %self.config.name,
            agent = %agent_uri,
            agent_name = %agent_name,
            file = %path,
            "Queue: playing caller-only service prompt after connect"
        );
        let token = ctrl.play_audio_caller_only(path, false).await?;
        self.service_token = Some(token);
        self.state = QueueState::PlayingServicePrompt { agent_uri };
        Ok(AppAction::Continue)
    }
}

#[async_trait]
impl CallApp for QueueApp {
    async fn on_queue_diagnostic(
        &mut self,
        request: &QueueDiagnosticRequest,
        ctrl: &mut CallController,
    ) -> anyhow::Result<AppAction> {
        self.diagnose_dispatch(request, ctrl).await
    }

    fn app_type(&self) -> CallAppType {
        CallAppType::Queue
    }

    fn name(&self) -> &str {
        self.plan.label.as_deref().unwrap_or("queue")
    }

    async fn on_enter(
        &mut self,
        ctrl: &mut CallController,
        ctx: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        let queue_id = self.config.name.clone();
        info!(call_id = %self.call_id, queue = %queue_id, "Queue: entering queue application");
        self.trace_enqueued_at.get_or_insert_with(Instant::now);
        self.caller = ctx.call_info.caller.clone();
        // The caller's extension may itself be a registered agent (a helpdesk
        // line staffed by the same people who call it). Resolve the identity
        // once so every dispatch round can exclude the caller's own device.
        // Transfer-in entries keep the guard off (the caller ANI is the
        // transferrer — see `without_self_dispatch_guard`).
        self.caller_agent_id = None;
        self.resolve_caller_agent_id().await;
        self.state = QueueState::Answering;
        self.enqueued_at = Some(Instant::now());
        self.transfer_prompt_enabled = ctx.config.proxy.queue_transfer_prompt_enabled;
        self.comfort_prompt_enabled = ctx.config.proxy.queue_comfort_prompt_enabled;
        self.busy_prompt_enabled = ctx.config.proxy.queue_busy_prompt_enabled;
        self.agent_ringback_enabled = ctx.config.proxy.queue_agent_ringback_enabled;
        self.no_answer_prompt_enabled = ctx.config.proxy.queue_no_answer_prompt_enabled;

        // Capture the RWI gateway so that `on_exit` (which has no context) can
        // still emit abandon events later in the lifecycle.
        // Fill from the context only when the constructor did not hand one
        // over: an unconditional overwrite would clobber the construction-
        // time gateway whenever the context carries none.
        if self.rwi_gateway.is_none() {
            self.rwi_gateway = ctx.rwi_gateway.clone();
        }
        if self.session_vars.is_none() {
            self.session_vars = Some(ctx.session_vars.clone());
        }

        // Arm the escalation timer when a timeline is configured. The first
        // check is scheduled shortly before the earliest untriggered
        // threshold (clamped to [1s, 10s]); re-arming happens in
        // `on_timeout("escalation_check")`.
        if !self.config.escalation_timeline.is_empty() {
            if let Some(delay) = self.next_escalation_check_delay() {
                ctrl.set_timeout("escalation_check", delay);
            }
        }

        // Notify external systems that the call entered the queue. Skipped
        // when `SipSession::start_queue_app` already broadcast `queue_joined`
        // before agent resolution (strict "joined first" ordering); the app
        // only emits it here when it was started without that preparation.
        if !self.joined_emitted_externally {
            let groups = self.all_skill_groups();
            self.emit_rwi(&crate::rwi::event::QueueJoined {
                call_id: self.call_id.clone(),
                queue_id: queue_id.clone(),
                skill_groups: if groups.is_empty() {
                    None
                } else {
                    Some(groups)
                },
                // Absent == 0 so default-priority flows keep the exact same
                // wire payload as before the field existed.
                priority: (self.config.priority != 0).then_some(self.config.priority),
                // First join of this entry — re-joins after an agent miss
                // carry attempt >= 2 (see `emit_queue_rejoined`).
                attempt: None,
                agent_id: None,
            });
        }

        // Resolve agents dynamically if skill routing is enabled and the plan
        // carries no resolved list yet. A skill-group target is resolved (and
        // its primary agent reserved) *before* the queue app starts, and the
        // ordered result is written into `plan.dial_strategy`. Re-resolving
        // here via `find_available_agents` would drop the reserved agent (it
        // is no longer `Idle`) and break the deterministic dial order.
        if self.config.skill_routing_enabled && self.get_agents().is_empty() {
            self.resolve_agents().await;
        }

        // ADOPT pre-app reservations: the skill-group resolve above reserved
        // the primary agent (Ringing{our call_id}) before this app started.
        // Until the first dial records it in `attempted_agents`, an early
        // caller abandon would find the release sweep empty and strand the
        // agent in Ringing until the DB stale sweep. `on_exit` re-runs the
        // sweep for the cancel-before-`on_enter` shape.
        self.adopt_pre_app_reservations().await;

        // Check if we have agents configured
        let agents = self.get_agents();
        if agents.is_empty() {
            if self.allows_wait_retention() {
                return self.enter_waiting_for_agent(ctrl).await;
            }
            ctrl.report_call_error(
                "queue",
                &crate::proxy::proxy_call::error_catalog::QUEUE_NO_AGENTS,
                Some(serde_json::json!({ "queue": self.config.name })),
            );
            // Answer first if we need to play a busy prompt (needs media path)
            self.answer_if_busy_prompt(ctrl).await?;
            return self
                .play_unavailable_prompt_and_then_fallback(ctrl, AgentUnavailableReason::Busy)
                .await;
        }

        // Answer immediately if configured
        if self.plan.accept_immediately {
            info!("Queue: answering call immediately");
            ctrl.answer().await?;
            self.answered = true;
        }

        // Start hold music if configured
        self.start_hold_music(ctrl).await?;

        // Announce position if enabled
        if self.config.announce_position {
            self.announce_position(ctrl).await?;
        }

        // Skill-group queues always arm max wait (covers dial + wait retention).
        if self.allows_wait_retention() {
            self.arm_max_wait_timeout(ctrl);
        }

        // Start dialing agents if autonomous routing is enabled
        if self.config.autonomous_routing
            && let Some(ref registry) = self.agent_registry
        {
            let skills = &self.config.required_skills;
            let strategy = self.config.routing_strategy;

            if let Some(agent) = registry
                .select_agent_with_exclusions(
                    skills,
                    strategy,
                    None,
                    &self.call_id,
                    crate::call::clamp_priority_u32_to_i32(self.config.priority),
                    &self.dispatch_exclusions(),
                )
                .await
            {
                info!(agent_id = %agent.agent_id, uri = %agent.uri, "Queue: auto-selecting agent");

                // Update agent presence to ringing
                let _ = registry
                    .update_presence(
                        &agent.agent_id,
                        PresenceState::Ringing {
                            call_id: Some(self.call_id.clone()),
                        },
                    )
                    .await;

                // Originate call to agent
                let skill_group = self.config.skill_group.clone();
                let attempt = self
                    .pin_agent_for_dial(ctrl, &agent.agent_id, &agent.uri, skill_group.as_deref())
                    .await;
                let leg_headers = self.leg_headers_for(&agent.uri).await;
                let call_id = ctrl
                    .originate_call_with_headers(&agent.uri, Some(self.call_id.clone()), leg_headers, Some(crate::call::domain::LegPurpose::Agent))
                    .await?;

                self.record_attempted_agent(agent.agent_id.clone());
                self.pending_agents.push(PendingAgentOffer {
                    uri: agent.uri.clone(),
                    leg_id: call_id.clone(),
                    agent_id: agent.agent_id.clone(),
                    skill_group,
                    attempt,
                });

                self.maybe_start_transfer_prompt(ctrl).await?;

                // Notify external systems
                ctrl.notify_event(
                    "queue.agent_ringing",
                    serde_json::json!({
                        "call_id": self.call_id,
                        "agent_id": agent.agent_id,
                        "agent_uri": agent.uri,
                        "queue_id": queue_id,
                    }),
                )
                .await?;

                // Emit RWI queue lifecycle event: an agent is being offered.
                self.emit_rwi(&crate::rwi::event::QueueAgentOffered {
                    call_id: self.call_id.clone(),
                    queue_id: queue_id.clone(),
                    agent_id: agent.agent_id.clone(),
                    leg_id: Some(call_id.clone()),
                    leg_role: None,
                });

                self.state = QueueState::DialingAgents { attempt: 1 };
                self.dial_attempts = 1;

                // Set timeout for agent answer
                self.arm_ring_timeout(ctrl);

                return Ok(AppAction::Continue);
            } else if self.allows_wait_retention() {
                warn!("Queue: no available agents for skill routing — wait retention");
                return self.enter_waiting_for_agent(ctrl).await;
            } else {
                ctrl.report_call_error(
                    "queue",
                    &crate::proxy::proxy_call::error_catalog::QUEUE_NO_AGENTS_SKILL,
                    Some(serde_json::json!({
                        "queue": self.config.name,
                        "skills": self.config.required_skills,
                    })),
                );
                // Answer first if we need to play a busy prompt (needs media path)
                self.answer_if_busy_prompt(ctrl).await?;
                return self
                    .play_unavailable_prompt_and_then_fallback(ctrl, AgentUnavailableReason::Busy)
                    .await;
            }
        }

        // Parallel mode: originate calls to ALL static agents concurrently.
        // When the first agent answers via agent_connected event, the rest
        // are cancelled via remove_legs.
        if self.is_parallel() {
            let mut agents: Vec<&Location> = self.get_agents();
            // Filter out agents that are no longer available (reserved by or
            // busy on another concurrent call) when a registry is attached.
            if let Some(ref registry) = self.agent_registry {
                let mut filtered = Vec::with_capacity(agents.len());
                for agent in agents {
                    let uri = agent.aor.to_string();
                    // dial-time exclusion: never self-dispatch — the caller's
                    // own device is excluded from the parallel sweep (the
                    // caller device can itself be a registered agent).
                    if let Some(caller) = self.caller_agent_id.as_ref()
                        && self.agent_id_for_uri(&uri).await == *caller
                    {
                        info!(call_id = %self.call_id, agent = %uri,
                            "Queue: parallel dial excludes caller agent");
                        continue;
                    }
                    if matches!(
                        Self::agent_availability(registry.as_ref(), &uri, &self.call_id).await,
                        Some(false)
                    ) {
                        info!(agent = %uri, "Queue: parallel dial skips unavailable agent");
                        continue;
                    }
                    filtered.push(agent);
                }
                agents = filtered;
            }
            if agents.is_empty() {
                if self.allows_wait_retention() {
                    warn!("Queue: no available parallel agents — wait retention");
                    return self.enter_waiting_for_agent(ctrl).await;
                }
                ctrl.report_call_error(
                    "queue",
                    &crate::proxy::proxy_call::error_catalog::QUEUE_NO_AGENTS,
                    Some(serde_json::json!({
                        "queue": self.config.name,
                        "mode": "parallel",
                    })),
                );
                self.answer_if_busy_prompt(ctrl).await?;
                return self
                    .play_unavailable_prompt_and_then_fallback(ctrl, AgentUnavailableReason::Busy)
                    .await;
            }
            if !agents.is_empty() {
                info!(
                    "Queue: originating {} parallel calls to static agents",
                    agents.len()
                );
                let parallel_uris: Vec<String> =
                    agents.iter().map(|a| a.aor.to_string()).collect();
                drop(agents);
                let skill_group = self.current_dial_skill_group();
                let mut pending = Vec::with_capacity(parallel_uris.len());
                for (idx, uri) in parallel_uris.into_iter().enumerate() {
                    let leg_headers = self.leg_headers_for(&uri).await;
                    let attempt_agent_id = self.agent_id_for_uri(&uri).await;
                    self.record_attempted_agent(attempt_agent_id.clone());
                    let attempt = self
                        .pin_agent_for_dial(ctrl, &attempt_agent_id, &uri, skill_group.as_deref())
                        .await;
                    match ctrl
                        .originate_call_with_headers(&uri, Some(self.call_id.clone()), leg_headers, Some(crate::call::domain::LegPurpose::Agent))
                        .await
                    {
                        Ok(call_id) => {
                            info!(
                                index = idx,
                                call_id = %call_id,
                                "Queue: parallel originate to agent"
                            );
                            pending.push(PendingAgentOffer {
                                uri,
                                leg_id: call_id,
                                agent_id: attempt_agent_id,
                                skill_group: skill_group.clone(),
                                attempt,
                            });
                        }
                        Err(e) => {
                            warn!(
                                index = idx,
                                error = %e,
                                "Queue: failed to originate parallel call"
                            );
                        }
                    }
                }
                self.pending_agents = pending;

                self.state = QueueState::DialingAgents { attempt: 1 };
                self.dial_attempts = 1;

                self.arm_ring_timeout(ctrl);

                self.maybe_start_transfer_prompt(ctrl).await?;

                return Ok(AppAction::Continue);
            }
        }

        // Sequential mode: transition to DialingAgents state.
        // The production execute_flow will inject a "dial_next_agent" event
        // to kick off dialing. In tests, the test sends custom events manually.
        self.state = QueueState::DialingAgents { attempt: 1 };
        self.dial_attempts = 1;

        Ok(AppAction::Continue)
    }

    async fn on_dtmf(
        &mut self,
        _digit: String,
        _ctrl: &mut CallController,
        _ctx: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        // DTMF during queue hold is ignored (callback feature removed).
        Ok(AppAction::Continue)
    }

    async fn on_audio_complete(
        &mut self,
        track_id: String,
        ctrl: &mut CallController,
        _ctx: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        debug!(track_id = %track_id, "Queue: audio playback completed");

        match &self.state {
            QueueState::WaitingForAgent
            | QueueState::PlayingHold { .. }
            | QueueState::DialingAgents { .. } => {
                if !Self::track_matches(self.hold_playback.as_ref(), &track_id) {
                    debug!(track_id = %track_id, "Queue: ignoring stale audio completion (hold)");
                    return Ok(AppAction::Continue);
                }
                // Hold music loop completed or starting — check comfort/EWT scheduling
                self.maybe_play_comfort_or_ewt(ctrl).await?;
                if matches!(self.state, QueueState::PlayingComfortPrompt) {
                    return Ok(AppAction::Continue);
                }
                if matches!(self.state, QueueState::WaitingForAgent) {
                    self.state = QueueState::WaitingForAgent;
                }
                self.start_hold_music(ctrl).await?;
            }
            QueueState::PlayingTransferPrompt { connected_agent } => {
                if !Self::take_if_matching(&mut self.transfer_token, &track_id, "transfer prompt") {
                    return Ok(AppAction::Continue);
                }
                match connected_agent {
                    // The prompt finished while the agent is still ringing —
                    // resume hold music and keep waiting for the answer.
                    None => {
                        info!(
                            "Queue: transfer prompt completed before agent answered, resuming hold music"
                        );
                        self.state = QueueState::DialingAgents {
                            attempt: self.dial_attempts,
                        };
                        self.start_hold_music(ctrl).await?;
                    }
                    // The agent answered while the prompt was playing and the
                    // connection flow already ran; this late natural completion
                    // only needs to advance past the prompt state.
                    Some(agent_uri) => {
                        let agent_uri = agent_uri.clone();
                        return self.play_service_prompt_or_exit(ctrl, agent_uri).await;
                    }
                }
            }
            QueueState::PlayingServicePrompt { agent_uri } => {
                if !Self::take_if_matching(&mut self.service_token, &track_id, "service prompt") {
                    return Ok(AppAction::Continue);
                }
                let agent_uri = agent_uri.clone();
                self.state = QueueState::Connected {
                    agent_uri: agent_uri.clone(),
                };
                let queue_id = self.config.name.clone();
                let wait_secs = self.enqueued_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
                info!(
                    queue = %queue_id,
                    agent = %agent_uri,
                    wait_secs,
                    "Queue: service prompt finished, call in progress"
                );
                return Ok(AppAction::Exit);
            }
            QueueState::PlayingBusyPrompt => {
                if !Self::take_if_matching(&mut self.busy_token, &track_id, "busy prompt") {
                    return Ok(AppAction::Continue);
                }
                return self.play_final_destination_prompt_or_fallback(ctrl).await;
            }
            QueueState::PlayingNoAnswerPrompt => {
                if !Self::take_if_matching(&mut self.no_answer_token, &track_id, "no-answer prompt")
                {
                    return Ok(AppAction::Continue);
                }
                return self.play_final_destination_prompt_or_fallback(ctrl).await;
            }
            QueueState::PlayingComfortPrompt => {
                if !Self::take_if_matching(&mut self.comfort_token, &track_id, "comfort prompt") {
                    return Ok(AppAction::Continue);
                }
                // Return to wait retention or dialing hold music.
                if self.allows_wait_retention()
                    && self.pending_agents.is_empty()
                    && self.get_agents().is_empty()
                {
                    self.state = QueueState::WaitingForAgent;
                }
                self.start_hold_music(ctrl).await?;
            }
            QueueState::PlayingFinalPrompt => {
                if !Self::take_if_matching(&mut self.final_token, &track_id, "final prompt") {
                    return Ok(AppAction::Continue);
                }
                return self.execute_fallback(ctrl).await;
            }
            _ => {}
        }

        Ok(AppAction::Continue)
    }

    async fn on_external_event(
        &mut self,
        event: super::AppEvent,
        ctrl: &mut CallController,
        _ctx: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        let queue_id = self.config.name.clone();

        if let super::AppEvent::Custom { name, data } = &event
            && name == "queue_recovery_dial_failed"
        {
            return self.recovery_dial_failed(data, ctrl).await;
        }

        match event {
            super::AppEvent::Custom { name, data } => match QueueSignal::from_custom(&name, &data)
            {
                Some(QueueSignal::AgentConnected { agent_uri, leg_id, agent_id }) => {
                    if self.call_already_connected() {
                        return Ok(AppAction::Continue);
                    }
                    {
                        let agent_leg = leg_id.clone().or_else(|| {
                            self.pending_agents
                                .iter()
                                .find(|offer| offer.uri == agent_uri)
                                .map(|offer| offer.leg_id.clone())
                        });
                        let Some(agent_leg) = agent_leg else {
                            warn!(agent = %agent_uri, "Queue: ignoring answer without an agent leg ID");
                            return Ok(AppAction::Continue);
                        };
                        // A leg CANCELLED at ring timeout answering late (the
                        // 200 OK raced the CANCEL) must not steal the bridge —
                        // the call already moved on (wait retention / next
                        // agent / fallback). Tear the stale dialog down; the
                        // session layer also BYEs removed legs on LegConnected.
                        if self.timed_out_legs.remove(&agent_leg) {
                            warn!(
                                agent = %agent_uri,
                                leg = %agent_leg,
                                "Queue: ignoring late answer for a ring-timeout-cancelled leg"
                            );
                            ctrl.remove_legs(&[agent_leg], "superseded");
                            return Ok(AppAction::Continue);
                        }
                        let connected_at = Instant::now();
                        let connected_agent_id =
                            agent_id.clone().unwrap_or_else(|| agent_uri.clone());
                        let winning_offer =
                            self.pending_agents.iter().find(|offer| offer.leg_id == agent_leg);
                        let trace = self.connected_trace_event(
                            &connected_agent_id, winning_offer, connected_at,
                        );
                        // Select the winner before prompts or cleanup can resume media.
                        if !self.answered {
                            ctrl.answer().await?;
                            self.answered = true;
                        }
                        ctrl.bridge(crate::call::domain::LegId::from("caller"),
                            crate::call::domain::LegId::from(agent_leg.clone()))?;
                        // Queue handoff resumes the held caller only after selecting
                        // the new agent, so the previous pair cannot resume briefly.
                        ctrl.unhold("caller").await?;
                        info!(agent = %agent_uri, "Queue: agent connected");
                        // The requested bridge replaces queue playback.
                        // A queued stop could run after
                        // that switch and interrupt the connected media.
                        self.hold_playback = None;
                        self.ringing_agent_legs.clear();
                        self.transfer_token = None;
                        self.comfort_token = None;

                        // The call is connected: cancel the pending ring
                        // timeout and the escalation timer so a late fire
                        // cannot dial another agent into the bridged call
                        // (the timeout handler also guards on connected
                        // state as a second line of defense).
                        ctrl.cancel_timeout("agent_ring_timeout");
                        ctrl.cancel_timeout("escalation_check");
                        ctrl.cancel_timeout("queue_retry");
                        ctrl.cancel_timeout("max_wait_timeout");

                        // In parallel mode, cancel all remaining pending agent legs
                        // EXCEPT the one that just answered.
                        if !self.pending_agents.is_empty() {
                            let mut other_legs: Vec<String> = Vec::new();
                            let all = std::mem::take(&mut self.pending_agents);
                            for offer in all {
                                if offer.leg_id != agent_leg {
                                    other_legs.push(offer.leg_id);
                                }
                            }
                            if !other_legs.is_empty() {
                                info!(
                                    "Queue: cancelling {} non-answering parallel legs",
                                    other_legs.len()
                                );
                                ctrl.remove_legs(&other_legs, "superseded");
                            }
                        }

                        ctrl.record_trace(trace);

                        // NOTE: no registry.start_call() here — the connected
                        // agent's call accounting is owned by the call-session
                        // hooks (on_call_connected increments, on_call_ended
                        // decrements). Calling start_call here as well double-
                        // counted every answered call and permanently consumed
                        // agent capacity.

                        // Release phantom states of agents dialed for this call
                        // that never connected (e.g. an agent that rejected with
                        // 486 got a phantom `Busy{call_id}` from the agent_busy
                        // handler). The connected agent is excluded — its real
                        // lifecycle is owned by the call-session hooks.
                        self.release_phantom_agents(Some(connected_agent_id.as_str()))
                            .await;

                        // Emit RWI queue lifecycle events at connect time: agent
                        // connected, then the call left the queue (dequeue).
                        // `queue_left` is TERMINAL in the Option-A contract: it
                        // fires only on the final transition out of the queue
                        // (connected / abandoned / timeout / overflow) — never
                        // at assignment. Assignment is reported by the CC
                        // adapter via `skill_group_agent_assigned`, and the
                        // ringing window (offered → connected) must carry no
                        // `queue_left` at all.
                        self.emit_rwi(&crate::rwi::event::QueueAgentConnected {
                            call_id: self.call_id.clone(),
                            queue_id: queue_id.clone(),
                            agent_id: connected_agent_id.clone(),
                            leg_role: None,
                            leg_id: Some(agent_leg.clone()),
                        });
                        self.emit_queue_left_terminal(queue_id.clone(), "connected");

                        // CC adapter analytics: agent answered →
                        // `skill_group_agent_connected` +
                        // `skill_group_call_left{connected}` (full history).
                        self.notify_connected(&connected_agent_id, &agent_leg)
                            .await;

                        // The winner's bridge command precedes playback. Play the
                        // caller-only service prompt if configured, then exit.
                        return self.play_service_prompt_or_exit(ctrl, agent_uri).await;
                    }
                }
                Some(QueueSignal::AgentRinging {
                    agent_id,
                    leg_id,
                    ..
                }) => {
                    // Delayed 180 for a leg already cancelled at ring timeout:
                    // must not flip the (already released) agent back to Ringing.
                    if self.timed_out_legs.contains(&leg_id) {
                        debug!(leg = %leg_id, "Queue: ignoring ringing for a ring-timeout-cancelled leg");
                        return Ok(AppAction::Continue);
                    }
                    if self.agent_ringback_enabled
                        && self.ringing_agent_legs.insert(leg_id.clone())
                        && self.ringing_agent_legs.len() == 1
                    {
                        self.start_agent_ringback(ctrl).await?;
                    }
                    if let Some(agent_id) = agent_id.as_deref() {
                        info!(agent = %agent_id, "Queue: agent ringing");

                        if let Some(ref registry) = self.agent_registry {
                            let _ = registry
                                .update_presence(
                                    agent_id,
                                    PresenceState::Ringing {
                                        call_id: Some(self.call_id.clone()),
                                    },
                                )
                                .await;
                        }

                        // Emit RWI queue lifecycle event: an agent is being offered.
                        self.emit_rwi(&crate::rwi::event::QueueAgentOffered {
                            call_id: self.call_id.clone(),
                            queue_id: queue_id.clone(),
                            agent_id: agent_id.to_string(),
                            leg_role: None,
                            leg_id: Some(leg_id),
                        });
                    }
                    Ok(AppAction::Continue)
                }
                Some(QueueSignal::AgentBusy { agent_id, leg_id, .. }) => {
                    info!("Queue: agent busy");
                    // Stale leg failures (e.g. parallel legs cancelled by
                    // `agent_connected`) must not touch agent presence nor
                    // trigger fallback after the call connected.
                    if self.call_already_connected() {
                        warn!("Queue: ignoring agent-busy after connect");
                        return Ok(AppAction::Continue);
                    }
                    // The 486 crossed with a ring-timeout CANCEL: the timeout
                    // handler already resolved the agent's presence and moved
                    // the call on — a second round of
                    // handle_agent_unavailable would skip the next sequential
                    // agent / re-enter wait retention spuriously.
                    // A terminal from an earlier offer must not release or
                    // advance the current offer, including within the same call.
                    if let Some(leg) = leg_id.as_deref()
                        && !self.pending_agents.iter().any(|offer| offer.leg_id == leg)
                    {
                        debug!(call_id = %self.call_id, leg_id = %leg,
                            "Queue: ignoring terminal for an inactive agent offer");
                        return Ok(AppAction::Continue);
                    }
                    if let Some(leg) = leg_id.as_deref()
                        && self.timed_out_legs.remove(leg)
                    {
                        debug!(leg, "Queue: ignoring busy for a ring-timeout-cancelled leg");
                        return Ok(AppAction::Continue);
                    }
                    if !agent_id.is_empty() {
                        // Documented RWI contract that was never wired: the
                        // 486-busy rejection broadcasts `queue_agent_rejected`
                        // (leg_role "agent"), mirroring the ring-timeout
                        // `queue_agent_no_answer` path (notify → broadcast →
                        // release → unavailable handling).
                        ctrl.notify_event(
                            "queue.agent_rejected",
                            serde_json::json!({
                                "call_id": self.call_id,
                                "agent_id": &agent_id,
                                "queue_id": self.config.name,
                            }),
                        )
                        .await?;

                        self.emit_rwi(&crate::rwi::event::QueueAgentRejected {
                            call_id: self.call_id.clone(),
                            queue_id: self.config.name.clone(),
                            agent_id: agent_id.clone(),
                            attempt: self.dial_attempts,
                            leg_role: None,
                            leg_id: leg_id.clone(),
                        });

                        // CC adapter analytics: `skill_group_agent_rejected`
                        // for this round (attempt aligns with the assignment).
                        self.notify_rejected(
                            &agent_id,
                            self.dial_attempts,
                            leg_id.as_deref().unwrap_or(""),
                        )
                        .await;

                        if let Some(registry) = self.agent_registry.clone() {
                            // A 486 is a client-side readiness signal, not a
                            // capacity signal: reconcile the agent like a
                            // no-answer (restore the client-declared break /
                            // cooldown / streak) BEFORE the generic release,
                            // then record them in THIS round's exclusion set
                            // so wait retention cannot immediately re-dial
                            // the same auto-rejecting agent (the 486 loop).
                            let outcome = registry
                                .note_agent_rejected(
                                    &agent_id,
                                    &self.call_id,
                                    self.ring_policy.as_ref(),
                                )
                                .await;
                            let _ = registry.release_call(&agent_id, &self.call_id).await;
                            self.record_no_answer_agent(agent_id.clone());

                            // Terminal CDR trace: closes the "Offering call
                            // to agent X" entry so the timeline shows the
                            // assignment was made and refused.
                            let state_mismatch = outcome.state_mismatch();
                            let outcome_detail =
                                serde_json::to_value(&outcome).unwrap_or(serde_json::Value::Null);
                            let offer = leg_id.as_deref().and_then(|leg| {
                                self.pending_agents.iter().find(|offer| offer.leg_id == leg)
                            });
                            let mut detail = self.terminal_offer_trace_detail(&agent_id, offer);
                            detail["sip_status"] = serde_json::json!(486);
                            detail["outcome"] = outcome_detail;
                            detail["state_mismatch"] = serde_json::json!(state_mismatch);
                            ctrl.record_trace(
                                crate::call_errors::TraceEvent::new(
                                    crate::call_errors::TraceKind::Queue,
                                    format!(
                                        "Agent {} rejected the assignment (486 Busy)",
                                        &agent_id
                                    ),
                                )
                                .severity(crate::call_errors::ErrSeverity::Warn)
                                .detail(detail),
                            );

                            // Instant "assigned but not answered" alert —
                            // a burned ring slot is immediately actionable.
                            registry
                                .emit_assign_failed_alert(&AssignFailedAlert {
                                    call_id: self.call_id.clone(),
                                    queue_id: self.config.name.clone(),
                                    agent_id: agent_id.clone(),
                                    attempt: self.dial_attempts as u32,
                                    reason: AssignFailReason::Rejected,
                                    sip_status: Some(486),
                                    outcome: Some(outcome),
                                })
                                .await;
                        }
                    }
                    self.handle_agent_unavailable(ctrl, AgentUnavailableReason::Busy, leg_id.as_deref())
                        .await
                }
                Some(QueueSignal::AgentNoAnswer { agent_id, leg_id, .. }) => {
                    info!("Queue: agent no answer");
                    if self.call_already_connected() {
                        warn!("Queue: ignoring agent-no-answer after connect");
                        return Ok(AppAction::Continue);
                    }
                    // 487/408 crossed with a ring-timeout CANCEL — already
                    // handled by the timeout handler (see the busy case above).
                    // A terminal from an earlier offer must not release or
                    // advance the current offer, including within the same call.
                    if let Some(leg) = leg_id.as_deref()
                        && !self.pending_agents.iter().any(|offer| offer.leg_id == leg)
                    {
                        debug!(call_id = %self.call_id, leg_id = %leg,
                            "Queue: ignoring terminal for an inactive agent offer");
                        return Ok(AppAction::Continue);
                    }
                    if let Some(leg) = leg_id.as_deref()
                        && self.timed_out_legs.remove(leg)
                    {
                        debug!(leg, "Queue: ignoring no-answer for a ring-timeout-cancelled leg");
                        return Ok(AppAction::Continue);
                    }
                    if !agent_id.is_empty()
                        && let Some(registry) = self.agent_registry.clone()
                    {
                        // Same no-answer policy as the ring-timeout handler:
                        // the agent did not answer, so release them per
                        // `no_answer_cooldown_secs` (default: straight back to
                        // Idle). `release_call` then only mops up an exotic
                        // phantom `Busy` (it no-ops once the agent is Idle).
                        registry
                            .note_agent_no_answer_with_policy(&agent_id, &self.call_id, self.ring_policy.as_ref())
                            .await;
                        let _ = registry.release_call(&agent_id, &self.call_id).await;
                        self.record_no_answer_agent(agent_id.clone());

                        let offer = leg_id.as_deref().and_then(|leg| {
                            self.pending_agents.iter().find(|offer| offer.leg_id == leg)
                        });
                        ctrl.record_trace(
                            crate::call_errors::TraceEvent::new(
                                crate::call_errors::TraceKind::Queue,
                                format!("Agent {} did not answer (ring timeout)", &agent_id),
                            )
                            .severity(crate::call_errors::ErrSeverity::Warn)
                            .detail(self.terminal_offer_trace_detail(&agent_id, offer)),
                        );

                        // Instant "assigned but not answered" alert — same
                        // plane as the 486 reject path.
                        registry
                            .emit_assign_failed_alert(&AssignFailedAlert {
                                call_id: self.call_id.clone(),
                                queue_id: self.config.name.clone(),
                                agent_id: agent_id.clone(),
                                attempt: self.dial_attempts as u32,
                                reason: AssignFailReason::NoAnswer,
                                sip_status: None,
                                outcome: None,
                            })
                            .await;
                    }
                    self.handle_agent_unavailable(
                        ctrl,
                        AgentUnavailableReason::NoAnswer,
                        leg_id.as_deref(),
                    )
                    .await
                }
                Some(QueueSignal::AllAgentsBusy) => {
                    warn!("Queue: all agents busy");
                    self.play_unavailable_prompt_and_then_fallback(
                        ctrl,
                        AgentUnavailableReason::Busy,
                    )
                    .await
                }
                Some(QueueSignal::DialNext) => {
                    // A delayed original kick must not repeat a recovered offer or
                    // re-enter dialing after the customer has already connected.
                    if !matches!(self.state, QueueState::DialingAgents { .. })
                        || !self.pending_agents.is_empty()
                        || !self.ringing_agent_legs.is_empty()
                        || self.call_already_connected()
                    {
                        return Ok(AppAction::Continue);
                    }
                    self.dial_next_agent(ctrl).await
                }
                None => Ok(AppAction::Continue),
            },
            _ => Ok(AppAction::Continue),
        }
    }

    async fn on_timeout(
        &mut self,
        id: String,
        ctrl: &mut CallController,
        _ctx: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        match id.as_str() {
            "agent_ring_timeout" => {
                // A recovery rejection can cancel a timer after its event was queued.
                // With no pending or ringing leg it cannot represent a no-answer.
                if !self.recovery_requests.is_empty()
                    && self.pending_agents.is_empty()
                    && self.ringing_agent_legs.is_empty()
                {
                    return Ok(AppAction::Continue);
                }
                info!(call_id = %self.call_id, "Queue: agent ring timeout, handling no-answer");

                // Second line of defense (the timer is cancelled on connect):
                // if an agent already answered, a late fire must not reset
                // agent presence nor dial the next fallback agent into the
                // bridged call.
                if self.call_already_connected() {
                    warn!(
                        state = ?self.state,
                        "Queue: ignoring stale agent ring timeout (call already connected)"
                    );
                    return Ok(AppAction::Continue);
                }

                // Only reset agent(s) that THIS call is currently dialing.
                // Look up the canonical agent_id via the registry so URI
                // user-parts that differ from the registered agent_id are
                // handled correctly (e.g. DbRegistry custom URIs).
                let timed_out_agents = std::mem::take(&mut self.pending_agents);

                // CANCEL the still-ringing INVITEs: the call is leaving the
                // dialing phase (wait retention / next agent / fallback), so
                // the agent softphones must stop ringing. A 200 OK that races
                // the CANCEL is torn down by the session layer (LegConnected
                // for a removed leg → BYE guard), and every stale signal for
                // these legs (agent_connected / agent_busy / agent_no_answer /
                // agent_ringing) is filtered below via `timed_out_legs` so it
                // cannot re-enter the dialing state machine. The queue never
                // re-dials these legs: pending_agents is already cleared (a
                // later re-offer dials a FRESH leg id).
                let timed_out_legs: Vec<String> = timed_out_agents.iter()
                    .map(|offer| offer.leg_id.clone()).collect();
                for leg_id in &timed_out_legs {
                    self.timed_out_legs.insert(leg_id.clone());
                }
                if !timed_out_legs.is_empty() {
                    if let Some(registry) = &self.agent_registry {
                        // Arm acknowledgement before CANCEL can deliver the expiry event.
                        for offer in &timed_out_agents {
                            registry.expire_client_ring_offer(&offer.uri, &self.call_id).await;
                        }
                    }
                    info!(
                        legs = ?timed_out_legs,
                        "Queue: cancelling agent legs after ring timeout"
                    );
                    ctrl.remove_legs(&timed_out_legs, "ring_timeout");
                    // The leg-scoped `call_hangup{reason:"ring_timeout"}` is
                    // emitted by the SESSION when it processes the LegRemove
                    // above (a different task). Yield the dispatch loop briefly
                    // so the miss hangup lands BEFORE this round's no-answer
                    // fan-out — consumers read the per-leg miss teardown as
                    // the round's opening terminal. Kept short: unit tests
                    // advance the fallback within ~100 ms of the trigger.
                    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                }

                let mut timed_out_agent_ids: Vec<String> = Vec::new();
                if let Some(ref registry) = self.agent_registry {
                    let all_agents = registry.list_agents().await;
                    for offer in &timed_out_agents {
                        let uri = &offer.uri;
                        let leg_id = &offer.leg_id;
                        let agent_id = all_agents
                            .iter()
                            .find(|a| a.uri == *uri)
                            .map(|a| a.agent_id.clone())
                            .unwrap_or_else(|| {
                                extract_sip_username(uri).unwrap_or_else(|| uri.to_string())
                            });
                        let _ = registry
                            .note_agent_no_answer_with_policy(&agent_id, &self.call_id, self.ring_policy.as_ref())
                            .await;
                        timed_out_agent_ids.push(agent_id.clone());

                        // Terminal CDR trace + instant alert for the missed
                        // assignment (mirrors the 486 reject entry).
                        ctrl.record_trace(
                            crate::call_errors::TraceEvent::new(
                                crate::call_errors::TraceKind::Queue,
                                format!("Agent {} did not answer (ring timeout)", &agent_id),
                            )
                            .severity(crate::call_errors::ErrSeverity::Warn)
                            .detail(self.terminal_offer_trace_detail(&agent_id, Some(offer))),
                        );
                        registry
                            .emit_assign_failed_alert(&AssignFailedAlert {
                                call_id: self.call_id.clone(),
                                queue_id: self.config.name.clone(),
                                agent_id: agent_id.clone(),
                                attempt: self.dial_attempts as u32,
                                reason: AssignFailReason::NoAnswer,
                                sip_status: None,
                                outcome: None,
                            })
                            .await;

                        ctrl.notify_event(
                            "queue.agent_no_answer",
                            serde_json::json!({
                                "call_id": self.call_id,
                                "agent_id": &agent_id,
                                "queue_id": self.config.name,
                            }),
                        )
                        .await?;

                        self.emit_rwi(&crate::rwi::event::QueueAgentNoAnswer {
                            call_id: self.call_id.clone(),
                            queue_id: self.config.name.clone(),
                            agent_id: agent_id.clone(),
                            attempt: self.dial_attempts,
                            leg_role: None,
                            leg_id: Some(leg_id.clone()),
                        });

                        // CC adapter analytics: `skill_group_agent_no_answer`
                        // for this round (attempt aligns with the assignment).
                        self.notify_no_answer(&agent_id, self.dial_attempts, leg_id)
                            .await;
                    }
                }
                for agent_id in timed_out_agent_ids {
                    self.record_no_answer_agent(agent_id);
                }

                self.handle_agent_unavailable(ctrl, AgentUnavailableReason::NoAnswer, None)
                    .await
            }
            "max_wait_timeout" => {
                // Escalation (overflow) steps still pending? The wall-clock
                // max_wait doubles as the escalation threshold when the plan
                // is synthesized from a skill group's `max_wait_secs`, so the
                // two timers share a deadline. Falling back here would cancel
                // the pending escalation and the overflow chain could NEVER
                // fire — defer the fallback until every step has triggered
                // and the widened candidate set has had its chance.
                if let Some(delay) = self.next_escalation_check_delay() {
                    debug!(
                        queue = %self.config.name,
                        defer = delay.as_secs(),
                        "Queue: max wait reached but escalation steps pending — deferring fallback"
                    );
                    ctrl.set_timeout("max_wait_timeout", delay.max(Duration::from_secs(1)));
                    return Ok(AppAction::Continue);
                }
                if !self.escalated_groups.is_empty() && !self.max_wait_grace_used {
                    // Every escalation step has triggered and the widened
                    // candidate set was dialed — give that ringing round one
                    // full ring timeout before giving up, instead of dropping
                    // the caller mid-ring. One-shot: without the flag the
                    // handler would re-grant the grace forever.
                    self.max_wait_grace_used = true;
                    let grace = self.effective_ring_timeout();
                    debug!(
                        queue = %self.config.name,
                        grace = grace.as_secs(),
                        "Queue: max wait reached post-escalation — one last ring window"
                    );
                    ctrl.set_timeout("max_wait_timeout", grace);
                    return Ok(AppAction::Continue);
                }
                info!(call_id = %self.call_id, "Queue: max wait timeout, executing fallback");
                ctrl.cancel_timeout("queue_retry");
                // The wait is over — the fallback path owns the call now.
                // Without this cancel a same-tick escalation_check could
                // originate agent legs for an already-abandoned call (ghost
                // rings / orphan legs on Transfer-style fallbacks).
                ctrl.cancel_timeout("escalation_check");

                ctrl.record_trace(self.max_wait_trace_event(Instant::now()));

                // Notify queue timeout
                ctrl.notify_event(
                    "queue.timeout",
                    serde_json::json!({
                        "call_id": self.call_id,
                        "queue_id": self.config.name,
                        "wait_secs": self.enqueued_at.map(|t| t.elapsed().as_secs()).unwrap_or(0),
                    }),
                )
                .await?;

                // Notify the skill-group dispatcher that the wait timed out.
                let wait_secs = self.enqueued_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
                self.notify_timeout(wait_secs).await;

                // Emit RWI queue lifecycle event: the wait timed out.
                self.emit_rwi(&crate::rwi::event::QueueWaitTimeout {
                    call_id: self.call_id.clone(),
                    queue_id: self.config.name.clone(),
                });

                self.play_unavailable_prompt_and_then_fallback(ctrl, AgentUnavailableReason::Busy)
                    .await
            }
            "queue_retry" => {
                debug!("Queue: wait retention poll");
                // Static queues reach this retry only after a guarded dial rejection.
                if !self.allows_wait_retention()
                    && matches!(self.state, QueueState::DialingAgents { .. })
                    && self.pending_agents.is_empty()
                    && self.recovery_requests.iter().any(|(_, legs)| !legs.is_empty())
                {
                    return self.dial_next_agent(ctrl).await;
                }
                self.try_offer_from_wait(ctrl).await
            }
            "escalation_check" => {
                debug!("Queue: escalation check");
                self.check_escalation(ctrl).await?;
                // Re-register the escalation timer while untriggered steps
                // remain (None stops the wake-ups once the timeline is done).
                if let Some(delay) = self.next_escalation_check_delay() {
                    ctrl.set_timeout("escalation_check", delay);
                }
                Ok(AppAction::Continue)
            }
            _ => Ok(AppAction::Continue),
        }
    }

    async fn on_exit_at(
        &mut self,
        reason: super::ExitReason,
        occurred_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> anyhow::Result<()> {
        self.terminal_at = occurred_at;
        self.on_exit(reason).await
    }

    async fn on_exit(&mut self, reason: super::ExitReason) -> anyhow::Result<()> {
        info!(?reason, "Queue: exiting queue application");

        // A transfer prompt with `connected_agent: Some(_)` means the agent
        // already answered; `None` means the caller left while the agent was
        // ringing.
        let was_connected = matches!(
            self.state,
            QueueState::Connected { .. } | QueueState::PlayingServicePrompt { .. }
        ) || matches!(
            self.state,
            QueueState::PlayingTransferPrompt {
                connected_agent: Some(_)
            }
        );

        // A cancel that won before `on_enter` adopted the ACD's pre-app
        // reservation leaves the attempted set empty: sweep the registry by
        // call ownership so the release below covers the seat (vendor review
        // 2026-12-28, Q2: seat stayed Ringing at queue exit). NEVER for a
        // connected call — the answering agent's reservation belongs to the
        // connected hook and must survive this exit.
        if !was_connected {
            self.adopt_pre_app_reservations().await;
        }

        // Release any phantom agent states still bound to this call (e.g. an
        // agent that rejected with 486 and never connected while the call was
        // served by another agent). Without this the agent stays Busy forever
        // — `on_call_ended` attributes the session to the agent that actually
        // answered, so nobody else clears the phantom.
        if self.targeted_recovery {
            self.release_unanswered_recovery_reservations(None, false).await;
        } else {
            self.release_phantom_agents(None).await;
        }

        if !was_connected
            && !self.abandoned_recorded
            && matches!(
                reason,
                super::ExitReason::Error(_) | super::ExitReason::Cancelled
            )
        {
            if self.skill_events_enabled()
                && let Some(registry) = &self.agent_registry
            {
                registry.clear_queue_wait(&self.call_id).await;
            }
            if matches!(reason, super::ExitReason::Cancelled) {
                self.emit_queue_left_terminal(self.config.name.clone(), "cancelled");
                self.state = QueueState::Done;
                return Ok(());
            }

            // The loop sampled Error before async cleanup. If the BYE arrived
            // meanwhile, finish here. Otherwise leave the exact routing snapshot
            // for the session to complete when the caller hangs up.
            if let Some((entry, _)) = &self.entry {
                let mut exit = entry.exit.lock();
                self.terminal_at = exit.hungup_at;
                if self.terminal_at.is_none() {
                    // Publish the error before making the snapshot claimable.
                    self.emit_queue_left_pairing(self.config.name.clone(), "error");
                    exit.failed = Some(FailedQueue {
                        display_id: self.config.name.clone(),
                        dispatch_id: self
                            .skill_events_enabled()
                            .then(|| self.skill_queue_id().to_owned()),
                        groups: self.all_skill_groups(),
                        enqueued_at: self.enqueued_at,
                    });
                }
            } else {
                self.emit_queue_left_pairing(self.config.name.clone(), "error");
            }
            if self.terminal_at.is_none() {
                self.state = QueueState::Done;
                return Ok(());
            }
        }

        // Update statistics if call was not connected (abandoned).
        if !was_connected && !self.abandoned_recorded {
            self.abandoned_recorded = true;
            let queue_id = self.config.name.clone();
            // Terminal `queue_left{abandoned}` + the dispatcher notification:
            // the caller abandoned (hung up while waiting). Only when THIS
            // call emitted the terminal — the session-side completion may
            // already have done both (atomic entry marker, any order).
            let wait_secs = self.enqueued_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
            if self.emit_queue_left_terminal(queue_id, "abandoned") {
                self.notify_abandoned(wait_secs).await;
            }
        }

        self.state = QueueState::Done;
        Ok(())
    }
}

#[cfg(test)]
mod dispatch_exclusion_tests {
    use super::*;

    /// `dispatch_exclusions` carries the no-answer rotation PLUS the caller's
    /// own agent identity while the self-dispatch guard is on (direct queue
    /// dials — production 2026-11-15: 1003 dialed *81support and ACD handed
    /// the call back to 1003). A transfer-in entry (`without_self_dispatch_
    /// guard`) keeps only the rotation: the caller ANI is the transferrer's
    /// inherited identity and their device is a legitimate dispatch target
    /// (production 2026-11-26 transfer-back loop).
    #[test]
    fn dispatch_exclusions_carry_the_caller_only_while_the_guard_is_on() {
        let mut app = QueueApp::new(QueuePlan::default(), QueueConfig {
            name: "sg_self".into(),
            ..Default::default()
        });
        app.no_answer_agents = vec!["1001".into(), "1002".into()];
        app.caller_agent_id = Some("1003".into());

        // Direct dial: the caller identity is excluded alongside the rotation.
        let excluded = app.dispatch_exclusions();
        assert_eq!(
            excluded,
            vec!["1001".to_string(), "1002".to_string(), "1003".to_string()]
        );

        // Empty rotation: only the caller.
        app.no_answer_agents.clear();
        assert_eq!(app.dispatch_exclusions(), vec!["1003".to_string()]);

        // Transfer-in: the guard is off — the caller identity is never
        // resolved (`resolve_caller_agent_id` no-ops) and the rotation is the
        // only exclusion source.
        let mut transferred_in = QueueApp::new(QueuePlan::default(), QueueConfig {
            name: "sg_self".into(),
            ..Default::default()
        })
        .without_self_dispatch_guard();
        transferred_in.no_answer_agents = vec!["1001".into()];
        assert_eq!(transferred_in.dispatch_exclusions(), vec!["1001".to_string()]);
    }
}

/// The abandoned terminal is a per-entry latch: however many times the exit
/// cleanup runs (vendor acceptance 2026-12-28: "repeated exit cleanup → no
/// duplicate notification or count"), `queue_left{abandoned}` is emitted
/// once. Drives `on_exit` directly — the property is QueueApp's own latch;
/// the loop's issue-once guarantee is pinned in `event_loop.rs`.
#[cfg(test)]
mod exit_terminal_latch_tests {
    use super::*;

    #[tokio::test]
    async fn on_exit_twice_emits_the_abandoned_terminal_once() {
        let gateway: crate::rwi::RwiGatewayRef = std::sync::Arc::new(parking_lot::RwLock::new(
            crate::rwi::RwiGateway::new(),
        ));
        let mut tap = gateway.read().subscribe_events();
        let mut app = QueueApp::new(
            QueuePlan::default(),
            QueueConfig {
                name: "sg_latch".into(),
                skill_group: Some("sg_latch".into()),
                ..Default::default()
            },
        )
        .with_call_id("call-latch".into());
        app.rwi_gateway = Some(gateway.clone());

        app.on_exit(crate::call::app::ExitReason::RemoteHangup(None))
            .await
            .unwrap();
        app.on_exit(crate::call::app::ExitReason::RemoteHangup(None))
            .await
            .unwrap();

        let mut seen = Vec::new();
        while let Ok(entry) = tap.try_recv() {
            seen.push((
                entry.event.event_type.to_string(),
                entry
                    .event
                    .payload
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            ));
        }
        assert_eq!(
            seen,
            [("queue_left".to_string(), Some("abandoned".to_string()))]
        );
    }

    /// The abandonment terminal closes the entry. A later error exit — the
    /// loop died on a command failure after the caller's hangup was already
    /// recorded — must not pair the join a second time: one join, one left.
    #[tokio::test]
    async fn an_error_exit_after_the_abandoned_terminal_adds_no_second_left() {
        let gateway: crate::rwi::RwiGatewayRef = std::sync::Arc::new(parking_lot::RwLock::new(
            crate::rwi::RwiGateway::new(),
        ));
        let mut tap = gateway.read().subscribe_events();
        let mut app = QueueApp::new(
            QueuePlan::default(),
            QueueConfig {
                name: "sg_latch".into(),
                skill_group: Some("sg_latch".into()),
                ..Default::default()
            },
        )
        .with_call_id("call-late-error".into());
        app.rwi_gateway = Some(gateway.clone());

        app.on_exit(crate::call::app::ExitReason::RemoteHangup(None))
            .await
            .unwrap();
        app.on_exit(crate::call::app::ExitReason::Error(
            "command channel closed".to_string(),
        ))
        .await
        .unwrap();

        let mut seen = Vec::new();
        while let Ok(entry) = tap.try_recv() {
            seen.push((
                entry.event.event_type.to_string(),
                entry
                    .event
                    .payload
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            ));
        }
        assert_eq!(
            seen,
            [("queue_left".to_string(), Some("abandoned".to_string()))],
            "the abandoned terminal already closed the entry"
        );
    }
}

/// Session-side completion of an entry whose app died with a bare error
/// before emitting a terminal (vendor 2026-12-28, Q2 third shape: "command
/// error first, caller hangup confirmed later"). The `queue_terminal`
/// marker is claimed atomically, so the abandoned pair is emitted exactly
/// once and an entry its app already closed is never touched.
#[cfg(test)]
mod complete_open_entry_tests {
    use super::*;
    use crate::call::app::agent_registry::AgentRegistry as _;

    fn open_entry() -> Arc<DashMap<String, String>> {
        let vars = Arc::new(DashMap::new());
        vars.insert(QUEUE_TERMINAL_VAR.to_string(), "open".to_string());
        vars
    }

    /// Needs the CC adapter (skill-group event translation): feature-gated.
    #[cfg(feature = "contact-center")]
    #[tokio::test]
    async fn open_entry_completes_once_with_the_hangup_time() {
        use crate::addons::cc::agent_registry_adapter::SkillGroupEvent;

        let cc = crate::addons::cc::CcAddonState::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SkillGroupEvent>();
        let registry: Arc<dyn AgentRegistry> = Arc::new(
            crate::addons::cc::agent_registry_adapter::CcAgentRegistryAdapter::new(
                cc.agent_registry.clone(),
                cc.acd_engine.clone(),
                "pbx.invalid",
            )
            .with_skill_group_event_tx(tx),
        );
        let gateway: crate::rwi::RwiGatewayRef =
            Arc::new(parking_lot::RwLock::new(crate::rwi::RwiGateway::new()));
        let mut tap = gateway.read().subscribe_events();
        let vars = open_entry();
        let hungup_at = chrono::Utc::now() - chrono::Duration::seconds(2);

        assert!(
            complete_open_entry_on_caller_hangup(
                &vars,
                Some(&gateway),
                Some(&registry),
                "call-1",
                "sg-1",
                Some("sg-1"),
                &["sg-1".to_string()],
                7,
                hungup_at,
            )
            .await,
            "an open entry completes on the caller's hangup"
        );
        // A second trigger (retry, duplicate BYE) finds the entry closed.
        assert!(
            !complete_open_entry_on_caller_hangup(
                &vars,
                Some(&gateway),
                Some(&registry),
                "call-1",
                "sg-1",
                Some("sg-1"),
                &["sg-1".to_string()],
                7,
                hungup_at,
            )
            .await,
            "exactly once"
        );

        let mut seen = Vec::new();
        while let Ok(entry) = tap.try_recv() {
            seen.push((
                entry.event.event_type.to_string(),
                entry
                    .event
                    .payload
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                entry.cached_at,
            ));
        }
        assert_eq!(seen.len(), 1, "exactly one queue_left: {seen:?}");
        assert_eq!(seen[0].0, "queue_left");
        assert_eq!(seen[0].1.as_deref(), Some("abandoned"));
        assert_eq!(
            seen[0].2.timestamp_millis(),
            hungup_at.timestamp_millis(),
            "the terminal carries the hangup's business time"
        );
        let abandoned: Vec<_> = {
            let mut out = Vec::new();
            while let Ok(event) = rx.try_recv() {
                if let SkillGroupEvent::CallAbandoned {
                    call_id, occurred_at, ..
                } = event
                {
                    out.push((call_id, occurred_at));
                }
            }
            out
        };
        assert_eq!(abandoned.len(), 1, "exactly one skill_group_call_abandoned");
        assert_eq!(
            abandoned[0].1.map(|t| t.timestamp_millis()),
            Some(hungup_at.timestamp_millis())
        );
    }

    /// Exactly once across BOTH emitters, in either order: after the
    /// session-side completion claimed the entry, the app's own exit — e.g.
    /// a later `cancel_sync` from the session's drop surfacing as
    /// `Cancelled` — must not emit a second terminal (e2e 2026-12-28: a
    /// `try_read` false negative on `is_running` routed a live app past
    /// `stop_app`, the completion fired, and the app's exit fired again).
    #[cfg(feature = "contact-center")]
    #[tokio::test]
    async fn the_apps_own_exit_does_not_emit_after_the_session_completed_the_entry() {
        use crate::addons::cc::agent_registry_adapter::SkillGroupEvent;

        let cc = crate::addons::cc::CcAddonState::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SkillGroupEvent>();
        let registry: Arc<dyn AgentRegistry> = Arc::new(
            crate::addons::cc::agent_registry_adapter::CcAgentRegistryAdapter::new(
                cc.agent_registry.clone(),
                cc.acd_engine.clone(),
                "pbx.invalid",
            )
            .with_skill_group_event_tx(tx),
        );
        let gateway: crate::rwi::RwiGatewayRef =
            Arc::new(parking_lot::RwLock::new(crate::rwi::RwiGateway::new()));
        let mut tap = gateway.read().subscribe_events();
        let vars = open_entry();

        assert!(complete_open_entry_on_caller_hangup(
            &vars,
            Some(&gateway),
            Some(&registry),
            "call-1",
            "sg-1",
            Some("sg-1"),
            &["sg-1".to_string()],
            3,
            chrono::Utc::now(),
        )
        .await);

        // The app's exit arrives afterwards (any reason): nothing more.
        let mut app = QueueApp::new(
            QueuePlan::default(),
            QueueConfig {
                name: "sg-1".into(),
                skill_group: Some("sg-1".into()),
                ..Default::default()
            },
        )
        .with_call_id("call-1".into())
        .with_rwi_gateway(Some(gateway.clone()))
        .with_session_vars(vars.clone());
        app.on_exit(crate::call::app::ExitReason::Cancelled)
            .await
            .unwrap();

        let mut left = 0;
        while let Ok(entry) = tap.try_recv() {
            if entry.event.event_type == "queue_left" {
                left += 1;
            }
        }
        assert_eq!(left, 1, "exactly one queue_left across both emitters");
        let mut abandoned = 0;
        while let Ok(event) = rx.try_recv() {
            if matches!(event, SkillGroupEvent::CallAbandoned { .. }) {
                abandoned += 1;
            }
        }
        assert_eq!(abandoned, 1, "exactly one skill_group_call_abandoned");
    }

    /// An entry its app already closed (any terminal) is left alone; an
    /// entry that never opened is not invented.
    #[tokio::test]
    async fn closed_or_absent_entries_are_left_alone() {
        let gateway: crate::rwi::RwiGatewayRef =
            Arc::new(parking_lot::RwLock::new(crate::rwi::RwiGateway::new()));
        let mut tap = gateway.read().subscribe_events();

        let closed = open_entry();
        closed.insert(QUEUE_TERMINAL_VAR.to_string(), "connected".to_string());
        assert!(!complete_open_entry_on_caller_hangup(
            &closed,
            Some(&gateway),
            None,
            "call-1",
            "sg-1",
            Some("sg-1"),
            &[],
            0,
            chrono::Utc::now(),
        )
        .await);

        let absent = Arc::new(DashMap::new());
        assert!(!complete_open_entry_on_caller_hangup(
            &absent,
            Some(&gateway),
            None,
            "call-1",
            "sg-1",
            Some("sg-1"),
            &[],
            0,
            chrono::Utc::now(),
        )
        .await);

        assert!(tap.try_recv().is_err(), "nothing was emitted");
    }
}

/// CDR trace contracts for the queue app's own timeline entries: connected /
/// max-wait-timeout / overflow must carry the agent, the wait duration and
/// the queue/skill-group attribution so the call-record detail page answers
/// "who answered, how long did the caller wait, what happened" without ts
/// arithmetic (see the "Offering call to agent X" entry these close).
#[cfg(test)]
mod queue_trace_tests {
    use super::*;

    fn app_with_queue(name: &str) -> QueueApp {
        QueueApp::new(
            QueuePlan::default(),
            QueueConfig {
                name: name.into(),
                ..Default::default()
            },
        )
    }

    #[test]
    fn connected_trace_carries_agent_attempt_and_wait_duration() {
        let mut app = app_with_queue("support");
        let answered_at = Instant::now();
        app.trace_enqueued_at = Some(answered_at - Duration::from_secs(42));
        app.enqueued_at = Some(answered_at - Duration::from_secs(10));
        let offer = PendingAgentOffer {
            uri: "sip:1001@example.com".into(),
            leg_id: "agent-leg".into(),
            agent_id: "1001".into(),
            skill_group: None,
            attempt: 2,
        };
        let ev = app.connected_trace_event("other-agent", Some(&offer), answered_at);
        assert_eq!(ev.kind, crate::call_errors::TraceKind::Queue);
        assert_eq!(ev.message, "Agent 1001 connected");
        assert_eq!(ev.severity, Some(crate::call_errors::ErrSeverity::Info));
        let ms = ev
            .duration_ms
            .expect("connected trace must carry the enqueue→connect duration");
        assert_eq!(ms, 42_000);
        let detail = ev.detail.expect("connected trace should carry detail");
        assert_eq!(detail["agent_id"].as_str(), Some("1001"));
        assert_eq!(detail["attempt"].as_u64(), Some(2));
        assert_eq!(detail["leg_id"].as_str(), Some("agent-leg"));
        assert_eq!(detail["queue_name"].as_str(), Some("support"));
        assert_eq!(detail["wait_secs"].as_u64(), Some(42));
        // No skill group configured → the key stays absent, mirroring the
        // offering entry's detail contract.
        assert!(detail.get("skill_group").is_none());
    }

    #[test]
    fn connected_trace_without_enqueue_time_has_no_wait_fields() {
        let app = app_with_queue("support");
        let ev = app.connected_trace_event("1002", None, Instant::now());
        assert!(
            ev.duration_ms.is_none(),
            "no enqueue clock → no fabricated duration"
        );
        let detail = ev.detail.expect("detail");
        assert!(detail.get("wait_secs").is_none());
    }

    #[test]
    fn skill_group_queue_connected_trace_names_the_group() {
        let app = QueueApp::new(
            QueuePlan::default(),
            QueueConfig {
                name: "support".into(),
                skill_group: Some("sg-9".into()),
                ..Default::default()
            },
        );
        let offer = PendingAgentOffer {
            uri: "sip:1001@example.com".into(),
            leg_id: "agent-leg".into(),
            agent_id: "1001".into(),
            skill_group: Some("sg-9".into()),
            attempt: 1,
        };
        let ev = app.connected_trace_event("1001", Some(&offer), Instant::now());
        let detail = ev.detail.expect("detail");
        assert_eq!(detail["skill_group"].as_str(), Some("sg-9"));
    }

    #[test]
    fn max_wait_trace_is_warn_and_carries_wait() {
        let mut app = app_with_queue("support");
        let timed_out_at = Instant::now();
        app.trace_enqueued_at = Some(timed_out_at - Duration::from_secs(90));
        app.enqueued_at = Some(timed_out_at - Duration::from_secs(75));

        let ev = app.max_wait_trace_event(timed_out_at);
        assert_eq!(ev.kind, crate::call_errors::TraceKind::Queue);
        assert_eq!(ev.message, "Queue wait timed out");
        assert_eq!(ev.severity, Some(crate::call_errors::ErrSeverity::Warn));
        assert_eq!(ev.duration_ms, Some(90_000));
        let detail = ev.detail.expect("detail");
        assert_eq!(detail["wait_secs"].as_u64(), Some(90));
        assert_eq!(detail["queue_name"].as_str(), Some("support"));
    }

    #[test]
    fn overflow_trace_names_target_group_mode_and_threshold() {
        let app = app_with_queue("support");
        let ev = app.overflow_trace_event(
            "billing",
            &EscalationMode::Sequential,
            30,
            Duration::from_secs(31),
        );
        assert_eq!(ev.kind, crate::call_errors::TraceKind::Queue);
        assert_eq!(ev.message, "Overflowed to skill group 'billing'");
        assert_eq!(ev.severity, Some(crate::call_errors::ErrSeverity::Info));
        let detail = ev.detail.expect("detail");
        assert_eq!(detail["skill_group"].as_str(), Some("billing"));
        assert_eq!(detail["mode"].as_str(), Some("Sequential"));
        assert_eq!(detail["threshold_secs"].as_u64(), Some(30));
        assert_eq!(detail["wait_secs"].as_u64(), Some(31));
        assert_eq!(detail["queue_name"].as_str(), Some("support"));
    }
}
