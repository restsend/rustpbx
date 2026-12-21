//! Call-session lifecycle hooks.
//!
//! Any component that needs to react to call events (connected, held, ended, …)
//! can implement [`CallSessionHook`] and register it via
//! [`crate::proxy::server::SipServerBuilder::with_session_hook`].
//!
//! All callback methods have default no-op implementations so implementors
//! only override what they care about.

use crate::callrecord::CallRecordHangupReason;
use async_trait::async_trait;
use std::fmt;
use std::sync::Arc;

/// Forward-declare AppRuntime so the hook method can accept it without
/// creating a circular dependency at the module level.
use crate::call::runtime::AppRuntime;

/// Per-session typed extensions bag (like [`http::Extensions`]) wrapped in an
/// [`Arc`] so it can be cheaply cloned (all clones share the same bag).
/// Automatically cleaned up when the last reference is dropped (session ends).
///
/// Addons use this to pass typed data across [`CallSessionHook`] callbacks
/// without resorting to a global key-value store.
#[derive(Clone)]
pub struct SessionExtensions(pub Arc<parking_lot::RwLock<http::Extensions>>);

impl SessionExtensions {
    /// Create a new empty session extensions bag.
    pub fn new() -> Self {
        Self(Arc::new(parking_lot::RwLock::new(http::Extensions::new())))
    }

    /// Extension key of the session-level pinned agent id: planted at target
    /// resolution (queue/skill-group resolve, RWI originate) and updated when
    /// the connected leg is a validated agent. Shared write/read contract
    /// between core session flows and the CC addon.
    pub fn agent_attribution(&self) -> Option<String> {
        self.read()
            .get::<std::collections::HashMap<String, String>>()
            .and_then(|m| m.get(Self::AGENT_ATTRIBUTION_KEY).cloned())
            .filter(|s| !s.is_empty())
    }

    /// Whether an agent attribution has been planted.
    pub fn has_agent_attribution(&self) -> bool {
        self.read()
            .get::<std::collections::HashMap<String, String>>()
            .is_some_and(|m| m.contains_key(Self::AGENT_ATTRIBUTION_KEY))
    }

    /// Plant/update the pinned agent id.
    pub fn set_agent_attribution(&self, agent_id: &str) {
        let mut ext = self.write();
        if ext.get_mut::<std::collections::HashMap<String, String>>().is_none() {
            ext.insert(std::collections::HashMap::<String, String>::new());
        }
        ext.get_mut::<std::collections::HashMap<String, String>>()
            .expect("map inserted above")
            .insert(Self::AGENT_ATTRIBUTION_KEY.to_string(), agent_id.to_string());
    }

    /// The agent who answered and served this call, captured when a transfer
    /// hands the customer away (`clear_agent_attribution`). Unlike the live
    /// pin this key survives the hand-off so the end-of-call CDR stays
    /// attributed to the served agent instead of drifting to the transfer
    /// target (prd 2026-11-10: answered-by-agent calls lost their cc_calls
    /// row / it drifted to the target after a blind transfer).
    pub fn served_agent_attribution(&self) -> Option<String> {
        self.read()
            .get::<std::collections::HashMap<String, String>>()
            .and_then(|m| m.get(Self::SERVED_AGENT_KEY).cloned())
            .filter(|s| !s.is_empty())
    }

    /// Capture the served agent id (first writer wins for chained transfers).
    pub fn set_served_agent_attribution(&self, agent_id: &str) {
        let mut ext = self.write();
        if ext.get_mut::<std::collections::HashMap<String, String>>().is_none() {
            ext.insert(std::collections::HashMap::<String, String>::new());
        }
        ext.get_mut::<std::collections::HashMap<String, String>>()
            .expect("map inserted above")
            .entry(Self::SERVED_AGENT_KEY.to_string())
            .or_insert_with(|| agent_id.to_string());
    }
}

/// Storage key backing [`SessionExtensions::agent_attribution`].
impl SessionExtensions {
    pub const AGENT_ATTRIBUTION_KEY: &'static str = "resolved_agent_id";

    /// Storage key backing [`SessionExtensions::served_agent_attribution`].
    pub const SERVED_AGENT_KEY: &'static str = "served_agent_id";
}

/// A typed, addon-contributed RWI event enrichment section (payload part —
/// dyn-compatible). Implemented together with [`EventSectionSpec`], which
/// carries the static wire key.
pub trait EventSection: Send + Sync + 'static {
    /// Serialize this section's payload (the object nested under `KEY`).
    fn payload(&self) -> serde_json::Result<serde_json::Value>;
}

/// Static wire key for an [`EventSection`] — a separate trait so sections
/// stay `dyn`-storeable while the KEY remains a compile-time constant
/// resolved at the typed insertion point.
pub trait EventSectionSpec: EventSection {
    /// Top-level wire key for this section. Contract: snake_case, globally
    /// unique across all addons, and must not collide with the reserved
    /// context/payload keys ([`SessionExtensions::RESERVED_EVENT_KEYS`] —
    /// asserted on insert).
    const KEY: &'static str;
}

/// Container for all typed event sections on one extensions bag. Stored as
/// a single well-known typed entry so `http::Extensions` type-keying keeps
/// the addon API fully typed (`set_event_section::<MySection>`); the KEY →
/// section map lives behind an Arc because this `http` version's
/// `Extensions::insert` is `Clone`-bounded — replacing the entry clones the
/// handle, never the sections. All access happens under the bag's RwLock.
#[derive(Clone, Default)]
struct EventSections {
    map: std::sync::Arc<
        parking_lot::RwLock<std::collections::HashMap<&'static str, Box<dyn EventSection>>>,
    >,
}

/// Top-level payload/context keys an [`EventSectionSpec::KEY`] must never shadow
/// (flat context fields + gateway-injected fields + core envelope fields).
pub const RESERVED_EVENT_KEYS: &[&str] = &[
    "event_type",
    "call_id",
    "leg_id",
    "leg_role",
    "session_id",
    "caller",
    "callee",
    "caller_name",
    "callee_name",
    "direction",
    "trunk",
    "app_id",
    "routing_target",
    "agent_id",
    "agent_name",
    "queue_id",
    "root",
    "user_data",
    "node_ip",
    "client_ip",
    "recording_id",
    "transfer_source",
    "transfer_target",
];

impl SessionExtensions {
    /// Insert/replace a typed event section (addon API). The section rides
    /// every subsequent call-scoped event of this session under its KEY.
    ///
    /// # Panics (debug builds)
    /// Panics when `S::KEY` collides with a reserved context/payload key —
    /// a programmer error caught at development time (uniqueness across
    /// addons is each addon's own contract, covered by tests).
    pub fn set_event_section<S: EventSectionSpec>(&self, section: S) {
        debug_assert!(
            !RESERVED_EVENT_KEYS.contains(&S::KEY),
            "EventSection KEY {:?} collides with a reserved payload key",
            S::KEY
        );
        let mut ext = self.write();
        if ext.get_mut::<EventSections>().is_none() {
            ext.insert(EventSections::default());
        }
        let sections = ext
            .get_mut::<EventSections>()
            .expect("EventSections just inserted");
        sections.map.write().insert(S::KEY, Box::new(section));
    }

    /// Remove a typed event section by key (addon API).
    pub fn remove_event_section(&self, key: &'static str) {
        let mut ext = self.write();
        if let Some(sections) = ext.get_mut::<EventSections>() {
            sections.map.write().remove(key);
        }
    }

    /// Materialize all sections into `(KEY, JSON)` pairs (emission choke
    /// point). Sections whose payload fails to serialize are skipped with a
    /// warning — a broken addon section must never break event emission.
    pub fn event_sections(&self) -> Vec<(&'static str, serde_json::Value)> {
        let ext = self.read();
        let Some(sections) = ext.get::<EventSections>() else {
            return Vec::new();
        };
        sections
            .map
            .read()
            .iter()
            .filter_map(|(key, section)| match section.payload() {
                Ok(value) => Some((*key, value)),
                Err(e) => {
                    tracing::warn!(section = key, error = %e, "event section serialization failed");
                    None
                }
            })
            .collect()
    }
}

impl Default for SessionExtensions {
    fn default() -> Self {
        Self::new()
    }
}

impl std::ops::Deref for SessionExtensions {
    type Target = Arc<parking_lot::RwLock<http::Extensions>>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Originating agent state captured before a direct outbound INVITE is dialed.
/// Stored in session extensions so terminal hooks retain the producing state.
#[derive(Clone)]
pub struct OriginatingAgentSnapshot(pub crate::call::app::agent_registry::AgentRecord);

/// Core-normalized terminal `hangup_by` (`agent` / `caller` / `callee` /
/// `system` / `transfer` / `unknown`), computed once from the FIRST-BYE
/// dialog's actual leg role and inserted into the session extension bag
/// before `on_call_ended` hooks run. Addons (CC `cc_calls`) persist this
/// exact value instead of re-deriving the CC-centric
/// `CallRecordHangupReason::initiator()`, so every consumer surface (RWI
/// `call_hangup`, CDR metadata, `cc_calls`) agrees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizedHangupBy(pub String);

/// The peer's control ID that owns the shared CC reservation.
#[derive(Clone)]
/// Visible to the CC addon: the peer-delivery binding keys on this control
/// id (`agent_binding_session_id`).
pub struct PeerDispatchSessionId(pub String);

/// Active parent verified from the authenticated agent's occupied call.
#[derive(Clone)]
pub struct VerifiedConsultationParent {
    pub binding_session_id: String,
    pub root_session_id: String,
}

/// Lightweight context passed to every session-hook callback.
/// All fields are cheaply cloneable.
pub struct CallSessionContext {
    /// Unique session identifier (UUID string).
    pub session_id: String,
    /// Immutable lifetime of the leg that produced this callback, when known.
    pub leg_generation: Option<uuid::Uuid>,
    /// Root session id of the whole logical call (first INVITE Call-ID,
    /// inherited across transfers). `None` means this session is the root —
    /// resolve with `session_id`. See `call::uui` / RFC 7433 UUI.
    pub root_session_id: Option<String>,
    /// Control session that owns this session's IVR/queue visit on a split
    /// trunk re-entry (or the peer dispatch's). `None` for ordinary calls.
    pub routing_session_id: Option<String>,
    /// Original caller URI / number as it arrived.
    pub caller: String,
    /// Original callee URI / number as it arrived.
    pub callee: String,
    /// The callee URI that was actually connected (set after answer).
    pub connected_callee: Option<String>,
    /// Queue name if the call was routed through a queue.
    pub queue_name: Option<String>,
    /// Primary skill-group id when the queue dials a `skill-group:{id}`
    /// target. Skill-group configuration lookups (CSAT survey, wrapup,
    /// hold-music) must use this — the queue name is an unrelated label.
    pub skill_group_id: Option<String>,
    /// True when this logical call went through a transfer (inbound REFER
    /// blind transfer, consultative transfer / 3-way merge) before reaching
    /// the current leg. Post-call hooks suppress CSAT surveys on it.
    pub transferred: bool,
    /// Dial intent the *caller's own device* declared on the initial INVITE
    /// (RFC 7433 `User-to-User` `leg=` parameter — `consult` / `transfer`,
    /// see `call::uui`). Persisted into `cc_calls.leg_role` by the CC hook
    /// so agent today-metrics can keep these self-dialed sub-call legs out
    /// of the counters; it never shapes the call lifecycle.
    pub leg_role: Option<String>,
    /// §C2 单写者不变量（2026-11-01 定案）：每个 `cc_calls.call_id` 恰一个
    /// 统计写者 = **铸造该 id 的会话**（出生时盖章，见
    /// [`owns_statistics_at_birth`]）。收养者（Adopted，从 cluster peer 收到
    /// 既有 id 的腿实例）不落统计行——行由铸造者写，本实例只承载腿。
    /// `leg=` intent 数据不进统计层（留在 meta 服务事件/UI）。
    pub owns_statistics: bool,
    /// Call direction: `"inbound"` or `"outbound"`.
    pub direction: String,
    /// ISO-8601 timestamp when the session was created (before ringing).
    pub started_at: Option<String>,
    /// Per-session typed extensions bag (session cookie). Any addon can
    /// insert/read typed data here (e.g. `ctx.extensions.write().insert(MyData)`).
    /// Clones share the same underlying bag. Automatically cleaned up when the
    /// session ends.
    ///
    /// Routing-layer metadata (X-CRM-* / X-CC-* headers) is pre-populated as
    /// `HashMap<String, String>` — read via
    /// `ctx.extensions.read().get::<HashMap<String, String>>()`.
    pub extensions: SessionExtensions,
    /// The agent identity bound to the CALLBACK'S OWN leg, for legs whose
    /// agent differs from the session attribution: a customer-anchored blind
    /// transfer hands the SESSION attribution to the target only at the
    /// answer edge, while the target leg's ring/connect events and the
    /// transferor's departure must resolve to their own leg's agent.
    /// Terminal transfer-room callbacks carry the agent on the retained leg.
    /// `None` leaves identity resolution to the session attribution.
    pub leg_agent_id: Option<String>,
    /// Local tag of the session's connected callee dialog, when known —
    /// disambiguates receiver-row keys on in-session dispatches (`R5`):
    /// keyed rows must never ride the bare session id or the upsert would
    /// overwrite the root row.
    pub callee_local_tag: Option<String>,
    /// Local tag of the CONNECTING leg's dialog — plumbed by every
    /// `on_call_connected` call site so both invocation contexts of one
    /// connect (child-session + root-session) carry the SAME stable value.
    /// The R5/R9c receiver-row keys use this pair to distinguish "the same
    /// answer restamped" (same key — collapse) from "a genuine re-answer by
    /// a new dispatched leg" (new dialog tag — a new answer-session row;
    /// the transfer-in path re-dispatches to previous answerers by design,
    /// production 2026-11-26).
    pub connect_leg_tag: Option<String>,
}

impl CallSessionContext {
    /// Bind a callback to its producing leg without changing shared metadata.
    pub fn with_leg(mut self, leg: &crate::call::domain::Leg) -> Self {
        self.leg_generation = Some(leg.lifecycle_id);
        self
    }

    /// Logical-call correlation id: root session id when this leg is a child,
    /// otherwise this leg's own `session_id`.
    pub fn logical_session_id(&self) -> &str {
        self.root_session_id
            .as_deref()
            .unwrap_or(self.session_id.as_str())
    }
}

impl Clone for CallSessionContext {
    fn clone(&self) -> Self {
        Self {
            session_id: self.session_id.clone(),
            leg_generation: self.leg_generation,
            root_session_id: self.root_session_id.clone(),
            routing_session_id: self.routing_session_id.clone(),
            caller: self.caller.clone(),
            callee: self.callee.clone(),
            connected_callee: self.connected_callee.clone(),
            owns_statistics: self.owns_statistics,
            queue_name: self.queue_name.clone(),
            skill_group_id: self.skill_group_id.clone(),
            transferred: self.transferred,
            leg_role: self.leg_role.clone(),
            direction: self.direction.clone(),
            started_at: self.started_at.clone(),
            leg_agent_id: self.leg_agent_id.clone(),
            callee_local_tag: self.callee_local_tag.clone(),
            connect_leg_tag: self.connect_leg_tag.clone(),
            extensions: self.extensions.clone(),
        }
    }
}

impl fmt::Debug for CallSessionContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallSessionContext")
            .field("session_id", &self.session_id)
            .field("leg_generation", &self.leg_generation)
            .field("root_session_id", &self.root_session_id)
            .field("caller", &self.caller)
            .field("callee", &self.callee)
            .field("connected_callee", &self.connected_callee)
            .field("queue_name", &self.queue_name)
            .field("skill_group_id", &self.skill_group_id)
            .field("transferred", &self.transferred)
            .field("leg_role", &self.leg_role)
            .field("leg_agent_id", &self.leg_agent_id)
            .field("direction", &self.direction)
            .field("started_at", &self.started_at)
            .field("extensions", &"<http::Extensions>")
            .finish()
    }
}

/// Completion intent returned by [`CallSessionHook::on_app_exited`].
/// The session uses this to decide what post-exit actions to take.
pub struct IvrExecCompletion {
    /// If set, the session will unhold this leg (restore to sendrecv).
    pub unhold_leg: Option<LegId>,
    /// Policy resources acquired while resolving the application route.
    pub route_hints: Option<crate::config::DialplanHints>,
    /// If set, the session will send a SIP INFO to this leg with the given
    /// content-type and body.
    pub result_info: Option<SendInfoSpec>,
}

/// The blind-transfer commit stamped the IN-SESSION target leg's record
/// (the callee slot was reused — no successor session exists). Consumed at
/// end-of-call to write the receiving agent's own statistics row
/// (cc_calls + CDR), which would otherwise stay at zero: the single session
/// row is attributed to the transferor via served-agent semantics
/// (vendor review 2026-12-18 #2).
#[derive(Debug, Clone)]
pub struct TransferTargetAnswered {
    /// The target leg dialog's Call-ID — the receiving agent's row key.
    pub call_id: String,
    /// The receiving agent id.
    pub agent_id: String,
    /// Monotonic answer origin — her talk time is measured from here.
    pub answered_instant: std::time::Instant,
    /// Wall-clock answer time — the started_at of her CDR row.
    pub answered_at: chrono::DateTime<chrono::Utc>,
}

/// Accumulator for same-session transfer-target stamps — one statistics
/// row per stamped target (chained transfers no longer overwrite).
#[derive(Debug, Clone, Default)]
pub struct TransferTargetAnswers(pub Vec<TransferTargetAnswered>);

/// R9c (docs/reporting.md counting rules): a mid-call transfer to a queue
/// route (*81 feature code / routing point) re-dispatches IN-SESSION — the
/// receiving agent connects on the SAME session as a later leg (callee slot
/// swap), so her answer has no separate session to carry a row. The
/// connect-time stamp lands here (kept apart from
/// [`TransferTargetAnswers`]: that carrier flips the root-row arm to the
/// frozen served agent — the R3 keep-served contract — while the re-entry
/// session's root row must stay on the R2 answerer-priority arm; merging
/// the carriers would flip the first answerer's row on sequential-dispatch
/// rounds — mutation-verified 2026-12-21).
///
/// Key contract: the stamp key is the STABLE pair
/// `{logical_session_id}-{receiving_agent}`. The connect reaches the hook
/// once per context and the dispatched leg bridges into the adopted-root
/// session, so both invocations carry the same session id while the callee
/// dialog tag is transient (present while the leg is attached, gone on the
/// late invocation — live 2026-12-21: tag-shaped vs fallback keys produced
/// `…-UWNesTqF` and `…-reentry` duplicates). The gate replaces by key
/// under the extensions write lock, so dual invocations collapse to one
/// row; `persist_transfer_target_record` additionally dedups by call_id.
#[derive(Debug, Clone, Default)]
pub struct ReentryAnswerSessions(pub Vec<TransferTargetAnswered>);

/// The DIGEST-AUTHENTICATED identity of the endpoint that originated the
/// session's INVITE (proxy auth challenged and validated it). Present only
/// when the INVITE was actually challenged and authenticated — a PBX-
/// originated relay (dispatch leg / IVR hand-off) carries none, which is
/// exactly the distinguisher between the agent's own route-dialled outbound
/// (attribute the dialer) and a relayed leg whose From happens to name an
/// agent (do not) — vendor review R4, 2026-12-20.
#[derive(Debug, Clone)]
pub struct AuthenticatedCaller(pub String);

/// R5 (vendor counting table): a direct queue dial placed by an
/// authenticated registered agent (`*81` feature-code dispatch) whose
/// queue answered IN-SESSION. Carries the DIALER's agent id — the root
/// statistics row stays hers (outbound); the answering agent's row is
/// written from the connect-time [`TransferTargetAnswers`] stamp. Absent
/// on trunk-entry sessions (no authenticated identity) and transfer-in
/// entries (`transferred`) — those keep the R2 answerer-priority root row.
#[derive(Clone)]
pub struct QueueDispatchByAgentCaller(pub String);

/// Describes a SIP INFO request to be sent to a specific dialog.
pub struct SendInfoSpec {
    pub leg_id: LegId,
    pub content_type: String,
    pub body: Vec<u8>,
}

use crate::call::domain::LegId;

/// Observer trait for call-session lifecycle events.
///
/// Implementations must be `Send + Sync` so they can be stored in a shared
/// `Arc` and called from async tasks.
#[async_trait]
pub trait CallSessionHook: Send + Sync {
    /// Called when the callee starts ringing — any ringing-ish provisional
    /// response: 180 Ringing, or 183/180-with-SDP early media.
    ///
    /// `early_media` is `true` when the provisional response carried SDP
    /// (e.g. 183 Session Progress with early media) and `false` for a plain
    /// 180 Ringing without SDP.
    async fn on_call_ringing(&self, _ctx: &CallSessionContext, _early_media: bool) {}

    /// Called once both legs are connected (200 OK acknowledged by caller).
    async fn on_call_connected(&self, _ctx: &CallSessionContext) {}

    /// A leg rejected, timed out, or disconnected. Implementations may
    /// update their state and return a SIP INFO notification.
    async fn on_leg_failed(
        &self,
        _ctx: &CallSessionContext,
        _leg_id: &str,
        _reason: &str,
    ) -> Option<SendInfoSpec> {
        None
    }

    /// Called when a leg is put on hold (re-INVITE with `sendonly`/`inactive`).
    async fn on_call_held(&self, _ctx: &CallSessionContext, _leg_id: &str) {}

    /// Called when a previously held leg is retrieved.
    async fn on_call_unheld(&self, _ctx: &CallSessionContext, _leg_id: &str) {}

    /// Called at the very end of a session (during cleanup), regardless of how
    /// the call ended.  `duration_secs` is 0 for unanswered calls.
    async fn on_call_ended(
        &self,
        _ctx: &CallSessionContext,
        _reason: Option<&CallRecordHangupReason>,
        _duration_secs: u64,
    ) {
    }

    /// Called when the connected callee (agent) terminates while the caller
    /// is still connected.  Return `true` to suppress normal hangup — the
    /// hook takes over the caller session (e.g. starting a survey app).
    ///
    /// Fires *before* [`on_call_ended`] so the hook can transition the
    /// session to a new app before final cleanup.
    async fn on_agent_disconnected(
        &self,
        _ctx: &CallSessionContext,
        _app_runtime: &dyn AppRuntime,
    ) -> bool {
        false
    }

    /// Called after an application exits (CallApp event loop finished).
    /// Return an [`IvrExecCompletion`] to instruct the session to perform
    /// post-exit actions (unhold, send INFO result, etc.).
    ///
    /// The default implementation returns `None` (no action).
    async fn on_app_exited(
        &self,
        _ctx: &CallSessionContext,
        _app_execution_id: Option<u64>,
    ) -> Option<IvrExecCompletion> {
        None
    }
}


#[cfg(test)]
mod event_section_tests {
    use super::*;
    use serde_json::json;

    struct SampleSection {
        skill: String,
    }

    impl EventSection for SampleSection {
        fn payload(&self) -> serde_json::Result<serde_json::Value> {
            Ok(json!({"skill": self.skill}))
        }
    }

    impl EventSectionSpec for SampleSection {
        const KEY: &'static str = "ccsample";
    }

    /// Set → materialize → replace contract on the typed bag.
    #[test]
    fn sections_set_replace_materialize() {
        let ext = SessionExtensions::new();
        assert!(ext.event_sections().is_empty(), "no sections initially");

        ext.set_event_section(SampleSection { skill: "l1".into() });
        let sections = ext.event_sections();
        assert_eq!(sections, vec![("ccsample", json!({"skill": "l1"}))]);

        // Replace: same KEY, new payload.
        ext.set_event_section(SampleSection { skill: "l2".into() });
        assert_eq!(ext.event_sections(), vec![("ccsample", json!({"skill": "l2"}))]);

        ext.remove_event_section("ccsample");
        assert!(ext.event_sections().is_empty());
    }

    /// A section KEY colliding with a reserved payload key is a programmer
    /// error caught at development time.
    #[test]
    #[should_panic(expected = "collides with a reserved payload key")]
    fn reserved_key_collision_panics_in_debug() {
        struct Bad;
        impl EventSection for Bad {
            fn payload(&self) -> serde_json::Result<serde_json::Value> {
                Ok(json!({}))
            }
        }
        impl EventSectionSpec for Bad {
            const KEY: &'static str = "agent_id";
        }
        let ext = SessionExtensions::new();
        ext.set_event_section(Bad);
    }

    /// Sections survive the bag clones (Arc-shared), mirroring how the
    /// session hands the bag to hook contexts.
    #[test]
    fn sections_shared_across_bag_clones() {
        let ext = SessionExtensions::new();
        ext.set_event_section(SampleSection { skill: "l1".into() });
        let clone = ext.clone();
        assert_eq!(clone.event_sections(), ext.event_sections());
    }
}

/// §C2 单写者不变量（PRD s25 S5，2026-11-01 定案）：每个 `cc_calls.call_id`
/// 恰一个统计写者 = **铸造该 id 的会话**。
///
/// 出生事实判定（不引入新标记——全部由既有出生盖章字段推导）：
/// `from_peer && 已声明 leg intent && 继承的 root id 成为了本会话的
/// session_id` ⟺ 本会话**收养**了别人的 id（cluster child，Adopted）→
/// **不拥有**统计行（false），行由铸造者写。其余一切形态（普通两方呼叫、
/// 设备自拨 consult/transfer 腿、并行腿守卫退化为铸造新 id 的情形）→
/// **铸造者**（true），照常落行。
///
/// 返回值即 `CallSessionContext::owns_statistics`。
pub(crate) fn owns_statistics_at_birth(
    from_peer: bool,
    declared_role: Option<&str>,
    inherited_root: Option<&str>,
    session_id: &str,
) -> bool {
    !matches!(
        (from_peer, declared_role, inherited_root),
        (true, Some(_), Some(root)) if root == session_id
    )
}

#[cfg(test)]
mod owns_statistics_tests {
    use super::*;

    /// 出生事实判定矩阵：peer 收养（含 intent 各值）= Adopted；并行腿守卫
    /// （root 存活，id 铸造为全新）= Minted；非 peer（含设备自拨 consult/
    /// transfer 腿，走 dial_leg_role 信任缝）= Minted。
    #[test]
    fn ownership_at_birth_matrix() {
        // cluster peer 收养：session_id == 继承的 root。
        assert!(!owns_statistics_at_birth(true, Some("agent"), Some("root-x"), "root-x"));
        assert!(!owns_statistics_at_birth(true, Some("consult"), Some("root-x"), "root-x"));
        assert!(!owns_statistics_at_birth(true, Some("transfer"), Some("root-x"), "root-x"));

        // 并行腿守卫：peer 声明了 intent，但 root 已在本节点存活 → 收养退化为
        // 铸造全新 id（session_id != root）→ 铸造者。
        assert!(owns_statistics_at_birth(true, Some("agent"), Some("root-x"), "fresh-1"));

        // 非 peer（外部 INVITE 无法伪造 child 身份——信任缝）：即使带 Session-ID。
        assert!(owns_statistics_at_birth(false, Some("consult"), Some("root-x"), "root-x"));

        // peer 但未声明 leg intent（legacy 混版本）：不收养 → 铸造者。
        assert!(owns_statistics_at_birth(true, None, Some("root-x"), "root-x"));
    }
}
