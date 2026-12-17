use serde::{Deserialize, Serialize};

use crate::rwi::proto::EventCallContext;

/// Statically-declared event capabilities, declared by the `rwi_event!`
/// macro as a `const`. Carried through type-erasure on [`RwiEvent::kind`]
/// and used by the gateway instead of runtime string matching on
/// `event_type` — the dispatch categories cannot drift out of sync with
/// the event definitions.
///
/// bitflags-style API: compose with `|` at runtime (`EventKind::LIFECYCLE
/// | EventKind::TRANSFER`), test with [`Self::contains`] /
/// [`Self::intersects`].
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct EventKind(u8);

impl EventKind {
    /// No dispatch category — the default for events the gateway treats
    /// uniformly (no identity snapshot, no DTMF tap, no transfer handling).
    pub const EMPTY: Self = Self(0);
    /// Call-lifecycle events covered by the recording-identity snapshot
    /// (`call_created/ringing/answered/hangup/held/unheld/transferred`).
    pub const LIFECYCLE: Self = Self(1 << 0);
    /// DTMF digit events (feed the DTMF collect taps in dispatch).
    pub const DTMF: Self = Self(1 << 1);
    /// Transfer-flow events (transfer-source snapshot + target
    /// normalization at enrichment).
    pub const TRANSFER: Self = Self(1 << 2);
    /// Every defined category — exhaustiveness guard for contract tests.
    pub const ALL: Self = Self(Self::LIFECYCLE.0 | Self::DTMF.0 | Self::TRANSFER.0);

    /// `self` carries every category in `other`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// `self` and `other` share at least one category.
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl std::ops::BitOr for EventKind {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for EventKind {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl std::fmt::Debug for EventKind {
    /// Renders the defined flag names, bitflags-style: `EventKind(LIFECYCLE | TRANSFER)`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EventKind(")?;
        let mut first = true;
        for (bit, name) in [
            (Self::LIFECYCLE.0, "LIFECYCLE"),
            (Self::DTMF.0, "DTMF"),
            (Self::TRANSFER.0, "TRANSFER"),
        ] {
            if self.0 & bit == bit {
                if !first {
                    f.write_str(" | ")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        if first {
            f.write_str("EMPTY")?;
        }
        f.write_str(")")
    }
}

/// Typed extraction of the event's own dispatch/enrichment-relevant fields.
/// Built once by [`RwiEventSpec::event_meta`] (macro `fields:` shape), so
/// the gateway's hot path never reads payload keys — a lift naming a field
/// the struct doesn't have is a compile error at the declaring call site.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EventMeta {
    /// Leg attribution carried by leg-scoped events.
    pub leg_id: Option<String>,
    /// Agent attribution field (call_* events).
    pub agent_id: Option<String>,
    /// Transfer target (call_transferred).
    pub transfer_target: Option<String>,
    /// Agent id inside the transfer source (call_transferred).
    pub transfer_source_agent: Option<String>,
    /// DTMF digit (dtmf events) for the collect-tap feed.
    pub dtmf_digit: Option<char>,
    /// The payload's transfer-source object is authoritative — either the
    /// event declared its own (call_transferred) or the identity snapshot
    /// already merged/synthesized one. The meta merge must not touch it.
    pub has_transfer_source: bool,
    /// Set when the recording-identity snapshot stamped the payload — the
    /// static re-entry guard replacing the historical `payload.get` probe.
    pub has_recording_id: bool,
}

/// Type-erased RWI event for gateway dispatching.
/// No enum, no match — just fields. Everything past this point is polymorphic.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RwiEvent {
    pub event_type: &'static str,
    /// Static capability category copied from `E::KIND` at construction —
    /// the gateway's dispatch basis (never serialized onto the wire).
    #[serde(skip)]
    pub kind: EventKind,
    /// Typed field extraction (leg_id/agent_id/…) — the gateway reads these
    /// instead of payload keys (never serialized onto the wire).
    #[serde(skip)]
    pub meta: EventMeta,
    pub call_id: Option<String>,
    pub payload: serde_json::Value,
}

/// Statically-shaped wire envelope: `event_type` is part of the serialized
/// TYPE (declared once next to the spec), produced by a single
/// `serde_json::to_value` pass — no post-serialization payload patching.
#[derive(Serialize)]
struct EventEnvelope<'a, E: Serialize + ?Sized> {
    event_type: &'static str,
    #[serde(flatten)]
    spec: &'a E,
}

impl RwiEvent {
    /// Build from a typed RwiEventSpec. If context provided, merge it into payload.
    pub fn from_spec<E: RwiEventSpec>(event: &E, ctx: Option<&EventCallContext>) -> Self {
        let payload = serde_json::to_value(EventEnvelope {
            event_type: E::TYPE,
            spec: event,
        })
        .expect("RwiEventSpec is a plain struct; serialization cannot fail");
        let payload = match payload {
            serde_json::Value::Object(map) => map,
            other => unreachable!("event envelope must serialize to a JSON object, got: {other:?}"),
        };
        let mut payload = payload;
        merge_event_context(&mut payload, ctx);
        RwiEvent {
            event_type: E::TYPE,
            kind: E::KIND,
            meta: event.event_meta(),
            call_id: event.call_id().map(str::to_owned),
            payload: serde_json::Value::Object(payload),
        }
    }
}

/// Merge call-context fields into a payload object. Static per-field pass:
/// every known field is inserted only when absent (the event's own field
/// wins), `None` context fields are skipped, and addon sections merge under
/// their reserved top-level key. Field additions to `EventCallContext` must
/// extend this list — the wire contract tests catch a missing field.
pub fn merge_event_context(
    payload: &mut serde_json::Map<String, serde_json::Value>,
    ctx: Option<&EventCallContext>,
) {
    let Some(ctx) = ctx else { return };
    let put = |map: &mut serde_json::Map<String, serde_json::Value>,
                   key: &'static str,
                   value: Option<serde_json::Value>| {
        if let Some(value) = value {
            // Identity pairing (2026-12-08 vendor contract): an event that
            // names its own `agent_id` must never inherit ANOTHER agent's
            // `agent_name` from the call context — the name stays absent
            // instead (the consumer requires same-person or blank). The
            // consultation origin events carry the chairman's id while the
            // consult session's context has already moved to the consulted
            // agent. Field order guarantees `agent_id` is decided first.
            if key == "agent_name" {
                let event_agent = map
                    .get("agent_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                let ctx_agent = ctx.agent_id.as_deref();
                if matches!(
                    (event_agent, ctx_agent),
                    (Some(a), Some(c)) if a != c
                ) {
                    return;
                }
            }
            map.entry(key.to_string()).or_insert(value);
        }
    };
    put(payload, "session_id", ctx.session_id.clone().map(serde_json::Value::String));
    // Control session of a split trunk re-entry (present only when the visit
    // runs on a session distinct from its trusted business root).
    put(
        payload,
        "routing_session_id",
        ctx.routing_session_id.clone().map(serde_json::Value::String),
    );
    put(
        payload,
        "consult_parent_session_id",
        ctx.consult_parent_session_id.clone().map(serde_json::Value::String),
    );
    put(
        payload,
        "consult_session_id",
        ctx.consult_session_id.clone().map(serde_json::Value::String),
    );
    put(payload, "caller", ctx.caller.clone().map(serde_json::Value::String));
    put(payload, "callee", ctx.callee.clone().map(serde_json::Value::String));
    put(payload, "caller_name", ctx.caller_name.clone().map(serde_json::Value::String));
    put(payload, "callee_name", ctx.callee_name.clone().map(serde_json::Value::String));
    put(payload, "direction", ctx.direction.clone().map(serde_json::Value::String));
    put(payload, "trunk", ctx.trunk.clone().map(serde_json::Value::String));
    put(payload, "app_id", ctx.app_id.clone().map(serde_json::Value::String));
    put(
        payload,
        "routing_target",
        ctx.routing_target.clone().map(serde_json::Value::String),
    );
    put(payload, "agent_id", ctx.agent_id.clone().map(serde_json::Value::String));
    put(payload, "agent_name", ctx.agent_name.clone().map(serde_json::Value::String));
    put(payload, "queue_id", ctx.queue_id.clone().map(serde_json::Value::String));
    if let Some(root) = ctx.root.clone() {
        put(payload, "root", Some(serde_json::json!(root)));
    }
    for (key, val) in ctx.sections.clone() {
        payload.entry(key).or_insert(val);
    }
}

/// Trait for typed event structs. Each event type implements this.
pub trait RwiEventSpec: Serialize {
    const TYPE: &'static str;
    /// Static dispatch category (see [`EventKind`]) — declared next to TYPE
    /// so the gateway never string-matches on `event_type`.
    const KIND: EventKind;
    fn call_id(&self) -> Option<&str>;
    /// Typed field extraction for the gateway (macro `fields:` shape).
    /// `Default` = the event exposes no lifted fields.
    fn event_meta(&self) -> EventMeta {
        EventMeta::default()
    }
}

/// Build a flat payload from a spec, optionally enriched with context.
#[cfg(test)]
pub fn to_flat_payload<E: RwiEventSpec>(
    event: &E,
    ctx: Option<&EventCallContext>,
) -> serde_json::Value {
    RwiEvent::from_spec(event, ctx).payload
}

/// Macro to generate `RwiEventSpec` impls. Shapes:
///
/// * `rwi_event!(Ty, "type")` — default: `call_id: String` field, no kind.
/// * `rwi_event!(Ty, "type", none)` — the event has no call id.
/// * `rwi_event!(Ty, "type", field: f)` — a required `f: String` field is
///   the call id (serialized under its own name).
/// * `rwi_event!(Ty, "type", option: f)` — an `f: Option<String>` field is
///   the call id.
/// * Any shape may append `, kind: flag [| flag]` to declare static dispatch
///   categories (`kind: lifecycle | transfer` — composed const-wide, see
///   [`EventKind`]).
macro_rules! rwi_kind {
    (empty)     => { EventKind::EMPTY };
    (lifecycle) => { EventKind::LIFECYCLE };
    (dtmf)      => { EventKind::DTMF };
    (transfer)  => { EventKind::TRANSFER };
}

/// Lift tokens → typed field extraction statements. Both idents come from
/// the caller's hygiene context (`meta` is the local accumulator, `spec`
/// the event reference), and the field name is compile-checked against the
/// declaring struct.
macro_rules! rwi_lift {
    ($meta:ident, $spec:ident, leg_id) => { $meta.leg_id = $spec.leg_id.clone().into(); };
    ($meta:ident, $spec:ident, agent_id) => { $meta.agent_id = $spec.agent_id.clone(); };
    ($meta:ident, $spec:ident, transfer_target) => { $meta.transfer_target = $spec.transfer_target.clone(); };
    ($meta:ident, $spec:ident, transfer_source) => {
        $meta.has_transfer_source = $spec.transfer_source.is_some();
        $meta.transfer_source_agent = $spec
            .transfer_source
            .as_ref()
            .and_then(|s| s.agent_id.clone())
            .filter(|id| !id.is_empty());
    };
    ($meta:ident, $spec:ident, digit) => { $meta.dtmf_digit = $spec.digit.chars().next(); };
}

/// Static declaration of one RWI event spec: `TYPE` + `KIND` + the
/// `call_id()` shape + typed field lifts, all compile-checked.
///
/// Shapes (call-id resolution):
/// * `rwi_event!(Ty, "type")` — default: `call_id: String` field.
/// * `rwi_event!(Ty, "type", none)` — the event has no call id.
/// * `rwi_event!(Ty, "type", field: f)` — a required `f: String` field is
///   the call id (serialized under its own name).
/// * `rwi_event!(Ty, "type", option: f)` — an `f: Option<String>` field is
///   the call id.
///
/// Optional modifiers (before the shape keyword): `kind: flag [| flag]`
/// declares static dispatch categories; `fields: lift [| lift]` declares
/// typed field lifts for the gateway.
macro_rules! rwi_event {
    ($ty:ident, $type:literal) => {
        rwi_event!(@impl $ty, $type, kind: [empty], fields: [], shape: [call_id]);
    };
    ($ty:ident, $type:literal, kind: $($flag:ident)|+) => {
        rwi_event!(@impl $ty, $type, kind: [$($flag)|+], fields: [], shape: [call_id]);
    };
    ($ty:ident, $type:literal, fields: $($lift:ident)|+) => {
        rwi_event!(@impl $ty, $type, kind: [empty], fields: [$($lift)|+], shape: [call_id]);
    };
    ($ty:ident, $type:literal, kind: $($flag:ident)|+, fields: $($lift:ident)|+) => {
        rwi_event!(@impl $ty, $type, kind: [$($flag)|+], fields: [$($lift)|+], shape: [call_id]);
    };
    ($ty:ident, $type:literal, none) => {
        rwi_event!(@impl $ty, $type, kind: [empty], fields: [], shape: [none]);
    };
    ($ty:ident, $type:literal, none, kind: $($flag:ident)|+) => {
        rwi_event!(@impl $ty, $type, kind: [$($flag)|+], fields: [], shape: [none]);
    };
    ($ty:ident, $type:literal, none, fields: $($lift:ident)|+) => {
        rwi_event!(@impl $ty, $type, kind: [empty], fields: [$($lift)|+], shape: [none]);
    };
    ($ty:ident, $type:literal, none, kind: $($flag:ident)|+, fields: $($lift:ident)|+) => {
        rwi_event!(@impl $ty, $type, kind: [$($flag)|+], fields: [$($lift)|+], shape: [none]);
    };
    ($ty:ident, $type:literal, field: $field:ident) => {
        rwi_event!(@impl $ty, $type, kind: [empty], fields: [], shape: [call $field]);
    };
    ($ty:ident, $type:literal, field: $field:ident, kind: $($flag:ident)|+) => {
        rwi_event!(@impl $ty, $type, kind: [$($flag)|+], fields: [], shape: [call $field]);
    };
    ($ty:ident, $type:literal, field: $field:ident, fields: $($lift:ident)|+) => {
        rwi_event!(@impl $ty, $type, kind: [empty], fields: [$($lift)|+], shape: [call $field]);
    };
    ($ty:ident, $type:literal, field: $field:ident, kind: $($flag:ident)|+, fields: $($lift:ident)|+) => {
        rwi_event!(@impl $ty, $type, kind: [$($flag)|+], fields: [$($lift)|+], shape: [call $field]);
    };
    ($ty:ident, $type:literal, option: $field:ident) => {
        rwi_event!(@impl $ty, $type, kind: [empty], fields: [], shape: [opt $field]);
    };
    ($ty:ident, $type:literal, option: $field:ident, kind: $($flag:ident)|+) => {
        rwi_event!(@impl $ty, $type, kind: [$($flag)|+], fields: [], shape: [opt $field]);
    };
    ($ty:ident, $type:literal, option: $field:ident, fields: $($lift:ident)|+) => {
        rwi_event!(@impl $ty, $type, kind: [empty], fields: [$($lift)|+], shape: [opt $field]);
    };
    ($ty:ident, $type:literal, option: $field:ident, kind: $($flag:ident)|+, fields: $($lift:ident)|+) => {
        rwi_event!(@impl $ty, $type, kind: [$($flag)|+], fields: [$($lift)|+], shape: [opt $field]);
    };
    // Internal: one impl generator. The kind list composes const-wide by
    // OR-ing raw bits (primitive ops are const-evaluable; the `|` operator
    // trait is not). `self` appears only inside the generated method bodies.
    (@impl $ty:ident, $type:literal, kind: [$($flag:ident)|*], fields: [$($lift:ident)|*], shape: [$($shape:tt)+]) => {
        impl RwiEventSpec for $ty {
            const TYPE: &'static str = $type;
            const KIND: EventKind = rwi_event!(@kind_bits [$($flag)|*]);
            rwi_event!(@shape_fn [$($shape)+]);
            rwi_event!(@meta_fn [$($lift)|*]);
        }
    };
    (@kind_bits []) => { EventKind::EMPTY };
    (@kind_bits [$($flag:ident)|+]) => { EventKind($(rwi_kind!($flag).0)|+) };
    (@shape_fn [call_id]) => {
        fn call_id(&self) -> Option<&str> {
            Some(&self.call_id)
        }
    };
    (@shape_fn [none]) => {
        fn call_id(&self) -> Option<&str> {
            None
        }
    };
    (@shape_fn [call $field:ident]) => {
        fn call_id(&self) -> Option<&str> {
            Some(&self.$field)
        }
    };
    (@shape_fn [opt $field:ident]) => {
        fn call_id(&self) -> Option<&str> {
            self.$field.as_deref()
        }
    };
    (@meta_fn []) => {
        fn event_meta(&self) -> EventMeta {
            EventMeta::default()
        }
    };
    (@meta_fn [$($lift:ident)|+]) => {
        fn event_meta(&self) -> EventMeta {
            let mut meta = EventMeta::default();
            $(rwi_lift!(meta, self, $lift);)+
            meta
        }
    };
}

/// Static registry of every RWI event type string — the single source of
/// truth for the uniqueness / naming-format contract tests. Keep in sync
/// with the `rwi_event!` invocations below (the test below fails on drift).
pub const EVENT_TYPES: &[&str] = &[
    CallAnswered::TYPE,
    CallBridged::TYPE,
    CallBusy::TYPE,
    CallCreated::TYPE,
    CallError::TYPE,
    CallHangup::TYPE,
    CallHeld::TYPE,
    CallNoAnswer::TYPE,
    CallRinging::TYPE,
    CallTransferAccepted::TYPE,
    CallTransferFailed::TYPE,
    CallTransferred::TYPE,
    CallUnbridged::TYPE,
    CallUnheld::TYPE,
    CallUserDataUpdated::TYPE,
    ConferenceAuthResult::TYPE,
    ConferenceCreated::TYPE,
    ConferenceDestroyed::TYPE,
    ConferenceEndedByHost::TYPE,
    ConferenceError::TYPE,
    ConferenceJoined::TYPE,
    ConferenceLeft::TYPE,
    ConferenceMemberJoined::TYPE,
    ConferenceMemberLeft::TYPE,
    ConferenceMemberMuted::TYPE,
    ConferenceMemberUnmuted::TYPE,
    ConferenceMergeFailed::TYPE,
    ConferenceMergeRequested::TYPE,
    ConferenceMerged::TYPE,
    ConferenceSeatReplaceFailed::TYPE,
    ConferenceSeatReplaceStarted::TYPE,
    ConferenceSeatReplaceSucceeded::TYPE,
    ConsultSwitched::TYPE,
    DbWriteFailed::TYPE,
    Dtmf::TYPE,
    DtmfCollected::TYPE,
    DtmfCollectionTimeout::TYPE,
    IvrFlowCompleted::TYPE,
    IvrNodeEntered::TYPE,
    IvrNodeExited::TYPE,
    IvrStepTrace::TYPE,
    MediaHoldStarted::TYPE,
    MediaHoldStopped::TYPE,
    MediaPlayFinished::TYPE,
    MediaPlayStarted::TYPE,
    MediaRingbackPassthroughStarted::TYPE,
    QueueAgentConnected::TYPE,
    QueueAgentNoAnswer::TYPE,
    QueueAgentOffered::TYPE,
    QueueAgentRejected::TYPE,
    QueueCallbackRequested::TYPE,
    QueueCandidatesFound::TYPE,
    QueueFallbackExecuted::TYPE,
    QueueJoined::TYPE,
    QueueLeft::TYPE,
    QueueOverflowJoined::TYPE,
    QueuePositionChanged::TYPE,
    QueueWaitTimeout::TYPE,
    RealtimeEvent::TYPE,
    RecordEnd::TYPE,
    RecordPaused::TYPE,
    RecordResumed::TYPE,
    RecordStarted::TYPE,
    RecordStopped::TYPE,
    RecordingMetadataAvailable::TYPE,
    SipMessageReceived::TYPE,
    SipNotifyReceived::TYPE,
    SupervisorBargeStarted::TYPE,
    SupervisorListenStarted::TYPE,
    SupervisorModeStopped::TYPE,
    SupervisorTakeoverStarted::TYPE,
    SupervisorWhisperStarted::TYPE,
    TranscriptEnded::TYPE,
    TranscriptError::TYPE,
    TranscriptFinal::TYPE,
    TranscriptSegmentEvent::TYPE,
    TranscriptStarted::TYPE,
];

// ═══════════════════════════════════════════════════════════════════════
// Core event structs — Bucket A uses the rwi_event! macro.
// Special cases with different field names maintain manual impls.
// ═══════════════════════════════════════════════════════════════════════

/// A call was created and entered the dialing (calling) phase — emitted for
/// inbound INVITEs and API originates alike. Direction is not part of the
/// struct: it is injected via `EventCallContext.direction` enrichment.
#[derive(Debug, Clone, Serialize)]
pub struct CallCreated {
    /// The leg the call was created for: the caller leg of an inbound session
    /// (`"caller"`), the outgoing INVITE leg of an API originate (`leg_id`
    /// `None`, `leg_role` `"caller"` — no leg registry entry exists
    /// pre-answer). Child-leg sessions (a cluster peer dispatched a queue
    /// agent / consult / transfer leg to this node) emit no `call_created`
    /// at all — the dispatching node already announced the logical call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_id: Option<String>,
    /// `caller` | `callee` | `agent` | `consult` | `transfer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
    pub call_id: String,
    pub context: String,
    pub caller: String,
    pub callee: String,
    pub trunk: Option<String>,
    /// Every SIP header of the request that created the call, minus the
    /// transport/dialog headers with typed representations (Via, Call-ID,
    /// CSeq, Content-Length/Type, From, To, User-Agent, Allow, Max-Forwards).
    /// Route-injected headers replace same-name entries (case-insensitive).
    /// Populated on every production emission point (inbound INVITE, RWI app,
    /// API originate — extracted from the actual outgoing INVITE).
    #[serde(default)]
    pub sip_headers: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub caller_name: Option<String>,
    #[serde(default)]
    pub callee_name: Option<String>,
    #[serde(default)]
    pub called_phone: Option<String>,
    #[serde(default)]
    pub app_id: Option<String>,
    #[serde(default)]
    pub routing_target: Option<String>,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub routing_path: Option<Vec<String>>,
}
rwi_event!(CallCreated, "call_created", kind: lifecycle, fields: leg_id);

#[derive(Debug, Clone, Serialize)]
pub struct CallRinging {
    /// Present for an individual leg event; absent for a session event.
    /// Per-leg events fire for every registered leg's ring transition
    /// (queue-dispatched agent, consult target, …) AND for the originate
    /// A dialog: the outgoing INVITE leg (`"caller"`) emits its own ringing
    /// on ring-state change (first provisional, then the upgrade to early
    /// media), so an API/CTI outbound carries the same leg-level contract as
    /// inbound flows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_id: Option<String>,
    /// `agent` | `consult` | `transfer` — present on leg events and on the
    /// session events of a child-leg session (a cluster peer dispatched the
    /// leg to this node). `agent` identifies the CC agent leg (queue
    /// dispatch, consult to a registered agent, agent-initiated call).
    ///
    /// Multiple `call_ringing` per call are the per-leg contract: every
    /// agent attempt (sequential re-dial, escalation stage, parallel fork)
    /// rings its own leg. After a blind/REFER transfer the departing agent's
    /// attribution is cleared — the replacement target's ringing does not
    /// inherit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
    pub call_id: String,
    /// `true` when the ringing provisional response carried SDP (183 Session
    /// Progress or 180 with SDP — early media), `false` for a plain 180
    /// Ringing. Emitted once per provisional response; consumers tell
    /// ringback from early media by this flag instead of a separate event.
    #[serde(default)]
    pub early_media: bool,
    /// Agent attribution pinned on the ringing LEG event before the INVITE;
    /// session-level events leave it `None` (call-meta enrichment).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Display name, only when it unambiguously belongs to `agent_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
}
rwi_event!(CallRinging, "call_ringing", kind: lifecycle, fields: leg_id | agent_id);

/// A call leg ANSWERED. Emitted per leg — every leg answer (caller pickup,
/// direct-answer callee, queue-dispatched agent, consult / transfer target)
/// carries its own `leg_id` + `leg_role`.
///
/// A session-scoped duplicate (`leg_id: None`) is emitted at most once per
/// call at the agent / remote connect moment. **Deprecated**: it will be
/// removed in the next version — consume the leg-level events and drop the
/// session-scoped one. Child-leg sessions (a cluster peer dispatched the leg
/// to this node) never emit the session-scoped duplicate; their leg-level
/// event carries the leg.
#[derive(Debug, Clone, Serialize)]
pub struct CallAnswered {
    /// The leg that answered — emitted for EVERY leg answer: the caller
    /// pickup under a queue/IVR app (`"caller"`), a direct-answer callee,
    /// a queue-dispatched agent leg (`"agent"`), consult / transfer targets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_id: Option<String>,
    /// `agent` | `consult` | `transfer` | `caller` | `callee` — the leg's own
    /// role, same semantics as `call_ringing` / `call_hangup` leg events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
    pub call_id: String,
}
rwi_event!(CallAnswered, "call_answered", kind: lifecycle, fields: leg_id);

/// The lifecycle owner whose termination a hangup reports.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CallHangupScope {
    /// The root session ends the logical call.
    Call,
    /// A leg or a cluster-dispatched child session ends.
    Leg,
}

#[derive(Debug, Clone, Serialize)]
pub struct CallHangup {
    /// Explicit lifecycle scope; independent of optional leg attribution.
    pub scope: CallHangupScope,
    /// Present for an individual leg event; absent for a session event.
    ///
    /// Leg-scoped events fire for:
    /// * a mid-session leg exit the session survives (setup failure, BYE on
    ///   a dial leg, REFER / conference detach),
    /// * an in-setup leg CANCELLED by the app — queue ring timeout
    ///   (`reason: "ring_timeout"`), escalation stage switch
    ///   (`"stage_switch"`), superseded parallel dial (`"superseded"`),
    ///   other explicit removals (`"cancelled"`).
    /// * CC-role legs (agent / consult / transfer) still CONNECTED when the
    ///   session tears down — emitted right before the session-scoped event
    ///   with identical `reason` / `hangup_by` / `duration_secs`, so
    ///   `leg_role == "agent"` consumers see the agent leg's teardown even
    ///   when the OTHER side hung up first (e.g. a CTI click-to-dial where
    ///   the customer ends the call). Plain caller/callee legs stay covered
    ///   by the session-scoped event alone.
    ///
    /// Miss hangups are what agent workbenches clear the ringing UI and
    /// analytics count unanswered calls against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_id: Option<String>,
    /// `agent` | `consult` | `transfer` — present on leg events and on the
    /// session events of a child-leg session (a cluster peer dispatched the
    /// leg to this node; the role is the intent the dispatcher declared).
    /// `agent` identifies the CC agent leg (queue dispatch, consult to a
    /// registered agent, agent-initiated call).
    ///
    /// Lifecycle contract: a leg-scoped `call_hangup` IS the leg's terminal
    /// transition — every emission site completes it by removing the leg, so
    /// a leg is reported exactly once. The session-scoped event of a
    /// child-leg session carries the declared role only while that leg is
    /// still registered (its teardown has not been reported yet); once the
    /// leg exited through its own terminal transition, the session event
    /// carries no role. After a blind/REFER transfer the departing agent's
    /// attribution is cleared — the call's next stage (IVR / extension /
    /// another agent) does not inherit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
    pub call_id: String,
    pub reason: Option<String>,
    /// Normalized initiator: `"agent"` | `"caller"` | `"system"` | `"transfer"`
    /// | `"unknown"` (plus the `"callee"` fallback for non-CC calls).
    /// Consistent with the former CC-layer `cc_hangup.hangup_by`.
    ///
    /// Leg-scoped events attribute only established-dialog terminations: a
    /// remote BYE normalizes exactly like the session event (`"agent"` in a
    /// CC context, `"callee"` otherwise), a locally issued BYE reports
    /// `"system"`. Setup failures (never-connected dials) carry `None` —
    /// `queue_agent_no_answer` / `queue_agent_rejected` already describe
    /// those with `leg_role: "agent"`.
    ///
    /// Direction-aware correction: on an OUTBOUND call whose first terminal
    /// BYE came from the caller/A dialog's remote party, the initiator is
    /// the dialed CUSTOMER (`"callee"`), never `"agent"` — the CC-centric
    /// callee→agent mapping only applies when the BYE came from a
    /// callee/agent dialog or an inbound session.
    pub hangup_by: Option<String>,
    pub sip_status: Option<u16>,
    /// Talk time in seconds (answer → hangup). `None` when the call was never
    /// answered (originate setup failures). Leg-scoped events carry it only
    /// for a BYE-terminated established dialog; session-scoped events always
    /// carry it once the session ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
}
rwi_event!(CallHangup, "call_hangup", kind: lifecycle, fields: leg_id);

/// Physical teardown of the agent leg whose business release belongs to the
/// blind transfer (the BYE carried the committed release).
#[derive(Serialize)]
pub(crate) struct BlindTransferLegHangup {
    #[serde(flatten)]
    pub hangup: CallHangup,
    pub blind_transfer_release: BlindTransferRelease,
}

impl RwiEventSpec for BlindTransferLegHangup {
    const TYPE: &'static str = CallHangup::TYPE;
    const KIND: EventKind = CallHangup::KIND;

    fn call_id(&self) -> Option<&str> {
        self.hangup.call_id()
    }
}

/// A call leg was put on hold (re-INVITE with `sendonly`/`inactive`, or an
/// explicit Hold command). Agent attribution (`agent_id` / `agent_name`) is
/// injected via `EventCallContext` enrichment when a CC agent participates —
/// replaces the former `cc_held` event.
#[derive(Debug, Clone, Serialize)]
pub struct CallHeld {
    /// `agent` | `consult` | `caller` | `callee`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
    pub call_id: String,
    pub leg_id: String,
}
rwi_event!(CallHeld, "call_held", kind: lifecycle, fields: leg_id);

/// A previously held call leg was retrieved (resume). Replaces the former
/// `cc_unheld` event.
#[derive(Debug, Clone, Serialize)]
pub struct CallUnheld {
    /// `agent` | `consult` | `caller` | `callee`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
    pub call_id: String,
    pub leg_id: String,
}
rwi_event!(CallUnheld, "call_unheld", kind: lifecycle, fields: leg_id);

/// The full user data object of a call session was replaced (REST
/// `PUT /calls/active/{session_id}/userdata` or RWI `call.set_userdata`).
/// Carries the complete new object — consumers track changes by replacing
/// their local copy, there is no partial merge. The new value also rides
/// every subsequent call-scoped event under `user_data` (enrichment) and is
/// persisted into the CDR `metadata["user_data"]`.
#[derive(Debug, Clone, Serialize)]
pub struct CallUserDataUpdated {
    pub call_id: String,
    pub user_data: serde_json::Value,
}
rwi_event!(CallUserDataUpdated, "call_userdata_updated");

/// The originate target leg did not answer (ring timeout / 408 / 480 / 487)
/// or reported busy (486 / 600). The unanswered leg is the outgoing INVITE
/// leg — the session's `caller` leg: `leg_role` is `"caller"`, `leg_id` is
/// `None` (no leg registry entry exists pre-answer).
#[derive(Debug, Clone, Serialize)]
pub struct CallNoAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
    pub call_id: String,
}
rwi_event!(CallNoAnswer, "call_no_answer", fields: leg_id);

/// The originate target leg reported busy (486 / 600). Same leg semantics as
/// [`CallNoAnswer`].
#[derive(Debug, Clone, Serialize)]
pub struct CallBusy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
    pub call_id: String,
}
rwi_event!(CallBusy, "call_busy", fields: leg_id);

/// Unified call-affecting error event. One event type for every subsystem that
/// can degrade, reject, or fail a call (routing, REST calls on the call path,
/// step IVR, TTS, queue/CC, auth/ACL, locator, ...). It is emitted alongside an
/// `error!`/`warn!`/`info!` log line (level follows `severity`) and a matching
/// `TraceKind::Error` entry in the CDR `metadata["trace"]`.
#[derive(Debug, Clone, Serialize)]
pub struct CallError {
    pub call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Subsystem stage this failure belongs to. Stable values include
    /// `routing`, `rest_api`, `ivr_step`, `tts`, `queue`, `cc`, `auth`,
    /// `acl`, `locator`, `media`, `conference`.
    pub stage: String,
    /// Owning subsystem from the standardized error registry
    /// (`CallErrInfo::app`), e.g. `queue`, `tts`, `http_router`.
    pub app: String,
    /// Stable hierarchical registry code, e.g. `tts.synthesis_failed`.
    pub code: String,
    /// `info` | `warn` | `error` (mirrors `ErrSeverity`, drives log level).
    pub severity: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sip_status: Option<u16>,
    /// Structured runtime detail (targets, url, attempts, agent ids, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}
rwi_event!(CallError, "call_error");

impl CallError {
    /// Build from a standardized registry entry plus runtime detail.
    pub fn from_info(
        call_id: impl Into<String>,
        stage: &str,
        info: &'static crate::call_errors::CallErrInfo,
        detail: Option<serde_json::Value>,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            session_id: None,
            stage: stage.to_string(),
            app: info.app.to_string(),
            code: info.code.to_string(),
            severity: info.severity.as_str().to_string(),
            message: info.message.to_string(),
            sip_status: info.sip_status,
            detail,
        }
    }
}

/// A database write failed. Emitted for background/async DB writes whose
/// failure would otherwise be silent (cluster session registry, queue
/// persistence, presence, locator cleanup, ...); call-scoped failures
/// additionally land a `TraceKind::Error` entry in the CDR trace at the
/// call site. `call_id` is present when the failed write belongs to a live
/// call, `None` for cluster/system tables.
#[derive(Debug, Clone, Serialize)]
pub struct DbWriteFailed {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// Table / model that failed to persist, e.g. `cluster_sessions`.
    pub entity: String,
    /// Coarse verb: `insert` | `update` | `delete` | `upsert` | `sweep`.
    pub operation: String,
    pub error: String,
    /// Failures suppressed by the per-(entity, operation) throttle since the
    /// last emission — lets consumers gauge the true failure rate during an
    /// outage window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suppressed: Option<u64>,
}

rwi_event!(DbWriteFailed, "db_write_failed", option: call_id);

/// Where a transfer originated from — the flow position of the call at the
/// moment it was transferred (IVR / queue / agent / SIP REFER), so consumers
/// can reconstruct the call path from RWI events alone.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct TransferSource {
    /// `ivr` | `queue` | `agent` | `refer` | `external`
    pub source_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ivr_node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Display name of the attributed agent, when known (CC-registered
    /// agents only — captured from the session's agent context).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CallTransferred {
    pub call_id: String,
    pub transfer_target: Option<String>,
    /// Resolved target kind: `queue` | `ivr` | `route_point` | `voicemail` |
    /// `conference` | `bridge` | `sip`. `None` when unknown (e.g. a Replaces
    /// takeover where the target is opaque).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_target_type: Option<String>,
    /// Flow origin captured at transfer time: the IVR (and node) or queue the
    /// call was in, or the agent / REFER party that initiated the transfer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_source: Option<TransferSource>,
    /// Main call flow direction captured at emission from the owning call.
    /// The transfer executes on the dispatch node, whose RWI meta may carry
    /// a realm-based classification that disagrees with the business flow —
    /// the CCF maps the transfer release (65) callType from this field, so
    /// it must not depend on per-node enrichment (vendor A2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
}
rwi_event!(CallTransferred, "call_transferred", kind: lifecycle | transfer, fields: transfer_target | transfer_source);

/// The committed blind-transfer release, carried identically by every
/// producer (the dispatcher's `call_transferred` and the transferor node's
/// leg `call_hangup`) regardless of delivery order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BlindTransferRelease {
    pub id: uuid::Uuid,
    pub at: chrono::DateTime<chrono::Utc>,
    pub root: String,
    /// The enriched `call_transferred` payload fields needed to reconstruct
    /// the release on the transferor's node.
    pub event: serde_json::Value,
}

/// `call_transferred` carrying the committed blind release.
#[derive(Serialize)]
pub(crate) struct BlindTransferDispatched {
    #[serde(flatten)]
    pub transfer: CallTransferred,
    pub blind_transfer_release: BlindTransferRelease,
}

impl RwiEventSpec for BlindTransferDispatched {
    const TYPE: &'static str = CallTransferred::TYPE;
    const KIND: EventKind = CallTransferred::KIND;

    fn call_id(&self) -> Option<&str> {
        self.transfer.call_id()
    }
}

/// The committed release of a serving agent's seat: the handover to the
/// successor (satisfaction IVR / route point / next queue) succeeded, and the
/// agent has left the original service relationship. The SAME object rides
/// the `call_transferred` callback and the original agent leg's own
/// leg-scoped `call_hangup` — consumers correlate the pair by `operation_id`
/// and count the seat release exactly once, regardless of callback order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SeatTransferRelease {
    /// Unique per transfer operation; retries and replays reuse the value, a
    /// re-initiated operation after a failure takes a new one.
    pub operation_id: uuid::Uuid,
    /// Logical root session — stable across nodes, child sessions and later
    /// cleanup.
    pub root_session_id: String,
    /// Instance id of the original agent leg. Survives slot changes; a
    /// re-built leg takes a new one (`Leg::lifecycle_id`).
    pub source_leg_uid: uuid::Uuid,
    /// The original agent leg's id on the node that confirmed the transfer.
    /// Diagnostic only — never a dedup key on its own.
    pub source_leg_id: String,
    /// The agent who actually served the customer before the transfer.
    pub source_agent_id: String,
    /// Same vocabulary as `CallTransferred::transfer_target_type`.
    pub target_type: String,
    /// Same value as `CallTransferred::transfer_target`.
    pub target: String,
    /// When the PBX confirmed the business handover. Hangups and resends
    /// keep the original value (RFC 3339 with timezone).
    pub committed_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Serialize)]
pub(crate) struct SeatTransferDispatched {
    #[serde(flatten)]
    pub transfer: CallTransferred,
    pub seat_transfer_release: SeatTransferRelease,
}

impl RwiEventSpec for SeatTransferDispatched {
    const TYPE: &'static str = CallTransferred::TYPE;
    const KIND: EventKind = CallTransferred::KIND;

    fn call_id(&self) -> Option<&str> {
        self.transfer.call_id()
    }
}

/// Physical teardown of the agent leg whose seat release belongs to the
/// committed transfer (see [`SeatTransferRelease`]).
#[derive(Serialize)]
pub(crate) struct SeatTransferLegHangup {
    #[serde(flatten)]
    pub hangup: CallHangup,
    pub seat_transfer_release: SeatTransferRelease,
}

impl RwiEventSpec for SeatTransferLegHangup {
    const TYPE: &'static str = CallHangup::TYPE;
    const KIND: EventKind = CallHangup::KIND;

    fn call_id(&self) -> Option<&str> {
        self.hangup.call_id()
    }
}

/// The confirmed pairing of a successful attended transfer: WHICH main call
/// and WHICH answered consult completed the transfer. Roles never swap with
/// the REFER's initiating side — `main_session_id` is always the customer
/// call, `consult_session_id` the consult that actually took part.
#[derive(Debug, Clone, Serialize)]
pub struct AttendedTransfer {
    /// Unique per confirmed transfer operation; replays keep the value.
    pub operation_id: uuid::Uuid,
    /// The main call M — matches the consult side's
    /// `consult_parent_session_id`.
    pub main_session_id: String,
    /// The consult Q that actually participated — matches the consult side's
    /// `consult_session_id` (`call_consultation_origin` released).
    pub consult_session_id: String,
    /// The agent leaving both conversations.
    pub source_agent_id: String,
    /// When the PBX confirmed the final success (RFC 3339 with timezone).
    /// Replays keep the original value.
    pub committed_at: chrono::DateTime<chrono::Utc>,
}

/// The retained agent now owns the customer conversation on this leg.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct CallTransferRetained {
    pub call_id: String,
    pub session_id: String,
    pub leg_id: String,
    pub leg_role: String,
    pub agent_id: String,
    pub direction: String,
    pub retained_transfer: crate::rwi::proto::RetainedTransfer,
    pub transfer_source: TransferSource,
}
rwi_event!(CallTransferRetained, "call_transfer_retained");

/// The originating agent's dialog, whose provisional app answer can precede the consulted agent.
#[derive(Serialize)]
pub(crate) struct CallConsultationOrigin<'a> {
    pub call_id: &'a str,
    pub session_id: &'a str,
    pub consult_session_id: &'a str,
    pub consult_parent_session_id: &'a str,
    pub leg_id: &'static str,
    pub leg_role: &'static str,
    pub direction: &'static str,
    pub agent_id: &'a str,
    pub consultation_stage: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sip_headers: Option<std::collections::HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hangup_by: Option<&'a str>,
}

impl RwiEventSpec for CallConsultationOrigin<'_> {
    const TYPE: &'static str = "call_consultation_origin";
    const KIND: EventKind = EventKind::EMPTY;

    fn call_id(&self) -> Option<&str> {
        Some(self.call_id)
    }

    /// The originating agent is the typed attribution the gateway's
    /// recording-identity snapshot resolves (never a payload-key read).
    fn event_meta(&self) -> EventMeta {
        EventMeta {
            agent_id: Some(self.agent_id.to_owned()),
            ..Default::default()
        }
    }
}

/// The dispatcher decided whether an original remote consultation leg
/// continued in its attended-transfer room (`retained`) or closed.
#[derive(Serialize)]
pub(crate) struct CallConsultationOutcome<'a> {
    pub call_id: &'a str,
    pub session_id: &'a str,
    pub consult_session_id: &'a str,
    pub consult_parent_session_id: &'a str,
    pub consultation_outcome: &'static str,
    pub sip_headers: &'a std::collections::HashMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consultation_peer_dialog_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retained_transfer: Option<&'a crate::rwi::proto::RetainedTransfer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transfer_source: Option<&'a TransferSource>,
}

impl RwiEventSpec for CallConsultationOutcome<'_> {
    const TYPE: &'static str = "call_consultation_outcome";
    const KIND: EventKind = EventKind::EMPTY;

    fn call_id(&self) -> Option<&str> {
        Some(self.call_id)
    }
}

/// One consulted seat's independent consultation ended because it joined
/// the chairman's client-side local conference (2026-12-08 vendor
/// feedback, acceptance #1). Emitted per released seat BEFORE the
/// conference room events, so the consumer records the `callType=4`
/// release for each agent at the join instant; the later real BYE keeps
/// its own facts (marked `consult_released_at_merge`).
///
/// `agent_id`/`agent_name` name the released seat itself: the chairman's
/// seat for the originator's dialog, the consulted agent for its dispatch
/// leg — never a different seat.
///
/// The wire names are mode-independent on purpose: `release_reason` is
/// `"conference_merge"` and the echo marker is
/// `consult_released_at_merge`. The contract is defined by the business
/// action — a consult seat released at the merge edge — so a server-mixed
/// 3-way can emit the very same events; only `conference_mode` on the room
/// events tells who mixes.
#[derive(Debug, Clone, Serialize)]
pub struct CallConsultationReleased {
    /// The consult connection the released seat belonged to.
    pub call_id: String,
    pub session_id: String,
    pub consult_session_id: String,
    /// The main call the local conference belongs to.
    pub consult_parent_session_id: String,
    /// The released seat's own agent identity.
    pub agent_id: String,
    /// Always paired with `agent_id`; empty when the seat's display name
    /// cannot be resolved (never another seat's name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    /// Leg of the released seat on the consult connection (`caller` for
    /// the chairman's dialog, the dispatched leg id for the consulted
    /// agent).
    pub leg_id: String,
    /// `chairman` (originator's dialog) or `consulted` (the dispatched /
    /// consulted leg).
    pub leg_role: String,
    /// The main call's direction; omitted when unresolvable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    /// Why the independent consultation ended.
    pub release_reason: String,
}
rwi_event!(CallConsultationReleased, "call_consultation_released");

/// An answered SIP handoff that originated in a route-point jump.
/// An answered SIP handoff that originated in a route-point jump (`_ivr_resume`).
/// Shares the `call_transferred` wire type; `handoff_id` correlates the jump
/// with the JumpIvr invocation that requested it.
#[derive(Serialize)]
pub(crate) struct IvrJumpTransferred<'a> {
    #[serde(flatten)]
    pub transfer: CallTransferred,
    pub handoff_id: &'a str,
}

impl RwiEventSpec for IvrJumpTransferred<'_> {
    const TYPE: &'static str = CallTransferred::TYPE;
    const KIND: EventKind = CallTransferred::KIND;

    fn call_id(&self) -> Option<&str> {
        self.transfer.call_id()
    }
}

/// Last answered SIP-trunk IVR jump, retained for the root hangup callback.
/// An empty result means the call advertised the protocol and no correlated
/// jump answered.
#[derive(Clone, Default, Serialize)]
pub(crate) struct IvrJumpResult {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub target: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub node: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub answered_at: String,
}

/// The root `call_hangup` enriched with the correlated IVR jump result, so
/// upstream systems can reconcile the jump against the call's final state.
#[derive(Serialize)]
pub(crate) struct RootHangupWithIvrJump {
    #[serde(flatten)]
    pub hangup: CallHangup,
    pub ivr_jump_result: IvrJumpResult,
}

impl RwiEventSpec for RootHangupWithIvrJump {
    const TYPE: &'static str = CallHangup::TYPE;
    const KIND: EventKind = CallHangup::KIND;

    fn call_id(&self) -> Option<&str> {
        self.hangup.call_id()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CallTransferAccepted {
    pub call_id: String,
    pub transfer_target: Option<String>,
    /// Resolved target kind, same vocabulary as `CallTransferred`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_target_type: Option<String>,
}
rwi_event!(CallTransferAccepted, "call_transfer_accepted");

#[derive(Debug, Clone, Serialize)]
pub struct ConsultSwitched {
    pub call_id: String,
    pub transfer_id: String,
    /// `customer` or `consult`
    pub talking_to: String,
}
rwi_event!(ConsultSwitched, "consult_switched");

/// Customer DTMF response to a conference-authorization IVR
/// (`authorized` / `denied` / `timeout`).
#[derive(Debug, Clone, Serialize)]
pub struct ConferenceAuthResult {
    pub call_id: String,
    pub transfer_id: String,
    /// `authorized`, `denied`, or `timeout`
    pub result: String,
}
rwi_event!(ConferenceAuthResult, "conference_auth_result");

#[derive(Debug, Clone, Serialize)]
pub struct CallTransferFailed {
    pub call_id: String,
    pub sip_status: Option<u16>,
    pub reason: Option<String>,
    pub transfer_target: Option<String>,
    /// Resolved target kind, same vocabulary as `CallTransferred`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_target_type: Option<String>,
}
rwi_event!(CallTransferFailed, "call_transfer_failed");

#[derive(Debug, Clone, Serialize)]
pub struct RecordStarted {
    pub call_id: String,
    /// Recording-level unique identifier (UUID v4). Shared with the matching
    /// `record_stopped` and `recording_metadata_available` events so
    /// consumers can reconcile one recording across events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unique_id: Option<String>,
}
rwi_event!(RecordStarted, "record_started");

#[derive(Debug, Clone, Serialize)]
pub struct RecordStopped {
    pub call_id: String,
    pub duration_secs: Option<u64>,
    pub filename: Option<String>,
    pub unique_id: Option<String>,
    pub file_size: Option<u64>,
    pub download_url: Option<String>,
    pub caller_name: Option<String>,
    pub callee_name: Option<String>,
    pub called_phone: Option<String>,
    pub call_type: Option<String>,
    pub agent_id: Option<String>,
    pub agent_name: Option<String>,
    pub call_start_time: Option<String>,
    pub call_end_time: Option<String>,
    pub upload_time: Option<String>,
    pub switch_flag: Option<String>,
}
rwi_event!(RecordStopped, "record_stopped");

#[derive(Debug, Clone, Serialize)]
pub struct RecordEnd {
    pub call_id: String,
    pub url: Option<String>,
    pub duration_secs: u64,
    pub file_size: u64,
}
rwi_event!(RecordEnd, "record_end");

#[derive(Debug, Clone, Serialize)]
pub struct RecordingMetadataAvailable {
    pub call_id: String,
    pub metadata: crate::rwi::RecordingMetadata,
}
rwi_event!(RecordingMetadataAvailable, "recording_metadata_available");

#[derive(Debug, Clone, Serialize)]
pub struct RecordPaused {
    pub call_id: String,
}
rwi_event!(RecordPaused, "record_paused");

#[derive(Debug, Clone, Serialize)]
pub struct RecordResumed {
    pub call_id: String,
}
rwi_event!(RecordResumed, "record_resumed");

#[derive(Debug, Clone, Serialize)]
pub struct TranscriptStarted {
    pub call_id: String,
    /// Which sides stream audio to the quality service ("caller", "callee").
    pub sides: Vec<String>,
    /// Legacy optional identifier; external quality service output uses null.
    pub provider: Option<String>,
}
rwi_event!(TranscriptStarted, "transcript_started");

#[derive(Debug, Clone, Serialize)]
pub struct TranscriptSegmentEvent {
    pub call_id: String,
    /// "caller" | "callee"
    pub side: String,
    pub text: String,
    /// Interim hypotheses use `true`; finalized utterances use `TranscriptFinal`.
    pub partial: bool,
    pub start_ms: u64,
    pub end_ms: u64,
    pub lang: Option<String>,
}
rwi_event!(TranscriptSegmentEvent, "transcript_segment");

#[derive(Debug, Clone, Serialize)]
pub struct TranscriptError {
    pub call_id: String,
    /// "caller" | "callee" | null (whole provider)
    pub side: Option<String>,
    pub error: String,
}
rwi_event!(TranscriptError, "transcript_error");

#[derive(Debug, Clone, Serialize)]
pub struct TranscriptEnded {
    pub call_id: String,
    /// Why transcription stopped ("stopped", "call_ended", "error", ...).
    pub reason: String,
}
rwi_event!(TranscriptEnded, "transcript_ended");

/// One finalized utterance, published as its own event type so webhook
/// consumers can filter server-side via `[rwi_webhook] events =
/// ["transcript_final"]` without receiving partial (`transcript_segment`)
/// hypotheses. Finalized text emits only this event, not a duplicate segment.
#[derive(Debug, Clone, Serialize)]
pub struct TranscriptFinal {
    pub call_id: String,
    /// "caller" | "callee"
    pub side: String,
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub lang: Option<String>,
    /// Legacy optional identifier; external quality service output uses null.
    pub provider: Option<String>,
}
rwi_event!(TranscriptFinal, "transcript_final");

#[derive(Debug, Clone, Serialize)]
pub struct MediaHoldStarted {
    pub call_id: String,
}
rwi_event!(MediaHoldStarted, "media_hold_started");

#[derive(Debug, Clone, Serialize)]
pub struct MediaHoldStopped {
    pub call_id: String,
}
rwi_event!(MediaHoldStopped, "media_hold_stopped");

#[derive(Debug, Clone, Serialize)]
pub struct MediaRingbackPassthroughStarted {
    pub source: String,
    pub target: String,
}
rwi_event!(MediaRingbackPassthroughStarted, "media_ringback_passthrough_started", field: source);

#[derive(Debug, Clone, Serialize)]
pub struct MediaPlayStarted {
    pub call_id: String,
    pub leg_id: Option<String>,
    /// Role of the target leg (`caller`/`callee`/`agent`/…) — resolved via
    /// the session's leg table when the target leg is tracked there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
    pub track_id: String,
}
rwi_event!(MediaPlayStarted, "media_play_started", fields: leg_id);

#[derive(Debug, Clone, Serialize)]
pub struct MediaPlayFinished {
    pub call_id: String,
    pub leg_id: Option<String>,
    /// Role of the target leg — resolved via the session's leg table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
    pub track_id: String,
    pub interrupted: bool,
}
rwi_event!(MediaPlayFinished, "media_play_finished", fields: leg_id);

#[derive(Debug, Clone, Serialize)]
pub struct Dtmf {
    pub call_id: String,
    pub digit: String,
    pub leg_id: Option<String>,
    /// `agent` | `consult` | `caller` | `callee` — present when the source leg
    /// is tracked by the session (always, for session-originated DTMF).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
    pub extra: Option<serde_json::Value>,
}
rwi_event!(Dtmf, "dtmf", kind: dtmf, fields: leg_id | digit);

#[derive(Debug, Clone, Serialize)]
pub struct CallBridged {
    pub leg_a: String,
    pub leg_b: String,
}
rwi_event!(CallBridged, "call_bridged", none);

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceCreated {
    pub conf_id: String,
    /// The local 3-way room hangs on the MAIN call: the envelope `call_id`
    /// is the main call id, so the consumer attributes the room (and its
    /// `conference_mode`) to the main call instead of classifying it as a
    /// consult fact (2026-12-08 vendor feedback P0-3). Without it
    /// `call_id()` is `None` and `RwiGateway::send_to_owner` drops the event
    /// before any subscriber or webhook sees it; the plain RWI
    /// `conference.create` command path keeps it absent (broadcast,
    /// unenriched — historical wire shape).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// Explicit local-conference mode, agreed with the consumer
    /// (`client_local`). Presence tells the consumer to treat the room as a
    /// device-side mix on the main call instead of a server-side merge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conference_mode: Option<String>,
    /// The consult connection the room was merged from (the third party's
    /// membership leg lives here). Explicit so the consumer can relate the
    /// room back to the consult connection without string conventions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consult_session_id: Option<String>,
    /// The main call the local-3-way room hangs on (the parent of the
    /// consult connection). Required by the consumer's contract so the
    /// room face carries the full four-id linkage (2026-12-08 vendor
    /// timing spec 2.2); absent on the plain RWI `conference.create`
    /// command path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consult_parent_session_id: Option<String>,
}
rwi_event!(ConferenceCreated, "conference_created", option: call_id);

#[derive(Debug, Clone, Serialize)]
pub struct QueueJoined {
    pub call_id: String,
    pub queue_id: String,
    /// Skill groups from the queue's dial targets at join time; `None` when
    /// not skill-group routed (mirrors `QueueLeft::skill_groups`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_groups: Option<Vec<String>>,
    /// Per-call ACD queue priority (higher preempts earlier waiters). `None`
    /// for the default priority 0 — absent and 0 are equivalent, so
    /// default-priority flows keep the exact pre-field wire payload. Consumed
    /// by the shared-queue event tap to persist `cc_acd_queue.priority`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<u32>,
    /// Re-entry counter: absent on the call's FIRST join (wire-compatible
    /// with the pre-field payload), `2`, `3`, … on every re-entry after an
    /// agent attempt failed (no-answer / cancel / reject) and the call keeps
    /// queuing in the SAME queue — next candidate or another wait-retention
    /// round. A skill-GROUP switch is a different contract: it emits
    /// `queue_left{overflow}` + `queue_overflow_joined`, never a re-entry
    /// `queue_joined`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    /// Explicit `null` on the wire: join events describe the CALL's entry,
    /// not an agent. Without this key the gateway's context enrichment would
    /// merge the session's current `agent_id` into RE-ENTRY joins — after a
    /// reject / no-answer round that attributes the rejoin to the FAILED
    /// agent (and races the failed leg's own teardown events the other way).
    /// `null` blocks the merge and keeps every join unattributed.
    pub agent_id: Option<String>,
}
rwi_event!(QueueJoined, "queue_joined");

#[derive(Debug, Clone, Serialize)]
pub struct QueueAgentOffered {
    pub call_id: String,
    pub queue_id: String,
    pub agent_id: String,
    /// Session leg id of the dial toward this agent — joins `queue_agent_*`
    /// with the leg-scoped `call_*` events (`call_ringing` / `call_hangup`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_id: Option<String>,
    /// Always `"agent"` — these events describe the CC agent leg.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
}
rwi_event!(QueueAgentOffered, "queue_agent_offered", fields: leg_id);

#[derive(Debug, Clone, Serialize)]
pub struct QueueAgentConnected {
    pub call_id: String,
    pub queue_id: String,
    pub agent_id: String,
    /// Session leg id that connected (see [`QueueAgentOffered::leg_id`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_id: Option<String>,
    /// Always `"agent"` — these events describe the CC agent leg.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
}
rwi_event!(QueueAgentConnected, "queue_agent_connected", fields: leg_id);

#[derive(Debug, Clone, Serialize)]
pub struct QueueAgentNoAnswer {
    pub call_id: String,
    pub queue_id: String,
    pub agent_id: String,
    pub attempt: u32,
    /// Session leg id of the failed dial (see [`QueueAgentOffered::leg_id`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_id: Option<String>,
    /// Always `"agent"` — these events describe the CC agent leg.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
}
rwi_event!(QueueAgentNoAnswer, "queue_agent_no_answer", fields: leg_id);

#[derive(Debug, Clone, Serialize)]
pub struct QueueAgentRejected {
    pub call_id: String,
    pub queue_id: String,
    pub agent_id: String,
    pub attempt: u32,
    /// Session leg id of the rejected dial (see [`QueueAgentOffered::leg_id`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_id: Option<String>,
    /// Always `"agent"` — these events describe the CC agent leg.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
}
rwi_event!(QueueAgentRejected, "queue_agent_rejected", fields: leg_id);

#[derive(Debug, Clone, Serialize)]
pub struct QueuePositionChanged {
    pub call_id: String,
    pub queue_id: String,
    pub position: usize,
}
rwi_event!(QueuePositionChanged, "queue_position_changed");

/// The call was queued into an overflow (escalation) skill group in addition
/// to (cumulative/replace modes) or instead of (sequential mode) its original
/// queue. Emitted by both the core queue app and the ACD engine when an
/// overflow/escalation step joins a new group.
#[derive(Debug, Clone, Serialize)]
pub struct QueueOverflowJoined {
    pub call_id: String,
    /// Queue id the call originally joined (`queue_joined` source).
    pub queue_id: String,
    /// Overflow / escalation skill group just joined.
    pub skill_group: String,
    /// Per-call ACD queue priority carried through the move — the shared-
    /// queue tap re-registers the row on this event (delete + insert), so
    /// dropping it would reset the caller to the default tier. `None` ==
    /// default priority 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<u32>,
}
rwi_event!(QueueOverflowJoined, "queue_overflow_joined");

#[derive(Debug, Clone, Serialize)]
pub struct QueueLeft {
    pub call_id: String,
    pub queue_id: String,
    pub reason: Option<String>,
    /// All skill groups the call was queued in during this queue entry
    /// (primary first, overflow/escalation groups in join order). `None`
    /// (omitted from the payload) when the queue is not skill-group routed —
    /// keeps the wire format backward compatible.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_groups: Option<Vec<String>>,
}
rwi_event!(QueueLeft, "queue_left");

/// An event from a realtime (AI voice) WebSocket bridge — transcripts,
/// function calls, barge-in and lifecycle signals (`realtime_event`).
///
/// The core is a transport: `kind`/`data` passthrough for the business side;
/// credentials and prompts never appear here.
#[derive(Debug, Clone, Serialize)]
pub struct RealtimeEvent {
    pub call_id: String,
    /// Event kind: `connected` / `session_ready` / `speech_started` /
    /// `speech_stopped` / `barge_in` / `transcript_delta` / `transcript_final` /
    /// `function_call` / `error` / `disconnected`.
    pub kind: String,
    /// Kind-specific payload (e.g. `{"text": …}` for transcripts,
    /// `{"name": …, "arguments": …}` for function calls).
    #[serde(default)]
    pub data: serde_json::Value,
}
rwi_event!(RealtimeEvent, "realtime_event");

#[derive(Debug, Clone, Serialize)]
pub struct QueueWaitTimeout {
    pub call_id: String,
    pub queue_id: String,
}
rwi_event!(QueueWaitTimeout, "queue_wait_timeout");

/// The caller requested a wait-for-callback via the queue's DTMF key (the
/// wait had exceeded `offer_after_secs`). The queue hangup follows — webhook
/// consumers use this event to create the follow-up callback task in their
/// own system; the queue exit is reported separately as
/// `queue_left{reason:"callback"}` (NEVER "abandoned" — this caller did not
/// give up).
#[derive(Debug, Clone, Serialize)]
pub struct QueueCallbackRequested {
    pub call_id: String,
    pub queue_id: String,
    /// Caller identity — the number a callback task should dial.
    pub caller: String,
    /// Queue wait seconds elapsed when the request was registered.
    pub wait_secs: u64,
    /// DTMF key the caller pressed (echoed for audit).
    pub dtmf_key: String,
}
rwi_event!(QueueCallbackRequested, "queue_callback_requested");

#[derive(Debug, Clone, Serialize)]
pub struct QueueCandidatesFound {
    pub call_id: String,
    pub queue_id: String,
    pub candidates: Vec<String>,
}
rwi_event!(QueueCandidatesFound, "queue_candidates_found");

#[derive(Debug, Clone, Serialize)]
pub struct QueueFallbackExecuted {
    pub call_id: String,
    pub queue_id: String,
    pub action: String,
    pub reason: String,
}
rwi_event!(QueueFallbackExecuted, "queue_fallback_executed");

#[derive(Debug, Clone, Serialize)]
pub struct CallUnbridged {
    pub call_id: String,
}
rwi_event!(CallUnbridged, "call_unbridged");

#[derive(Debug, Clone, Serialize)]
pub struct DtmfCollected {
    pub call_id: String,
    pub leg_id: String,
    /// Role of the leg that delivered the digits ("caller" for IVR
    /// interactions). `None` when the role cannot be determined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
    pub digits: String,
}
rwi_event!(DtmfCollected, "dtmf_collected", fields: leg_id);

#[derive(Debug, Clone, Serialize)]
pub struct DtmfCollectionTimeout {
    pub call_id: String,
    pub leg_id: String,
    /// Role of the leg that was collecting (see [`DtmfCollected::leg_role`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
}
rwi_event!(DtmfCollectionTimeout, "dtmf_collection_timeout", fields: leg_id);

#[derive(Debug, Clone, Serialize)]
pub struct SipMessageReceived {
    pub call_id: String,
    pub content_type: String,
    pub body: String,
}
rwi_event!(SipMessageReceived, "sip_message_received");

#[derive(Debug, Clone, Serialize)]
pub struct SipNotifyReceived {
    pub call_id: String,
    pub event: String,
    pub content_type: String,
    pub body: String,
}
rwi_event!(SipNotifyReceived, "sip_notify_received");

#[derive(Debug, Clone, Serialize)]
pub struct SupervisorListenStarted {
    pub supervisor_call_id: String,
    pub target_call_id: String,
}
rwi_event!(SupervisorListenStarted, "supervisor_listen_started", field: target_call_id);

#[derive(Debug, Clone, Serialize)]
pub struct SupervisorWhisperStarted {
    pub supervisor_call_id: String,
    pub target_call_id: String,
}
rwi_event!(SupervisorWhisperStarted, "supervisor_whisper_started", field: target_call_id);

#[derive(Debug, Clone, Serialize)]
pub struct SupervisorBargeStarted {
    pub supervisor_call_id: String,
    pub target_call_id: String,
}
rwi_event!(SupervisorBargeStarted, "supervisor_barge_started", field: target_call_id);

#[derive(Debug, Clone, Serialize)]
pub struct SupervisorTakeoverStarted {
    pub supervisor_call_id: String,
    pub target_call_id: String,
}
rwi_event!(SupervisorTakeoverStarted, "supervisor_takeover_started", field: target_call_id);

#[derive(Debug, Clone, Serialize)]
pub struct SupervisorModeStopped {
    pub supervisor_call_id: String,
    pub target_call_id: String,
}
rwi_event!(SupervisorModeStopped, "supervisor_mode_stopped", field: target_call_id);

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceError {
    pub conf_id: String,
    pub error: String,
}
rwi_event!(ConferenceError, "conference_error", none);

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceMemberJoined {
    pub conf_id: String,
    pub call_id: String,
    /// The consult connection the third party's membership leg lives on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consult_session_id: Option<String>,
    /// The main call the local-3-way room hangs on (see
    /// [`ConferenceCreated::consult_parent_session_id`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consult_parent_session_id: Option<String>,
    /// The third party's leg on the consult connection (a dispatched agent
    /// leg, or the external callee leg). Absent on the RWI
    /// `conference.add` command path (whole-call membership, historical
    /// wire shape).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_id: Option<String>,
    /// Plain role of the third-party leg: `"agent"` (consulted agent) or
    /// `"callee"` (external third party).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
    /// Exactly one member add per local-3-way merge, attributed to the
    /// chairman (the meta-level `agent_id`/`agent_name`/`direction`
    /// enrichment of the MAIN call fills the rest consistently).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_role: Option<String>,
    /// The consulted agent's own identity (absent for an external third
    /// party, whose membership is identified by `leg_id` + `callee`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conference_mode: Option<String>,
}
rwi_event!(ConferenceMemberJoined, "conference_member_joined");

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceMemberLeft {
    pub conf_id: String,
    pub call_id: String,
    /// The consult connection the ended membership leg lived on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consult_session_id: Option<String>,
    /// The main call the local-3-way room hangs on (see
    /// [`ConferenceCreated::consult_parent_session_id`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consult_parent_session_id: Option<String>,
    /// The main call's direction, snapshotted at merge time. Carried
    /// explicitly because the deletion can fire after the main call's
    /// session (and its meta enrichment source) is already gone — the
    /// chairman-exit / parent-end deletions in particular.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    /// The main call id as `session_id` (same reason and value as
    /// `direction` / `call_id`: the room hangs on the main call, and the
    /// enrichment that would otherwise fill it is gone once the main call
    /// has ended).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// See [`ConferenceMemberJoined::leg_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_id: Option<String>,
    /// See [`ConferenceMemberJoined::leg_role`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
    /// Which business action ended the membership — one left event per
    /// action, so the consumer publishes exactly one deletion (2026-12-08
    /// vendor feedback P0-2):
    /// * `third_party_removed` — the chairman removed the third party (the
    ///   main call stays up); attributed to the third party's agent when it
    ///   is an agent, else to the chairman;
    /// * `third_party_left` — the third party hung up on its own;
    /// * `chairman_exit` — the chairman hung up the whole call;
    /// * `parent_call_ended` — the main call ended first and the server
    ///   tore the consult legs down (safety net).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_reason: Option<String>,
    /// Deletion attribution: the removed third party's agent when it is an
    /// agent, else the chairman (external third parties have none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Always paired with `agent_id` (same person) — never left to the
    /// meta-level enrichment, which would name a different seat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    /// Which membership ended: `third_party` (stage: the chairman removed
    /// the consulted party) or `chairman` (stage: the chairman / the main
    /// call ended the whole room).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conference_mode: Option<String>,
}
rwi_event!(ConferenceMemberLeft, "conference_member_left");

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceMemberMuted {
    pub conf_id: String,
    pub call_id: String,
}
rwi_event!(ConferenceMemberMuted, "conference_member_muted");

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceMemberUnmuted {
    pub conf_id: String,
    pub call_id: String,
}
rwi_event!(ConferenceMemberUnmuted, "conference_member_unmuted");

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceDestroyed {
    pub conf_id: String,
}
rwi_event!(ConferenceDestroyed, "conference_destroyed", none);

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceEndedByHost {
    pub conf_id: String,
    pub host_call_id: String,
    pub removed_call_ids: Vec<String>,
}
rwi_event!(ConferenceEndedByHost, "conference_ended_by_host", field: host_call_id);

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceMergeRequested {
    pub call_id: String,
    pub consultation_call_id: String,
}
rwi_event!(ConferenceMergeRequested, "conference_merge_requested");

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceMerged {
    pub conf_id: String,
    pub call_id: String,
}
rwi_event!(ConferenceMerged, "conference_merged");

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceMergeFailed {
    pub conf_id: String,
    pub call_id: String,
    pub reason: String,
}
rwi_event!(ConferenceMergeFailed, "conference_merge_failed");

/// A call leg joined a conference room (room dial-in via app=conference).
#[derive(Debug, Clone, Serialize)]
pub struct ConferenceJoined {
    pub conf_id: String,
    pub call_id: String,
    pub leg_id: String,
    /// Role of the joining leg ("caller" for room dial-in, "agent" /
    /// "consult" for bridged participants). `None` when undeterminable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
}
rwi_event!(ConferenceJoined, "conference_joined", fields: leg_id);

/// A call leg left a conference room (hangup or room teardown).
#[derive(Debug, Clone, Serialize)]
pub struct ConferenceLeft {
    pub conf_id: String,
    pub call_id: String,
    pub leg_id: String,
    /// Role of the leaving leg (see [`ConferenceJoined::leg_role`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
}
rwi_event!(ConferenceLeft, "conference_left", fields: leg_id);

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceSeatReplaceStarted {
    pub conf_id: String,
    pub old_call_id: String,
    pub new_call_id: String,
}
rwi_event!(ConferenceSeatReplaceStarted, "conference_seat_replace_started", field: new_call_id);

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceSeatReplaceSucceeded {
    pub conf_id: String,
    pub old_call_id: String,
    pub new_call_id: String,
}
rwi_event!(ConferenceSeatReplaceSucceeded, "conference_seat_replace_succeeded", field: new_call_id);

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceSeatReplaceFailed {
    pub conf_id: String,
    pub old_call_id: String,
    pub new_call_id: String,
    pub reason: String,
}
rwi_event!(ConferenceSeatReplaceFailed, "conference_seat_replace_failed", field: new_call_id);

#[derive(Debug, Clone, Serialize)]
pub struct IvrNodeEntered {
    pub call_id: String,
    pub node_id: String,
    pub node_name: String,
    pub node_type: String,
    pub app_id: String,
    pub entry_time: String,
    pub caller_name: Option<String>,
    pub callee_name: Option<String>,
    pub routing_target: Option<String>,
    pub previous_node_id: Option<String>,
    pub extra: Option<serde_json::Value>,
}
rwi_event!(IvrNodeEntered, "ivr_node_entered");

#[derive(Debug, Clone, Serialize)]
pub struct IvrNodeExited {
    pub call_id: String,
    pub node_id: String,
    pub node_name: String,
    pub result_value: Option<String>,
    pub duration_ms: u32,
    pub exit_time: String,
    pub next_node_id: Option<String>,
    pub hangup_reason: Option<String>,
    pub call_result: Option<String>,
    /// Terminal marker: `true` when this node's action ended the flow
    /// (hangup / transfer / jump / exit) or the session terminated on it.
    /// `None` when the flow continues into a successor node.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<bool>,
    pub extra: Option<serde_json::Value>,
}
rwi_event!(IvrNodeExited, "ivr_node_exited");

#[derive(Debug, Clone, Serialize)]
pub struct IvrFlowCompleted {
    pub call_id: String,
    pub app_id: String,
    pub total_nodes_traversed: u32,
    pub total_duration_ms: u32,
    pub final_result: String,
    pub completion_time: String,
    pub final_routing_target: Option<String>,
    /// Always `true` — this event itself is the flow's end marker; the field
    /// lets consumers filter uniformly on the `end` flag across IVR events.
    pub end: bool,
    pub extra: Option<serde_json::Value>,
}
rwi_event!(IvrFlowCompleted, "ivr_flow_completed");

/// Structured trigger info describing what caused an IVR step to execute.
///
/// Wire shape (adjacent tagging) — identical to the historical hand-built
/// payloads: `{"type": "dtmf", "detail": {"digit": "2"}}` for
/// detail-bearing triggers, `{"type": "chained"}` for detail-less ones.
/// The variant set is the closed trigger vocabulary: a new trigger kind is
/// a new variant, compile-checked at every emission site and in
/// [`TriggerInfo::type_name`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", content = "detail", rename_all = "snake_case")]
pub enum TriggerInfo {
    Dtmf {
        digit: String,
        /// Digits buffered before a resumed flow re-reports them (bridge
        /// hand-off); absent on a single keypress.
        #[serde(skip_serializing_if = "Option::is_none")]
        digits: Option<Vec<String>>,
    },
    DtmfCollected { digit: String },
    DtmfMenuInvalid { digit: String },
    DtmfTimeout,
    DtmfMenuTimeout,
    PhoneCollected { number: String },
    ApiResponse { status: u16 },
    RecordingComplete { url: String, duration_secs: u64 },
    RecordingStarted { segment_type: String, segment_id: String },
    RecordingStopped { reason: Option<String> },
    InputVoice { text: String, confidence: f32 },
    Error { reason: String },
    Fail {
        reason: String,
        failed_step_id: Option<String>,
        failed_step_name: Option<String>,
        failed_action: Option<String>,
    },
    TransferResult { outcome: crate::call::domain::TransferOutcome },
    IvrFallback { reason: String, target: Option<String> },
    /// Flow resumed onto the suspended step (session resume with a step
    /// pointer). Shares the `resume` tag with [`TriggerInfo::Resume`].
    #[serde(rename = "resume")]
    ResumeFromStep { resume_from_step_id: Option<String> },
    /// Flow resumed without a step pointer.
    #[serde(rename = "resume")]
    Resume,
    SessionStart,
    SessionEnd,
    AudioComplete,
    Chained,
    ActionExecute,
    RecordControl,
    /// Session terminated the node's wait — which terminal reason.
    UserHangup,
    Cancelled,
    Hangup,
    /// Provider event that maps to no known trigger.
    Unknown,
}

impl TriggerInfo {
    /// Diagnostic view of the trigger kind (the wire `type` value).
    pub fn type_name(&self) -> &'static str {        match self {
            Self::Dtmf { .. } => "dtmf",
            Self::DtmfCollected { .. } => "dtmf_collected",
            Self::DtmfMenuInvalid { .. } => "dtmf_menu_invalid",
            Self::DtmfTimeout => "dtmf_timeout",
            Self::DtmfMenuTimeout => "dtmf_menu_timeout",
            Self::PhoneCollected { .. } => "phone_collected",
            Self::ApiResponse { .. } => "api_response",
            Self::RecordingComplete { .. } => "recording_complete",
            Self::RecordingStarted { .. } => "recording_started",
            Self::RecordingStopped { .. } => "recording_stopped",
            Self::InputVoice { .. } => "input_voice",
            Self::Error { .. } => "error",
            Self::Fail { .. } => "fail",
            Self::TransferResult { .. } => "transfer_result",
            Self::IvrFallback { .. } => "ivr_fallback",
            Self::ResumeFromStep { .. } | Self::Resume => "resume",
            Self::SessionStart => "session_start",
            Self::SessionEnd => "session_end",
            Self::AudioComplete => "audio_complete",
            Self::Chained => "chained",
            Self::ActionExecute => "action_execute",
            Self::RecordControl => "record_control",
            Self::UserHangup => "user_hangup",
            Self::Cancelled => "cancelled",
            Self::Hangup => "hangup",
            Self::Unknown => "unknown",
        }
    }
}

/// Assertion accessors for the wire-contract tests — production code reads
/// triggers through `matches!`/destructure instead.
#[cfg(test)]
impl TriggerInfo {
    /// The DTMF digit across the dtmf-family triggers.
    pub fn digit(&self) -> Option<&str> {
        match self {
            Self::Dtmf { digit, .. }
            | Self::DtmfCollected { digit }
            | Self::DtmfMenuInvalid { digit } => Some(digit),
            _ => None,
        }
    }

    /// The resume step pointer.
    pub fn resume_step_id(&self) -> Option<&str> {
        match self {
            Self::ResumeFromStep {
                resume_from_step_id,
            } => resume_from_step_id.as_deref(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct IvrStepTrace {
    pub call_id: String,
    pub session_id: String,
    /// Runtime execution generation owning this trace (the invocation's
    /// `app_execution_id`). Omitted when unknown — NEVER derived from
    /// `extra`, and never replaced by a successor execution's identity.
    ///
    /// Composite action-instance identity is
    /// `(session_id, app_execution_id, step_index)`: `step_index` is unique
    /// within one execution but resets when the flow re-enters or resumes in
    /// the same session, so consumers must pair the two fields. A
    /// compensating trace for a flow that died while suspended (bridge /
    /// queue / jump hand-off) carries the SUSPENDED execution's identity,
    /// even if a successor has since started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_execution_id: Option<u64>,
    pub caller: String,
    pub callee: String,
    pub step_index: u32,
    pub trigger: TriggerInfo,
    pub action_type: String,
    pub action_json: Option<String>,
    pub duration_ms: u64,
    pub error: Option<String>,
    pub step_id: Option<String>,
    pub step_name: Option<String>,
    pub step_start_time: Option<String>,
    pub step_end_time: Option<String>,
    /// Opaque per-node JSON from the provider, passed through verbatim.
    /// Never inherited from a previous node, never interpreted or completed
    /// by the PBX.
    pub extra: Option<serde_json::Value>,
    pub sip_headers: Option<std::collections::HashMap<String, String>>,
    /// Filled only on the session-end trace entry that records how the whole
    /// IVR session ended. `None` for ordinary step entries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<crate::call::app::ivr::provider::SessionEndTag>,
    /// Companion detail for [`end_reason`](Self::end_reason) (e.g. transfer target).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_detail: Option<String>,
    /// Identifier of the next node the flow advanced to (the successor's
    /// `step_id` in step mode). Carried once the successor is known; absent
    /// on terminal steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_node_id: Option<String>,
    /// `step_id` of the next node — identical to [`Self::next_node_id`] in
    /// step mode; both are emitted so consumers can key on either name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step_id: Option<String>,
    /// Terminal marker: `true` on the flow's final observable step
    /// (terminal node, session end, or caller hangup mid-flow). A terminal
    /// step trace carries `end=true` WITHOUT `end_reason` — the `session_end`
    /// entry is the sole end-reason carrier (segmented-record contract).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<bool>,
}
rwi_event!(IvrStepTrace, "ivr_step_trace");

impl IvrStepTrace {
    /// Completion contract: every emitted entry carries BOTH stamps, so
    /// consumers can rely on them unconditionally — `step_end_time` is the
    /// completion marker, and `step_start_time` falls back to it (never
    /// later than the end). `duration_ms` is already non-optional by type.
    /// Idempotent: entries that already carry stamps pass through untouched.
    pub fn with_completion_stamps(mut self) -> Self {
        if self.step_end_time.is_none() {
            self.step_end_time = Some(chrono::Utc::now().to_rfc3339());
        }
        if self.step_start_time.is_none() {
            self.step_start_time = self.step_end_time.clone();
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal fixture shared by the `IvrStepTrace` contract tests.
    fn mk_trace(start: Option<String>, end: Option<String>) -> IvrStepTrace {
        IvrStepTrace {
            call_id: "call-1".into(),
            session_id: "sess-1".into(),
            app_execution_id: None,
            caller: "1001".into(),
            callee: "2000".into(),
            step_index: 1,
            trigger: TriggerInfo::ActionExecute,
            action_type: "ivr_fallback".into(),
            action_json: None,
            duration_ms: 0,
            error: None,
            step_id: None,
            step_name: None,
            step_start_time: start,
            step_end_time: end,
            extra: None,
            sip_headers: None,
            end_reason: None,
            end_detail: None,
            next_node_id: None,
            next_step_id: None,
            end: None,
        }
    }

    /// Execution-identity contract on the wire: `app_execution_id` is omitted
    /// when unknown (old consumers never see the key) and carried verbatim
    /// when known. It lives OUTSIDE `extra` and is never derived from it.
    #[test]
    fn ivr_step_trace_app_execution_id_omitted_when_absent() {
        let mut ev = mk_trace(None, None);
        let none_payload = serde_json::to_value(&ev).unwrap();
        assert!(
            none_payload.get("app_execution_id").is_none(),
            "absent identity must be omitted from the payload entirely, got: {none_payload}"
        );

        ev.app_execution_id = Some(7);
        let some_payload = serde_json::to_value(&ev).unwrap();
        assert_eq!(
            some_payload["app_execution_id"], 7,
            "known identity must round-trip as an outer integer field"
        );
    }

    /// Completion contract on the RWI event type itself: an entry built
    /// without stamps is repaired (end = now, start = end) and an entry that
    /// already carries stamps passes through untouched (idempotent).
    #[test]
    fn ivr_step_trace_completion_stamps_backfilled_and_idempotent() {
        // Both missing → both backfilled, end >= start.
        let repaired = mk_trace(None, None).with_completion_stamps();
        let start = repaired
            .step_start_time
            .as_deref()
            .expect("start backfilled");
        let end = repaired.step_end_time.as_deref().expect("end backfilled");
        assert!(
            chrono::DateTime::parse_from_rfc3339(end).unwrap()
                >= chrono::DateTime::parse_from_rfc3339(start).unwrap(),
            "backfilled end must not precede start"
        );

        // Start missing with an explicit end → start falls back to end.
        let end_only =
            mk_trace(None, Some("2026-01-01T00:00:05+00:00".into())).with_completion_stamps();
        assert_eq!(
            end_only.step_start_time.as_deref(),
            Some("2026-01-01T00:00:05+00:00"),
            "start falls back to the explicit end"
        );

        // Already complete → untouched.
        let untouched = mk_trace(
            Some("2026-01-01T00:00:00+00:00".into()),
            Some("2026-01-01T00:00:01+00:00".into()),
        )
        .with_completion_stamps();
        assert_eq!(
            untouched.step_start_time.as_deref(),
            Some("2026-01-01T00:00:00+00:00")
        );
        assert_eq!(
            untouched.step_end_time.as_deref(),
            Some("2026-01-01T00:00:01+00:00")
        );
    }

    #[test]
    fn ivr_events_serialize_extra_field() {
        let entered = to_flat_payload(
            &IvrNodeEntered {
                call_id: "call-1".into(),
                node_id: "root".into(),
                node_name: "Root".into(),
                node_type: "menu".into(),
                app_id: "ivr-main".into(),
                entry_time: "2026-01-01T00:00:00Z".into(),
                caller_name: None,
                callee_name: None,
                routing_target: None,
                previous_node_id: None,
                extra: None,
            },
            None,
        );
        let exited = to_flat_payload(
            &IvrNodeExited {
                call_id: "call-1".into(),
                node_id: "root".into(),
                node_name: "Root".into(),
                result_value: None,
                duration_ms: 10,
                exit_time: "2026-01-01T00:00:01Z".into(),
                next_node_id: None,
                hangup_reason: None,
                call_result: None,
                end: None,
                extra: None,
            },
            None,
        );
        let completed = to_flat_payload(
            &IvrFlowCompleted {
                call_id: "call-1".into(),
                app_id: "ivr-main".into(),
                total_nodes_traversed: 1,
                total_duration_ms: 10,
                final_result: "completed".into(),
                completion_time: "2026-01-01T00:00:02Z".into(),
                final_routing_target: None,
                end: true,
                extra: None,
            },
            None,
        );

        assert!(entered.get("extra").is_some());
        assert!(exited.get("extra").is_some());
        assert!(completed.get("extra").is_some());
    }

    #[test]
    fn dtmf_event_serialize_extra_field() {
        let dtmf = to_flat_payload(
            &Dtmf {
                call_id: "call-1".into(),
                digit: "5".into(),
                leg_id: None,
                leg_role: None,
                extra: None,
            },
            None,
        );
        let dtmf_with_extra = to_flat_payload(
            &Dtmf {
                call_id: "call-2".into(),
                digit: "9".into(),
                leg_id: Some("caller".into()),
                leg_role: None,
                extra: Some(serde_json::json!({"foo": "bar"})),
            },
            None,
        );

        assert!(dtmf.get("extra").is_some());
        assert_eq!(dtmf["extra"], serde_json::Value::Null);

        assert!(dtmf_with_extra.get("extra").is_some());
        assert_eq!(dtmf_with_extra["extra"]["foo"], "bar");
    }

    #[test]
    fn transfer_source_serializes_nested_and_omits_none() {
        let payload = to_flat_payload(
            &CallTransferred {
                call_id: "call-1".into(),
                transfer_target: Some("queue:sales".into()),
                transfer_target_type: Some("queue".into()),
                transfer_source: Some(TransferSource {
                    source_type: "ivr".into(),
                    name: Some("main-ivr".into()),
                    ivr_node_id: Some("menu-2".into()),
                    agent_id: None,
                    agent_name: None,
                }),
                direction: Some("inbound".into()),
            },
            None,
        );

        assert_eq!(payload["transfer_target_type"], "queue");
        assert_eq!(payload["direction"], "inbound");
        assert_eq!(payload["transfer_source"]["source_type"], "ivr");
        assert_eq!(payload["transfer_source"]["name"], "main-ivr");
        assert_eq!(payload["transfer_source"]["ivr_node_id"], "menu-2");
        assert!(
            payload["transfer_source"].get("agent_id").is_none(),
            "None source fields must be omitted entirely"
        );
        assert!(
            payload["transfer_source"].get("agent_name").is_none(),
            "None agent_name must be omitted entirely"
        );
    }

    #[test]
    fn transfer_source_serializes_agent_id_and_name() {
        let payload = to_flat_payload(
            &CallTransferred {
                call_id: "call-1".into(),
                transfer_target: Some("sip:1002@rustpbx.com".into()),
                transfer_target_type: Some("sip".into()),
                transfer_source: Some(TransferSource {
                    source_type: "agent".into(),
                    name: None,
                    ivr_node_id: None,
                    agent_id: Some("1001".into()),
                    agent_name: Some("Alice".into()),
                }),
                direction: Some("outbound".into()),
            },
            None,
        );

        assert_eq!(payload["direction"], "outbound");
        assert_eq!(payload["transfer_source"]["source_type"], "agent");
        assert_eq!(payload["transfer_source"]["agent_id"], "1001");
        assert_eq!(payload["transfer_source"]["agent_name"], "Alice");
        assert!(
            payload["transfer_source"].get("name").is_none(),
            "agent branch keeps `name` unset (use agent_name)"
        );
    }

    #[test]
    fn call_transferred_omits_absent_source_fields() {
        let payload = to_flat_payload(
            &CallTransferred {
                call_id: "call-1".into(),
                transfer_target: Some("sip:1001@rustpbx.com".into()),
                transfer_target_type: Some("sip".into()),
                transfer_source: None,
                direction: None,
            },
            None,
        );

        assert_eq!(payload["transfer_target_type"], "sip");
        assert!(
            payload.get("transfer_source").is_none(),
            "missing transfer_source must be omitted entirely"
        );
        assert!(
            payload.get("direction").is_none(),
            "absent direction must be omitted entirely"
        );
    }

    /// `queue_left` wire compatibility: without skill groups the payload is
    /// byte-identical to the legacy shape (no `skill_groups` key); with them
    /// the array rides along. `queue_overflow_joined` carries the newly
    /// joined overflow group.
    // ═══════ Static contract tests — construction mechanism ═══════

    /// Every registered event type is unique and snake_case-typed: the wire
    /// `event_type` is the routing discriminator, so a collision or typo'd
    /// name would silently merge two event streams.
    #[test]
    fn event_type_registry_unique_and_snake_case() {
        let mut sorted = EVENT_TYPES.to_vec();
        sorted.sort_unstable();
        let len = sorted.len();
        sorted.dedup();
        assert_eq!(sorted.len(), len, "event TYPE collision in registry");
        assert!(len >= 70, "registry drifted: only {len} types registered");
        for ty in EVENT_TYPES {
            assert!(!ty.is_empty());
            assert!(
                ty.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "event TYPE {ty:?} must be snake_case"
            );
        }
    }

    /// Typed lifts compile against the declaring struct (a wrong field name
    /// is a compile error at the `fields:` site) and extract correctly.
    #[test]
    fn event_meta_lifts_extract_typed_fields() {
        // String leg_id holder → Option via Into.
        let held = RwiEvent::from_spec(
            &CallHeld {
                leg_role: None,
                call_id: "c1".into(),
                leg_id: "agent".into(),
            },
            None,
        );
        assert_eq!(held.meta.leg_id.as_deref(), Some("agent"));

        // Transfer target + source agent extraction.
        let transferred = RwiEvent::from_spec(
            &CallTransferred {
                call_id: "c1".into(),
                transfer_target: Some("1003".into()),
                transfer_target_type: Some("sip".into()),
                direction: None,
                transfer_source: Some(TransferSource {
                    source_type: "agent".into(),
                    name: None,
                    ivr_node_id: None,
                    agent_id: Some("1001".into()),
                    agent_name: None,
                }),
            },
            None,
        );
        assert_eq!(transferred.meta.transfer_target.as_deref(), Some("1003"));
        assert_eq!(
            transferred.meta.transfer_source_agent.as_deref(),
            Some("1001")
        );
        assert!(transferred.meta.has_transfer_source);

        // DTMF digit + no own transfer source.
        let dtmf = RwiEvent::from_spec(
            &Dtmf {
                call_id: "c1".into(),
                digit: "5".into(),
                leg_id: Some("caller".into()),
                leg_role: None,
                extra: None,
            },
            None,
        );
        assert_eq!(dtmf.meta.dtmf_digit, Some('5'));
        assert_eq!(dtmf.meta.leg_id.as_deref(), Some("caller"));
        assert!(!dtmf.meta.has_transfer_source);

        // Events without lifts carry the default meta.
        let plain = RwiEvent::from_spec(
            &RecordPaused { call_id: "c1".into() },
            None,
        );
        assert_eq!(plain.meta, EventMeta::default());
    }

    /// `TriggerInfo` wire shape is pinned: adjacent tagging reproduces the
    /// historical hand-built payloads byte-for-byte (`type` + optional
    /// `detail`; `Option` fields render `null` like `json!` did).
    #[test]
    fn trigger_info_wire_shape_unchanged() {
        let dtmf = serde_json::to_value(&TriggerInfo::Dtmf {
            digit: "2".into(),
            digits: None,
        })
        .unwrap();
        assert_eq!(
            dtmf,
            serde_json::json!({"type": "dtmf", "detail": {"digit": "2"}})
        );

        let chained = serde_json::to_value(&TriggerInfo::Chained).unwrap();
        assert_eq!(chained, serde_json::json!({"type": "chained"}));

        let fail = serde_json::to_value(&TriggerInfo::Fail {
            reason: "x".into(),
            failed_step_id: None,
            failed_step_name: None,
            failed_action: None,
        })
        .unwrap();
        assert_eq!(fail["type"], "fail");
        assert_eq!(fail["detail"]["reason"], "x");
        assert_eq!(fail["detail"]["failed_step_id"], serde_json::Value::Null);

        // Buffered-digits variant only carries `digits` when present.
        let resumed = serde_json::to_value(&TriggerInfo::Dtmf {
            digit: "1".into(),
            digits: Some(vec!["2".into(), "3".into()]),
        })
        .unwrap();
        assert_eq!(
            resumed["detail"],
            serde_json::json!({"digit": "1", "digits": ["2", "3"]})
        );
    }

    /// KIND anchors: the static categories the gateway dispatches on must
    /// match the event families (never re-derived from strings).
    #[test]
    fn event_kind_anchors() {
        assert!(CallCreated::KIND.contains(EventKind::LIFECYCLE));
        assert!(CallRinging::KIND.contains(EventKind::LIFECYCLE));
        assert!(CallAnswered::KIND.contains(EventKind::LIFECYCLE));
        assert!(CallHangup::KIND.contains(EventKind::LIFECYCLE));
        assert!(CallHeld::KIND.contains(EventKind::LIFECYCLE));
        assert!(CallUnheld::KIND.contains(EventKind::LIFECYCLE));
        assert!(CallTransferred::KIND.contains(EventKind::LIFECYCLE));
        assert!(CallTransferred::KIND.contains(EventKind::TRANSFER));
        assert!(Dtmf::KIND.contains(EventKind::DTMF));
        // Non-dispatched families stay untagged.
        assert!(QueueJoined::KIND.is_empty());
        assert!(IvrStepTrace::KIND.is_empty());
        assert!(RecordEnd::KIND.is_empty());

        // Operator composition + vocabulary + Debug rendering.
        let composed = EventKind::LIFECYCLE | EventKind::TRANSFER;
        assert_eq!(composed, CallTransferred::KIND);
        assert!(composed.intersects(EventKind::TRANSFER));
        assert!(!EventKind::EMPTY.intersects(EventKind::ALL));
        assert!(EventKind::ALL.contains(EventKind::LIFECYCLE | EventKind::DTMF | EventKind::TRANSFER));
        assert_eq!(
            format!("{:?}", CallTransferred::KIND),
            "EventKind(LIFECYCLE | TRANSFER)"
        );
        assert_eq!(format!("{:?}", EventKind::EMPTY), "EventKind(EMPTY)");
    }

    /// The envelope is the single serialization pass: `event_type` rides the
    /// payload (wire contract), context merges with existing-key-wins, and
    /// the erased event carries TYPE/KIND statically.
    #[test]
    fn from_spec_envelope_and_static_identity() {
        let ev = RwiEvent::from_spec(
            &CallRinging {
                leg_id: None,
                leg_role: None,
                call_id: "call-1".into(),
                early_media: false,
                agent_id: None,
                agent_name: None,
            },
            None,
        );
        assert_eq!(ev.event_type, "call_ringing");
        assert!(ev.kind.contains(EventKind::LIFECYCLE));
        assert_eq!(ev.call_id.as_deref(), Some("call-1"));
        assert_eq!(ev.payload["event_type"], "call_ringing");
        assert_eq!(ev.payload["call_id"], "call-1");
    }

    /// Context merge contract: existing keys win, nulls skipped, sections
    /// merge under their reserved key without shadowing event fields.
    #[test]
    fn merge_context_and_sections_existing_keys_win() {
        let mut sections = std::collections::BTreeMap::new();
        sections.insert("cc".to_string(), serde_json::json!({"skill": "l2"}));
        sections.insert("call_id".to_string(), serde_json::json!("MUST-NOT-WIN"));
        let ctx = EventCallContext {
            direction: Some("inbound".into()),
            caller: Some("1001".into()),
            sections,
            ..Default::default()
        };
        let payload = to_flat_payload(
            &CallAnswered {
                leg_id: None,
                leg_role: None,
                call_id: "call-1".into(),
            },
            Some(&ctx),
        );
        // Event's own field beats context.
        assert_eq!(payload["call_id"], "call-1");
        // Flat context merged.
        assert_eq!(payload["direction"], "inbound");
        assert_eq!(payload["caller"], "1001");
        // Section merged under its reserved key.
        assert_eq!(payload["cc"]["skill"], "l2");
    }

    /// field:/option:/none call_id shapes resolve through the erased event.
    #[test]
    fn call_id_shapes_resolve() {
        let opt = RwiEvent::from_spec(
            &DbWriteFailed {
                call_id: Some("call-9".into()),
                entity: "t".into(),
                operation: "insert".into(),
                error: "e".into(),
                suppressed: None,
            },
            None,
        );
        assert_eq!(opt.call_id.as_deref(), Some("call-9"));
        assert_eq!(opt.payload["event_type"], "db_write_failed");
        assert_eq!(opt.payload["entity"], "t");

        let field = RwiEvent::from_spec(
            &SupervisorListenStarted {
                supervisor_call_id: "sup-1".into(),
                target_call_id: "target-1".into(),
            },
            None,
        );
        assert_eq!(field.call_id.as_deref(), Some("target-1"));
        // The custom field serializes under its own name, not `call_id`.
        assert!(field.payload.get("call_id").is_none());
        assert_eq!(field.payload["target_call_id"], "target-1");

        let none = RwiEvent::from_spec(&CallBridged { leg_a: "a".into(), leg_b: "b".into() }, None);
        assert_eq!(none.call_id, None);
        assert_eq!(none.payload["event_type"], "call_bridged");
    }

    #[test]
    fn queue_left_skill_groups_wire_compat() {
        let plain = to_flat_payload(
            &QueueLeft {
                call_id: "call-1".into(),
                queue_id: "support".into(),
                reason: Some("abandoned".into()),
                skill_groups: None,
            },
            None,
        );
        assert_eq!(plain["reason"], "abandoned");
        assert!(
            plain.get("skill_groups").is_none(),
            "no skill groups → field omitted (legacy wire format)"
        );

        let grouped = to_flat_payload(
            &QueueLeft {
                call_id: "call-1".into(),
                queue_id: "support".into(),
                reason: Some("abandoned".into()),
                skill_groups: Some(vec!["support".into(), "support_l2".into()]),
            },
            None,
        );
        assert_eq!(
            grouped["skill_groups"],
            serde_json::json!(["support", "support_l2"]),
            "terminal queue_left carries the FULL skill-group history"
        );

        let joined = to_flat_payload(
            &QueueOverflowJoined {
                call_id: "call-1".into(),
                queue_id: "support".into(),
                skill_group: "support_l2".into(),
                priority: None,
            },
            None,
        );
        assert_eq!(joined["queue_id"], "support");
        assert_eq!(joined["skill_group"], "support_l2");
        assert!(
            joined.get("priority").is_none(),
            "default priority must stay absent from the wire payload"
        );
        let joined_prio = to_flat_payload(
            &QueueOverflowJoined {
                call_id: "call-1".into(),
                queue_id: "support".into(),
                skill_group: "support_l2".into(),
                priority: Some(7),
            },
            None,
        );
        assert_eq!(
            joined_prio["priority"], 7,
            "non-default priority rides along"
        );
    }

    #[test]
    fn queue_overflow_joined_event_type() {
        assert_eq!(QueueOverflowJoined::TYPE, "queue_overflow_joined");
        assert_eq!(QueueLeft::TYPE, "queue_left");
    }

    /// The local-3-way family hangs on the MAIN call: the meta-level
    /// enrichment of the main call id names the chairman and the main
    /// direction consistently, so no typed attribution is needed on the
    /// events (2026-12-08 vendor feedback P0-3: events on the consult
    /// connection were misclassified as consult facts).
    #[test]
    fn local_three_way_family_enriches_from_the_main_call_meta() {
        let ctx = EventCallContext {
            session_id: Some("root-call".into()),
            agent_id: Some("1001".into()),
            agent_name: Some("Agent 1001".into()),
            direction: Some("inbound".into()),
            consult_parent_session_id: Some("root-call".into()),
            ..Default::default()
        };

        let created = to_flat_payload(
            &ConferenceCreated {
                conf_id: "consult-call-1".into(),
                call_id: Some("root-call".into()),
                consult_session_id: Some("call-1".into()),
                consult_parent_session_id: Some("root-call".into()),
                conference_mode: Some("client_local".into()),
            },
            Some(&ctx),
        );
        assert_eq!(created["agent_id"], "1001", "chairman via main-call meta: {created:?}");
        assert_eq!(created["direction"], "inbound");
        assert_eq!(created["conference_mode"], "client_local");
        assert_eq!(created["consult_session_id"], "call-1");
        assert_eq!(created["consult_parent_session_id"], "root-call");

        let joined = to_flat_payload(
            &ConferenceMemberJoined {
                conf_id: "consult-call-1".into(),
                call_id: "root-call".into(),
                consult_session_id: Some("call-1".into()),
                consult_parent_session_id: Some("root-call".into()),
                leg_id: Some("34a97828-d43b-4828-946d-a36ae4dec99a".into()),
                leg_role: Some("agent".into()),
                member_role: Some("third_party".into()),
                member_agent_id: Some("1002".into()),
                conference_mode: Some("client_local".into()),
            },
            Some(&ctx),
        );
        assert_eq!(joined["agent_id"], "1001");
        assert_eq!(joined["member_agent_id"], "1002", "the member's own identity");
        assert_eq!(joined["direction"], "inbound");

        // Removal attributed to the removed third party's agent when it is
        // an agent (the chairman keeps the call); paired agent_name, never
        // another seat's name.
        let left = to_flat_payload(
            &ConferenceMemberLeft {
                conf_id: "consult-call-1".into(),
                call_id: "root-call".into(),
                consult_session_id: Some("call-1".into()),
                consult_parent_session_id: Some("root-call".into()),
                direction: Some("inbound".into()),
                session_id: Some("root-call".into()),
                leg_id: Some("34a97828-d43b-4828-946d-a36ae4dec99a".into()),
                leg_role: Some("agent".into()),
                member_role: Some("third_party".into()),
                left_reason: Some("third_party_removed".into()),
                agent_id: Some("1002".into()),
                agent_name: Some("Agent 1002".into()),
                conference_mode: Some("client_local".into()),
            },
            Some(&ctx),
        );
        assert_eq!(left["agent_id"], "1002");
        assert_eq!(left["agent_name"], "Agent 1002", "paired with agent_id: {left:?}");
        // Self-contained: the deletion can fire after the main call's meta
        // (the enrichment source) is gone — every contract field is on the
        // event itself (vendor contract 2: call_id / session_id /
        // consult_session_id + direction).
        assert_eq!(left["session_id"], "root-call");
        assert_eq!(left["call_id"], "root-call");
        assert_eq!(left["direction"], "inbound");

        // External third party: no agent identity — the deletion is
        // attributed to the chairman, and the meta fills the name.
        let left_external = to_flat_payload(
            &ConferenceMemberLeft {
                conf_id: "consult-call-1".into(),
                call_id: "root-call".into(),
                consult_session_id: Some("call-1".into()),
                consult_parent_session_id: Some("root-call".into()),
                direction: Some("inbound".into()),
                session_id: Some("root-call".into()),
                leg_id: Some("callee".into()),
                leg_role: Some("callee".into()),
                member_role: Some("third_party".into()),
                left_reason: Some("third_party_removed".into()),
                agent_id: Some("1001".into()),
                agent_name: Some("Agent 1001".into()),
                conference_mode: Some("client_local".into()),
            },
            Some(&ctx),
        );
        assert_eq!(
            left_external["agent_id"], "1001",
            "external removal attributes to the chairman"
        );
    }

    /// Identity pairing at the enrichment layer: an event naming its own
    /// `agent_id` never inherits another agent's `agent_name` from the call
    /// context (the name stays absent — same person or blank, vendor
    /// contract 3). Same-agent and no-agent-id events keep enriching.
    #[test]
    fn enrichment_never_pairs_an_event_agent_with_another_agents_name() {
        let consulted = EventCallContext {
            session_id: Some("consult-1".into()),
            agent_id: Some("1002".into()),
            agent_name: Some("Agent 1002".into()),
            ..Default::default()
        };
        let chairman_origin = serde_json::json!({
            "event_type": "call_consultation_origin",
            "agent_id": "1001",
        });
        let mut payload = chairman_origin.as_object().cloned().unwrap();
        merge_event_context(&mut payload, Some(&consulted));
        assert_eq!(payload["agent_id"], "1001", "the event's own id wins");
        assert!(
            payload.get("agent_name").is_none(),
            "another agent's name must not be attached: {payload:?}"
        );

        // Same agent: the name is filled as before.
        let mut same = serde_json::json!({ "agent_id": "1002" }).as_object().cloned().unwrap();
        merge_event_context(&mut same, Some(&consulted));
        assert_eq!(same["agent_name"], "Agent 1002");

        // No agent_id on the event: the context attributes as before.
        let mut bare = serde_json::json!({ "event_type": "call_hangup" }).as_object().cloned().unwrap();
        merge_event_context(&mut bare, Some(&consulted));
        assert_eq!(bare["agent_id"], "1002");
        assert_eq!(bare["agent_name"], "Agent 1002");

        // Context without an agent id: nothing to disagree with.
        let mut unnamed = chairman_origin.as_object().cloned().unwrap();
        let ctx = EventCallContext {
            session_id: Some("consult-1".into()),
            agent_name: Some("Loose Name".into()),
            ..Default::default()
        };
        merge_event_context(&mut unnamed, Some(&ctx));
        assert_eq!(unnamed["agent_name"], "Loose Name");
    }

    /// The symmetric seat-release event (`call_consultation_released`):
    /// serialization face — one per released seat, with the main call
    /// linkage and the merge reason. The seat's own name rides along when
    /// resolvable and is omitted otherwise (the meta-level enrichment has
    /// no stable name for these).
    #[test]
    fn call_consultation_released_serializes_seat_and_linkage() {
        let released = to_flat_payload(
            &CallConsultationReleased {
                call_id: "call-1".into(),
                session_id: "call-1".into(),
                consult_session_id: "call-1".into(),
                consult_parent_session_id: "root-call".into(),
                agent_id: "1002".into(),
                agent_name: None,
                leg_id: "34a97828-d43b-4828-946d-a36ae4dec99a".into(),
                leg_role: "agent".into(),
                direction: Some("outbound".into()),
                release_reason: "conference_merge".into(),
            },
            Some(&EventCallContext {
                session_id: Some("root-call".into()),
                agent_id: Some("1002".into()),
                direction: Some("outbound".into()),
                ..Default::default()
            }),
        );
        assert_eq!(released["agent_id"], "1002");
        assert_eq!(released["leg_role"], "agent");
        assert_eq!(released["release_reason"], "conference_merge");
        assert_eq!(released["consult_parent_session_id"], "root-call");
        assert_eq!(
            released["direction"], "outbound",
            "the release face carries the consult's own direction, not the main direction"
        );
    }

}
