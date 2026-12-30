//! Agent Registry - Unified Agent Registry and Presence Management
//!
//! Production backends live in addons (e.g. the CC addon's
//! `CcAgentRegistryAdapter`). The in-core [`MemoryRegistry`] is a test
//! stub (`#[cfg(test)]`).
//!
//! All implementations share the same AgentRegistry trait for consistent behavior.

use async_trait::async_trait;
use std::time::{Duration, Instant};

// Test-only in-memory registry stub.
#[cfg(test)]
pub mod memory;
#[cfg(test)]
pub use memory::MemoryRegistry;

// ===================================================================
// Presence State Machine
// ===================================================================

/// Standard presence states based on RFC 3856 + CC extensions.
/// `Away` carries an optional break reason (e.g. "lunch", "training").
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PresenceState {
    /// Agent is offline and cannot receive calls.
    Offline,
    /// Agent is online but not ready (on break). The String carries the
    /// break reason / detail (empty = generic away).
    Away(String),
    /// Agent is online and ready to receive calls.
    Idle,
    /// Agent is being rang for a call.
    Ringing {
        /// ID of the call being routed to this agent
        call_id: Option<String>,
    },
    /// Agent is on an active call.
    Busy {
        /// ID of the active call
        call_id: Option<String>,
    },
    /// Agent is in wrap-up after a call.
    Wrapup {
        /// ID of the just-finished call
        call_id: Option<String>,
    },
    /// Agent is in a meeting/training (Do Not Disturb).
    Dnd,
}

impl PresenceState {
    /// Check if agent can receive calls
    pub fn can_receive_calls(&self) -> bool {
        matches!(self, PresenceState::Idle)
    }

    /// Get the away/break detail if in Away state.
    pub fn away_detail(&self) -> Option<&str> {
        match self {
            PresenceState::Away(detail) => Some(detail),
            _ => None,
        }
    }

    /// Get state name for API/DB storage.
    /// `Away("lunch")` serialises as `"away:lunch"`; `Away("")` as `"away"`.
    pub fn as_str(&self) -> String {
        match self {
            PresenceState::Offline => "offline".to_string(),
            PresenceState::Away(detail) => {
                if detail.is_empty() {
                    "away".to_string()
                } else {
                    format!("away:{}", detail)
                }
            }
            PresenceState::Idle => "idle".to_string(),
            PresenceState::Ringing { .. } => "ringing".to_string(),
            PresenceState::Busy { .. } => "busy".to_string(),
            PresenceState::Wrapup { .. } => "wrapup".to_string(),
            PresenceState::Dnd => "dnd".to_string(),
        }
    }

    /// Parse state from string.
    /// Accepts `"away"`, `"away:detail"`, and legacy `"custom:detail"`.
    pub fn parse_state(s: &str) -> Option<Self> {
        match s {
            "offline" => Some(PresenceState::Offline),
            "away" => Some(PresenceState::Away(String::new())),
            "idle" | "available" => Some(PresenceState::Idle),
            "ringing" => Some(PresenceState::Ringing { call_id: None }),
            "busy" => Some(PresenceState::Busy { call_id: None }),
            "wrapup" => Some(PresenceState::Wrapup { call_id: None }),
            "dnd" => Some(PresenceState::Dnd),
            _ => {
                if let Some(detail) = s.strip_prefix("away:") {
                    if !detail.is_empty() {
                        Some(PresenceState::Away(detail.to_string()))
                    } else {
                        Some(PresenceState::Away(String::new()))
                    }
                } else if let Some(detail) = s.strip_prefix("custom:") {
                    // Backward compatibility: "custom:lunch" → Away("lunch")
                    if !detail.is_empty() {
                        Some(PresenceState::Away(detail.to_string()))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        }
    }
}

// ===================================================================
// Agent Record
// ===================================================================

/// The policy for one offered ring; later configuration changes affect new offers.
#[derive(Debug, Clone)]
pub struct AgentRingPolicy {
    pub timeout: Duration,
    pub server_owned: bool,
    pub no_answer_state: PresenceState,
}

/// What the registry did to reconcile an agent who actively REJECTED an
/// assignment (486 Busy Here). Consumed by the queue app for the CDR trace
/// and the assigned-not-answered alert.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct AgentRejectOutcome {
    /// Base status the ring binding was released to (`away`/`dnd`/`wrapup`/
    /// `idle`), when the binding was still live.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub released_to: Option<String>,
    /// The client-declared break restored (memory capture or durable
    /// history reconstruction) — server/client presence mismatch healed.
    /// Serialized as `away:<detail>` / `dnd`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_break: Option<String>,
    /// The configured automatic no-answer break was forced after
    /// consecutive rejects (hard loop stop).
    #[serde(default)]
    pub forced_break: bool,
    /// Cooldown staged via wrapup, in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_secs: Option<u64>,
    /// Consecutive reject/no-answer streak after this event.
    #[serde(default)]
    pub streak: u32,
}

impl AgentRejectOutcome {
    /// Server thought the agent was schedulable while the client refused —
    /// the state-drift signature.
    pub fn state_mismatch(&self) -> bool {
        self.restored_break.is_some() || self.forced_break
    }
}

/// Why an assignment failed to be picked up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignFailReason {
    /// The agent's UA answered 486 (Busy Here) — typically a client-side
    /// auto-reject while the agent is on a break.
    Rejected,
    /// The ring timed out without an answer.
    NoAnswer,
}

impl AssignFailReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            AssignFailReason::Rejected => "rejected_486",
            AssignFailReason::NoAnswer => "no_answer",
        }
    }
}

/// Instant "assigned but not answered" alert payload (486 reject or ring
/// timeout). Fired per event by the queue app through the addon alerting
/// plane; see `emit_assign_failed_alert`.
#[derive(Debug, Clone)]
pub struct AssignFailedAlert {
    pub call_id: String,
    pub queue_id: String,
    pub agent_id: String,
    pub attempt: u32,
    pub reason: AssignFailReason,
    /// Canonical SIP status of the failure (486 for rejects).
    pub sip_status: Option<u16>,
    /// Reject reconciliation details (absent for ring timeouts).
    pub outcome: Option<AgentRejectOutcome>,
}

/// Complete agent information stored in registry
#[derive(Debug, Clone)]
pub struct AgentRecord {
    pub agent_id: String,
    pub display_name: String,
    pub uri: String, // SIP URI for calling
    pub skills: Vec<String>,
    pub max_concurrency: u32,
    pub current_calls: u32,
    pub presence: PresenceState,
    pub last_state_change: Instant,
    pub total_calls_handled: u64,
    pub total_talk_time_secs: u64,
    pub last_call_end: Option<Instant>,
}

impl AgentRecord {
    /// Check if agent has capacity for new call
    pub fn has_capacity(&self) -> bool {
        self.current_calls < self.max_concurrency && self.presence.can_receive_calls()
    }

    /// Check if agent matches required skills
    pub fn has_skills(&self, required: &[String]) -> bool {
        if required.is_empty() {
            return true;
        }
        required.iter().all(|skill| self.skills.contains(skill))
    }

    /// Calculate idle time since last call
    pub fn idle_duration(&self) -> Duration {
        match self.last_call_end {
            Some(t) => t.elapsed(),
            None => Duration::from_secs(u64::MAX), // Never handled call = very idle
        }
    }
}

// ===================================================================
// Routing Strategy
// ===================================================================

/// Agent selection strategy for call distribution
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RoutingStrategy {
    /// Longest Idle Time - agent idle longest gets call first
    #[default]
    LongestIdle,
    /// Round Robin - distribute evenly across agents
    RoundRobin,
    /// Skill-based with priority (most skilled first)
    SkillBased,
    /// Least Calls Handled - agent with fewest calls gets priority
    LeastCalls,
    /// External - use RWI or Webhook for decision
    External,
}

impl RoutingStrategy {
    pub fn as_str(&self) -> &'static str {
        match self {
            RoutingStrategy::LongestIdle => "longest_idle",
            RoutingStrategy::RoundRobin => "round_robin",
            RoutingStrategy::SkillBased => "skill_based",
            RoutingStrategy::LeastCalls => "least_calls",
            RoutingStrategy::External => "external",
        }
    }
}

// ===================================================================
// Agent Registry Trait
// ===================================================================

/// Extract the user part of a SIP URI string (`sip:1002@host` → `1002`).
/// Tolerant of bare users and missing schemes — dial targets in configs and
/// CTI payloads arrive in both shapes.
fn dial_uri_user_part(uri: &str) -> Option<&str> {
    let without_params = uri.split(['?', ';']).next().unwrap_or(uri);
    let without_scheme = without_params
        .strip_prefix("sips:")
        .or_else(|| without_params.strip_prefix("sip:"))
        .unwrap_or(without_params);
    if without_scheme.is_empty() {
        return None;
    }
    // No `@` (bare user dial target, e.g. "1002"): the whole remainder IS
    // the user part.
    Some(without_scheme.rsplit_once('@').map_or(without_scheme, |(user, _)| user))
}

/// Core trait for agent registry implementations.
///
/// This trait abstracts over different storage backends (memory, database, HTTP API)
/// allowing the Queue and other components to work with any implementation.
#[async_trait]
pub trait AgentRegistry: Send + Sync {
    /// Backend-owned ringing limit; generic registries retain the route setting.
    fn agent_ring_timeout(&self) -> Option<Duration> {
        None
    }

    fn agent_ring_policy(&self) -> Option<AgentRingPolicy> {
        None
    }

    /// Register a new agent
    async fn register(
        &self,
        agent_id: String,
        display_name: String,
        uri: String,
        skills: Vec<String>,
        max_concurrency: u32,
    ) -> anyhow::Result<()>;

    /// Unregister an agent
    async fn unregister(&self, agent_id: &str) -> anyhow::Result<()>;

    /// Get agent by ID
    async fn get_agent(&self, agent_id: &str) -> Option<AgentRecord>;

    /// Resolve the agent record behind a dialed URI. The default scans
    /// `list_agents()`; backends with a URI index should override.
    async fn find_agent_by_uri(&self, uri: &str) -> Option<AgentRecord> {
        self.list_agents().await.into_iter().find(|a| a.uri == uri)
    }

    /// Resolve the agent record behind a **dialed target's user part**:
    /// canonical agent ID first, then a URI user-part scan — the SIP
    /// extension may differ from the agent ID (checklist-323:
    /// `sip:charlie@…` registered as `agent-charlie`), so an ID-only
    /// lookup silently misses those targets.
    async fn resolve_dial_target_agent(&self, user_part: &str) -> Option<AgentRecord> {
        if let Some(record) = self.get_agent(user_part).await {
            return Some(record);
        }
        self.list_agents()
            .await
            .into_iter()
            .find(|record| dial_uri_user_part(&record.uri) == Some(user_part))
    }

    /// dial-time exclusion (production 2026-11-16: consulted agents must not be dialed): transfer /
    /// consult dials must not ring an agent in break (Away) or after-call work
    /// (Wrapup) — the helpdesk requires the target to be dispatchable.
    /// Returns `Some(agent_id)` when the dial must be refused; non-agent
    /// targets and dispatchable targets return `None`.
    async fn unavailable_transfer_target(&self, user_part: &str) -> Option<String> {
        let record = self.resolve_dial_target_agent(user_part).await?;
        matches!(
            record.presence,
            PresenceState::Away(_) | PresenceState::Wrapup { .. }
        )
        .then_some(record.agent_id)
    }

    /// Side-effect-free existence probe for a custom transfer target scheme
    /// (e.g. `agent:<extension>`); default: not resolvable.
    async fn has_target(&self, target_uri: &str) -> bool {
        let _ = target_uri;
        false
    }

    /// List all agents
    async fn list_agents(&self) -> Vec<AgentRecord>;

    /// Update agent presence state
    async fn update_presence(&self, agent_id: &str, new_state: PresenceState)
    -> anyhow::Result<()>;

    /// Called when a dialled agent fails to answer within the ring timeout.
    /// Default policy releases the agent back to `Idle` — immediately
    /// schedulable again — so a call returning to the queue (wait retention)
    /// can re-offer to the same agent right away. Implementations may
    /// override to add a cooldown window (e.g. `no_answer_cooldown_secs`)
    /// or stats/webhooks.
    async fn note_agent_no_answer(&self, agent_id: &str, _call_id: &str) {
        let _ = self.update_presence(agent_id, PresenceState::Idle).await;
    }

    async fn note_agent_no_answer_with_policy(
        &self,
        agent_id: &str,
        call_id: &str,
        _policy: Option<&AgentRingPolicy>,
    ) {
        self.note_agent_no_answer(agent_id, call_id).await;
    }

    /// Called when an assigned agent actively REJECTED the offer (486 Busy
    /// Here) — a client-side readiness signal, unlike a mere ring timeout.
    ///
    /// Implementations treat the reject like a no-answer for scheduling
    /// (round exclusion + cooldown/streak) and additionally reconcile the
    /// server's presence view with what the client just declared by
    /// refusing: restore the pre-ring break the ring overwrote (memory
    /// capture or durable history reconstruction — heals the
    /// server-`idle`-vs-client-小休 drift that keeps re-dispatching into a
    /// 486 auto-reject loop), and force the automatic no-answer break after
    /// consecutive rejects. Returns the reconciliation outcome for the CDR
    /// trace and the assigned-not-answered alert.
    async fn note_agent_rejected(
        &self,
        agent_id: &str,
        call_id: &str,
        policy: Option<&AgentRingPolicy>,
    ) -> AgentRejectOutcome {
        self.note_agent_no_answer_with_policy(agent_id, call_id, policy)
            .await;
        AgentRejectOutcome::default()
    }

    /// Fire an instant "assigned but not answered" alert (486 reject or
    /// ring timeout) through the addon's alerting plane (webhook / RWI /
    /// metrics / alert history). Default: no alerting configured.
    async fn emit_assign_failed_alert(&self, _info: &AssignFailedAlert) {}

    async fn prepare_client_ring_offer(
        &self,
        _uri: &str,
        _call_id: &str,
        _policy: &AgentRingPolicy,
    ) -> Option<String> {
        None
    }

    async fn expire_client_ring_offer(&self, _uri: &str, _call_id: &str) {}

    /// Find available agents matching criteria
    async fn find_available_agents(&self, required_skills: &[String]) -> Vec<AgentRecord>;

    /// Agents currently holding a dispatch reservation for `call_id`
    /// (Ringing{call_id}). Used by the queue app at `on_enter` to ADOPT
    /// reservations made before the app started — without adoption, a caller
    /// abandoning before the first dial would leave the reserved agent
    /// stuck Ringing until the DB stale sweep (90s–1h) recovers it.
    async fn agents_ringing_for_call(&self, _call_id: &str) -> Vec<String> {
        Vec::new()
    }

    /// Select best agent using specified strategy
    async fn select_agent(
        &self,
        required_skills: &[String],
        strategy: RoutingStrategy,
    ) -> Option<AgentRecord>;

    /// Select best agent with an optional ACD policy hint.
    ///
    /// `call_id` identifies the call being routed; addon implementations use it
    /// to emit scheduling webhook events. Default implementation ignores policy
    /// and calls `select_agent`.
    async fn select_agent_with_policy(
        &self,
        required_skills: &[String],
        strategy: RoutingStrategy,
        _policy: Option<&str>,
        _call_id: &str,
    ) -> Option<AgentRecord> {
        self.select_agent(required_skills, strategy).await
    }

    /// Resolve a target URI to a list of agent URIs.
    /// This is a hook for addons (like CC) to implement custom routing logic.
    /// For example, a skill-group addon can resolve "skill-group:sales" to
    /// actual agent SIP URIs.
    ///
    /// Returns empty Vec if the URI is not recognized or cannot be resolved.
    async fn resolve_target(&self, target_uri: &str) -> Vec<String>;

    /// Whether this backend implements full skill-group dispatch semantics
    /// for `skill-group:{id}` targets: the cross-node strict-FIFO gate, ACD
    /// policy evaluation AND the `skill_group_*` scheduling announcements
    /// (candidates / assigned / queued). The CC adapter overrides this to
    /// `true`; plain registries (memory / test doubles) keep `false`, so the
    /// queue app falls back to the legacy `find_available_agents` listing —
    /// which understands no skill-group URIs and emits nothing.
    fn supports_skill_group_dispatch(&self) -> bool {
        false
    }

    /// Resolve target URI with an optional ACD policy hint.
    ///
    /// `call_id` identifies the call being routed; addon implementations use it
    /// to emit scheduling webhook events. Default implementation ignores policy
    /// and calls `resolve_target`.
    ///
    /// NOTE: this variant carries NO per-call priority — resolution behaves as
    /// priority 0. Queue callers must use [`Self::resolve_target_with_priority`]
    /// so inline-ACD queues and the cross-node FIFO gate see the real priority.
    async fn resolve_target_with_policy(
        &self,
        target_uri: &str,
        _policy: Option<&str>,
        _call_id: &str,
    ) -> Vec<String> {
        self.resolve_target(target_uri).await
    }

    /// Like [`Self::resolve_target_with_policy`] but also carries the caller's
    /// ACD queue priority (higher preempts earlier waiters; 0 = default).
    /// Default implementation ignores the priority and delegates, so
    /// registries without ACD support keep today's behavior unchanged.
    async fn resolve_target_with_priority(
        &self,
        target_uri: &str,
        policy: Option<&str>,
        call_id: &str,
        _priority: i32,
    ) -> Vec<String> {
        self.resolve_target_with_policy(target_uri, policy, call_id)
            .await
    }

    /// Resolve a retry round while excluding agents that already rang.
    /// Backends that reserve candidates or publish assignments must override
    /// this hook and exclude them before either side effect. The default
    /// preserves filtering for resolvers without reservation side effects.
    async fn resolve_target_with_exclusions(
        &self,
        target_uri: &str,
        policy: Option<&str>,
        call_id: &str,
        priority: i32,
        excluded_agent_ids: &[String],
    ) -> Vec<String> {
        let mut targets = self
            .resolve_target_with_priority(target_uri, policy, call_id, priority)
            .await;
        targets.retain(|uri| {
            let id = crate::models::call_record::extract_sip_username(uri)
                .unwrap_or_else(|| uri.to_string());
            !excluded_agent_ids.contains(&id)
        });
        targets
    }

    /// Like [`Self::select_agent_with_policy`] but also carries the caller's
    /// ACD queue priority (see [`Self::resolve_target_with_priority`]).
    /// Default implementation ignores the priority and delegates.
    async fn select_agent_with_priority(
        &self,
        required_skills: &[String],
        strategy: RoutingStrategy,
        policy: Option<&str>,
        call_id: &str,
        _priority: i32,
    ) -> Option<AgentRecord> {
        self.select_agent_with_policy(required_skills, strategy, policy, call_id)
            .await
    }

    /// Select while excluding caller/previous-offer identities. Backends
    /// with assignment or reservation side effects must filter before them.
    async fn select_agent_with_exclusions(
        &self,
        required_skills: &[String],
        strategy: RoutingStrategy,
        policy: Option<&str>,
        call_id: &str,
        priority: i32,
        excluded_agent_ids: &[String],
    ) -> Option<AgentRecord> {
        self.select_agent_with_priority(required_skills, strategy, policy, call_id, priority)
            .await
            .filter(|agent| !excluded_agent_ids.contains(&agent.agent_id))
    }

    /// Resolve the escalation plan for a queue target URI (e.g.
    /// `"skill-group:support"`): which skill groups to widen to, after how
    /// many queued seconds, and whether the widened set is scheduled fairly.
    ///
    /// Returns an empty plan by default (no escalation); the CC addon
    /// derives it from the skill group's `overflow_groups` and its ACD
    /// policy's `overflow.escalation_timeline`.
    async fn escalation_plan_for(
        &self,
        _target_uri: &str,
    ) -> crate::call::app::queue::EscalationPlan {
        crate::call::app::queue::EscalationPlan::default()
    }

    /// Load wait-retention parameters for a skill group: required skills,
    /// `max_wait_secs`, and poll/`retry_interval_secs`. Default: `None`.
    async fn skill_group_queue_config(
        &self,
        _skill_group_id: &str,
    ) -> Option<(Vec<String>, u64, u64)> {
        None
    }

    // ── Cross-node strict-FIFO dispatch gate ────────────────────────────
    //
    // The shared queue table (CC addon: `cc_acd_queue`) is the single
    // serialization point for dispatch order. A call may start dialing only
    // when no strictly-earlier UNCLAIMED waiter exists in the same skill
    // group. Claimed rows mean "dispatching" (ringing an agent) and do not
    // block later calls — this prevents head-of-line blocking when several
    // agents are idle at once. All four hooks default to pass-through so
    // non-CC registries keep today's behavior.

    /// Synchronously record the call as waiting in `queue_id` (the skill
    /// group id). MUST be idempotent (upsert). Called when the call enters
    /// wait retention so the gate is visible to every node before the first
    /// poll — the async event tap alone is lossy under backpressure.
    ///
    /// This is a VISIBILITY write, not an ordering hook: implementations must
    /// not gate it on dispatch-ordering knobs (`strict_fifo`), because the
    /// monitor's queued list, longest-wait alerts and 30s snapshots all read
    /// the row. Gating it left wait-retention calls invisible ("Talking" with
    /// 0 queued everywhere).
    async fn fifo_register_wait(
        &self,
        _queue_id: &str,
        _call_id: &str,
        _caller: &str,
        _priority: i32,
    ) {
    }

    /// FIFO gate. Auto-detects the caller's mode from the shared queue:
    /// the call's OWN waiting row present → peer mode (yield only to
    /// strictly-earlier waiters); absent → newcomer mode (yield only to
    /// waiters ranking strictly before the caller in dispatch order —
    /// same-tier joiners keep strict FIFO, higher-priority callers preempt).
    /// `priority` is the caller's ACD queue priority (newcomers have no row
    /// yet, so it must be supplied); ignored in peer mode (the row's own
    /// priority wins). Fails OPEN on DB errors / unregistered calls —
    /// ordering is best-effort fairness, never a dispatch blocker.
    /// `available_agents` counts only candidates eligible for this dispatch,
    /// so unrelated idle agents cannot bypass the waiting order.
    async fn fifo_allows_dispatch(
        &self,
        _queue_id: &str,
        _call_id: &str,
        _priority: i32,
        _available_agents: usize,
    ) -> bool {
        true
    }

    /// Mark the call as "dispatching" (starts ringing an agent). Claimed
    /// rows stop counting as waiters so later calls can take other idle
    /// agents. Best-effort: failure only costs ordering precision.
    async fn fifo_begin_dispatch(&self, _call_id: &str) {}

    /// Return to "waiting" after the dial episode failed (all agents rang
    /// without answer) — the row keeps its original `enqueued_at`, so the
    /// call keeps its queue position.
    async fn fifo_release_dispatch(&self, _call_id: &str) {}

    /// Resolve the escalation dial targets.
    ///
    /// - `include_primary = true` (Cumulative widening): the union of the
    ///   primary skill group (`primary_target_uri`, e.g.
    ///   `"skill-group:support"`) and the escalation groups (`add_group_ids`).
    /// - `include_primary = false` (Replace): the primary group STOPS
    ///   scheduling the call after escalation ("原组不可拾取") — only the
    ///   escalation groups' candidates are returned.
    ///
    /// When `fair` is set, addon implementations order the union with a
    /// round-robin discipline (the counter advances once per call) so
    /// successive calls rotate across all groups. The default implementation
    /// resolves each group independently and concatenates primary-first
    /// (primary included only when `include_primary`).
    async fn resolve_escalation_targets(
        &self,
        primary_target_uri: &str,
        add_group_ids: &[String],
        _call_id: &str,
        _fair: bool,
        include_primary: bool,
        excluded_agent_ids: &[String],
    ) -> Vec<String> {
        let mut uris = Vec::new();
        if include_primary {
            uris.extend(self.resolve_target(primary_target_uri).await);
        }
        for group in add_group_ids {
            uris.extend(self.resolve_target(&format!("skill-group:{group}")).await);
        }
        // Dedup preserving order — overlapping groups (an agent belonging to
        // both the primary and an escalation group) must be dialled once —
        // and drop the no-answer rotation exclusions so a single-call widen
        // never re-offers the agent that just failed.
        let mut seen = std::collections::HashSet::new();
        uris.retain(|uri| {
            let id = crate::models::call_record::extract_sip_username(uri)
                .unwrap_or_else(|| uri.to_string());
            !excluded_agent_ids.contains(&id) && seen.insert(uri.clone())
        });
        uris
    }

    /// Resolve escalation targets and report the skill group of the reserved head.
    /// Backends that return an unattributed union can leave the group absent.
    async fn resolve_escalation_targets_with_group(
        &self,
        primary_target_uri: &str,
        add_group_ids: &[String],
        call_id: &str,
        fair: bool,
        include_primary: bool,
        excluded_agent_ids: &[String],
    ) -> (Vec<String>, Option<String>) {
        let uris = self.resolve_escalation_targets(
            primary_target_uri, add_group_ids, call_id, fair, include_primary, excluded_agent_ids,
        ).await;
        let group = match add_group_ids {
            [group] if !include_primary && !uris.is_empty() => Some(group.clone()),
            _ => None,
        };
        (uris, group)
    }

    /// Release waiting depth when an app stops dispatching without a caller
    /// abandonment. A later confirmed hangup may still count as abandoned.
    async fn clear_queue_wait(&self, _call_id: &str) {}

    /// Notify the dispatcher that a queued call was abandoned by the caller
    /// before any agent answered. Default no-op; addon implementations (e.g. CC)
    /// use it to emit skill-group lifecycle events (`skill_group_call_abandoned`).
    /// `queue_id` is the generic queue name — addon implementations map it to
    /// their own resource identifiers. `skill_groups` carries ALL groups the
    /// call had been queued in (primary + overflow stages, join order) so the
    /// abandon event shows the full picture.
    async fn notify_call_abandoned(
        &self,
        _call_id: &str,
        _queue_id: &str,
        _waited_secs: u64,
        _skill_groups: &[String],
    ) {
    }

    /// `notify_call_abandoned` with the BUSINESS TIME of the abandonment —
    /// the caller's BYE instant as recorded by the runtime — so the emitted
    /// terminal reports when the hangup happened rather than when the
    /// cleanup got around to notifying (vendor review 2026-12-28: a
    /// late-stamped abandonment lost the downstream routing-point terminal).
    /// Backends that cannot carry it keep the plain notification.
    async fn notify_call_abandoned_at(
        &self,
        call_id: &str,
        queue_id: &str,
        waited_secs: u64,
        skill_groups: &[String],
        _occurred_at: Option<chrono::DateTime<chrono::Utc>>,
    ) {
        self.notify_call_abandoned(call_id, queue_id, waited_secs, skill_groups)
            .await
    }

    /// Notify the dispatcher that a queued call moved from one overflow /
    /// escalation skill group to the next (sequential rotation). Implementations
    /// keep waiting-depth accounting paired per group
    /// (dequeue `from_group`, enqueue `to_group`). Default no-op.
    async fn notify_group_switch(&self, _call_id: &str, _from_group: &str, _to_group: &str) {}

    /// Notify the dispatcher that a queued call exceeded its max wait time.
    /// Addon implementations use it to emit `skill_group_service_unavailable`.
    async fn notify_call_timeout(&self, _call_id: &str, _queue_id: &str, _waited_secs: u64) {}

    /// Notify the dispatcher that a dialled agent leg did not answer within
    /// the ring timeout (the queue will retry / re-queue). Addon
    /// implementations use it to emit `skill_group_agent_no_answer`
    /// (per-round retry analytics). `attempt` is the queue app's dial-round
    /// counter.
    async fn notify_agent_no_answer(
        &self,
        _call_id: &str,
        _queue_id: &str,
        _agent_id: &str,
        _attempt: u32,
        _leg_id: &str,
    ) {
    }

    /// Notify the dispatcher that a dialled agent leg REJECTED the call
    /// (486 busy; the queue re-dials the next candidate). Addon
    /// implementations use it to emit `skill_group_agent_rejected`
    /// (per-round retry analytics). `attempt` is the queue app's dial-round
    /// counter.
    async fn notify_agent_rejected(
        &self,
        _call_id: &str,
        _queue_id: &str,
        _agent_id: &str,
        _attempt: u32,
        _leg_id: &str,
    ) {
    }

    /// Notify the dispatcher that a queued call CONNECTED to an agent — the
    /// queue's success terminal. Addon implementations use it to emit
    /// `skill_group_agent_connected` + `skill_group_call_left{connected}`.
    async fn notify_call_connected(
        &self,
        _call_id: &str,
        _queue_id: &str,
        _agent_id: &str,
        _leg_id: &str,
        _wait_secs: u64,
    ) {
    }

    /// Notify the dispatcher that a queued call could not be serviced and a
    /// fallback action was executed. Addon implementations use it to emit
    /// `skill_group_service_unavailable`.
    async fn notify_call_fallback(
        &self,
        _call_id: &str,
        _queue_id: &str,
        _reason: &str,
        _action: &str,
    ) {
    }

    /// Release an agent state bound to `call_id` when the owning queue/call
    /// finishes without the agent having connected.
    ///
    /// Semantics (only when the agent's current state carries exactly this
    /// `call_id`):
    /// - `Ringing{call_id}` (unanswered reservation, e.g. caller abandoned
    ///   while the phone rang, originate failure, or a parallel leg cancelled
    ///   by another agent's answer) → Idle — the agent never answered and
    ///   never talked, so there is no after-call work: they become
    ///   schedulable again immediately (no wrapup, no cooldown).
    /// - `Busy{call_id}` (phantom busy, e.g. the agent rejected with 486 while
    ///   the call was served by another agent) → Wrapup — short unschedulable
    ///   (the backend starts its own wrapup timer when available), guaranteeing
    ///   recovery instead of being stuck Busy forever.
    ///
    /// Any other state is untouched (the agent's real call or manual state
    /// owns it). Returns `true` when a state change was applied.
    async fn release_call(&self, _agent_id: &str, _call_id: &str) -> bool {
        false
    }

    /// Atomically release only an unanswered Ringing reservation for this call.
    /// Unsupported backends leave state untouched; Busy must never be released here.
    async fn release_unanswered_reservation(&self, _agent_id: &str, _call_id: &str) -> bool {
        false
    }

    /// Self-heal: release locally-owned agents whose Ringing/Busy state is
    /// bound to a call that no longer exists (safety net for lost teardown
    /// events). Liveness is verified against the node-local registry.
    /// Returns the number of agents released.
    async fn reconcile_dead_call_bindings(&self) -> usize {
        0
    }
}

// ===================================================================
// Common helper functions
// ===================================================================

/// Select best agent from candidates using specified strategy
pub fn select_best_agent(
    mut candidates: Vec<AgentRecord>,
    strategy: RoutingStrategy,
    rr_counter: &mut u64,
) -> Option<AgentRecord> {
    if candidates.is_empty() {
        return None;
    }

    match strategy {
        RoutingStrategy::LongestIdle => {
            // Sort by idle duration (longest first)
            candidates.sort_by(|a, b| b.idle_duration().cmp(&a.idle_duration()));
            candidates.into_iter().next()
        }
        RoutingStrategy::RoundRobin => {
            let idx = (*rr_counter as usize) % candidates.len();
            *rr_counter += 1;
            Some(candidates.remove(idx))
        }
        RoutingStrategy::SkillBased => {
            // Sort by number of matching skills (most first)
            candidates.sort_by(|a, b| {
                let a_matches = a.skills.len();
                let b_matches = b.skills.len();
                b_matches.cmp(&a_matches)
            });
            candidates.into_iter().next()
        }
        RoutingStrategy::LeastCalls => {
            // Sort by total calls handled (least first)
            candidates.sort_by(|a, b| a.total_calls_handled.cmp(&b.total_calls_handled));
            candidates.into_iter().next()
        }
        RoutingStrategy::External => {
            // For external routing, return all candidates
            // External system will make the decision
            candidates.into_iter().next()
        }
    }
}

#[cfg(test)]
mod dial_target_gate_tests {
    //! dial-time exclusion gate primitives: dial-target resolution (canonical ID
    //! first, then the URI user-part scan for extension≠ID setups) and the
    //! Away/Wrapup refusal decision shared by the consult/REFER/transfer
    //! gates (production 2026-11-16, consulted agents must not be dialed).

    use super::*;
    use crate::call::app::agent_registry::MemoryRegistry;

    async fn registry_with_wrapup_away_and_idle() -> MemoryRegistry {
        let registry = MemoryRegistry::new();
        registry
            .register(
                "bob".into(),
                "Bob".into(),
                "sip:bob@127.0.0.1:5099".into(),
                vec![],
                1,
            )
            .await
            .unwrap();
        registry
            .update_presence("bob", PresenceState::Wrapup { call_id: None })
            .await
            .unwrap();
        registry
            .register(
                "agent-charlie".into(),
                "Charlie".into(),
                "sip:charlie@127.0.0.1:5098".into(),
                vec![],
                1,
            )
            .await
            .unwrap();
        registry
            .update_presence("agent-charlie", PresenceState::Away("lunch".into()))
            .await
            .unwrap();
        registry
            .register(
                "alice".into(),
                "Alice".into(),
                "sip:alice@127.0.0.1:5097".into(),
                vec![],
                1,
            )
            .await
            .unwrap();
        registry
            .update_presence("alice", PresenceState::Idle)
            .await
            .unwrap();
        registry
    }

    #[tokio::test]
    async fn resolve_dial_target_prefers_the_canonical_id() {
        let registry = registry_with_wrapup_away_and_idle().await;
        let record = registry
            .resolve_dial_target_agent("bob")
            .await
            .expect("canonical ID must resolve");
        assert_eq!(record.agent_id, "bob");
    }

    #[tokio::test]
    async fn resolve_dial_target_falls_back_to_the_uri_user_part() {
        let registry = registry_with_wrapup_away_and_idle().await;
        // checklist-323 shape: the dialed extension is NOT the agent ID —
        // an ID-only lookup silently missed those targets.
        let record = registry
            .resolve_dial_target_agent("charlie")
            .await
            .expect("URI user part must resolve to the canonical record");
        assert_eq!(record.agent_id, "agent-charlie");
    }

    #[tokio::test]
    async fn resolve_dial_target_misses_unknown_users() {
        let registry = registry_with_wrapup_away_and_idle().await;
        assert!(registry.resolve_dial_target_agent("zoe").await.is_none());
    }

    #[tokio::test]
    async fn unavailable_target_refuses_away_and_wrapup() {
        let registry = registry_with_wrapup_away_and_idle().await;
        assert_eq!(
            registry.unavailable_transfer_target("bob").await,
            Some("bob".to_string()),
            "wrapup target must be refused"
        );
        assert_eq!(
            registry.unavailable_transfer_target("charlie").await,
            Some("agent-charlie".to_string()),
            "away target must be refused via the URI user part (extension≠ID)"
        );
    }

    #[tokio::test]
    async fn unavailable_target_passes_dispatchable_and_non_agents() {
        let registry = registry_with_wrapup_away_and_idle().await;
        assert_eq!(
            registry.unavailable_transfer_target("alice").await,
            None,
            "idle (dispatchable) targets pass"
        );
        assert_eq!(
            registry.unavailable_transfer_target("zoe").await,
            None,
            "non-agent targets are not the gate's business"
        );
    }

    #[test]
    fn dial_uri_user_part_tolerates_config_shapes() {
        assert_eq!(dial_uri_user_part("sip:1002@host"), Some("1002"));
        assert_eq!(
            dial_uri_user_part("sips:1002@host;transport=tls"),
            Some("1002")
        );
        assert_eq!(dial_uri_user_part("1002@host"), Some("1002"));
        assert_eq!(dial_uri_user_part("1002"), Some("1002"));
        assert_eq!(
            dial_uri_user_part("sip:1002@host?Replaces=abc%40host"),
            Some("1002")
        );
    }
}
