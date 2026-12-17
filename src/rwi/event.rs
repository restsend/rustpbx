use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::rwi::proto::EventCallContext;

/// Type-erased RWI event for gateway dispatching.
/// No enum, no match — just fields. Everything past this point is polymorphic.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RwiEvent {
    pub event_type: &'static str,
    pub call_id: Option<String>,
    pub payload: serde_json::Value,
}

impl RwiEvent {
    /// Build from a typed RwiEventSpec. If context provided, merge it into payload.
    pub fn from_spec<E: RwiEventSpec>(event: &E, ctx: Option<&EventCallContext>) -> Self {
        let mut payload = serde_json::to_value(event).unwrap_or_else(|e| {
            warn!("RwiEventSpec serialization failed: {}", e);
            serde_json::json!({})
        });
        payload["event_type"] = serde_json::Value::String(E::TYPE.into());
        merge_event_context(&mut payload, ctx);
        RwiEvent {
            event_type: E::TYPE,
            call_id: event.call_id().map(|s| s.to_owned()),
            payload,
        }
    }
}

pub fn merge_event_context(payload: &mut serde_json::Value, ctx: Option<&EventCallContext>) {
    if let Some(ctx) = ctx {
        if let Ok(ctx_val) = serde_json::to_value(ctx) {
            if let (Some(pobj), Some(cobj)) = (payload.as_object_mut(), ctx_val.as_object()) {
                let payload_agent = pobj
                    .get("agent_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                let ctx_agent = cobj
                    .get("agent_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                for (k, v) in cobj {
                    if v.is_null() || pobj.contains_key(k) {
                        continue;
                    }
                    // Identity pairing (2026-12-08 vendor contract): an event
                    // that names its own `agent_id` must never inherit
                    // ANOTHER agent's `agent_name` from the call context —
                    // the name stays absent instead (the consumer requires
                    // same-person or blank). The consultation origin events
                    // carry the chairman's id while the consult session's
                    // context has already moved to the consulted agent.
                    if k == "agent_name"
                        && matches!((payload_agent.as_deref(), ctx_agent.as_deref()),
                            (Some(event_agent), Some(ctx_agent)) if event_agent != ctx_agent)
                    {
                        continue;
                    }
                    pobj.insert(k.clone(), v.clone());
                }
            }
        }
    }
}

/// Trait for typed event structs. Each event type implements this.
pub trait RwiEventSpec: Serialize {
    const TYPE: &'static str;
    fn call_id(&self) -> Option<&str>;
}

/// Build a flat payload from a spec, optionally enriched with context.
#[cfg(test)]
pub fn to_flat_payload<E: RwiEventSpec>(
    event: &E,
    ctx: Option<&EventCallContext>,
) -> serde_json::Value {
    RwiEvent::from_spec(event, ctx).payload
}

/// Build a type-erased `RwiEvent` from a typed spec (optionally enriched with
/// call context). Alias for [`RwiEvent::from_spec`].
///
/// Retained for addons that translate heterogeneous internal events into
/// `RwiEvent` values for the RWI gateway / webhook (e.g. the CC addon's queue,
/// skill-group and agent event translators).
pub fn to_legacy_event<E: RwiEventSpec>(event: &E, ctx: Option<&EventCallContext>) -> RwiEvent {
    RwiEvent::from_spec(event, ctx)
}

/// Macro to generate `RwiEventSpec` impls for events whose `call_id()`
/// returns `Some(&self.call_id)`.
macro_rules! rwi_event {
    ($ty:ident, $type:literal) => {
        impl RwiEventSpec for $ty {
            const TYPE: &'static str = $type;
            fn call_id(&self) -> Option<&str> {
                Some(&self.call_id)
            }
        }
    };
}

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
rwi_event!(CallCreated, "call_created");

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
rwi_event!(CallRinging, "call_ringing");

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
rwi_event!(CallAnswered, "call_answered");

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
rwi_event!(CallHangup, "call_hangup");

/// Physical teardown of the agent leg whose business release belongs to the blind transfer.
#[derive(Serialize)]
pub(crate) struct BlindTransferLegHangup {
    #[serde(flatten)]
    pub hangup: CallHangup,
    pub blind_transfer_release: BlindTransferRelease,
}

impl RwiEventSpec for BlindTransferLegHangup {
    const TYPE: &'static str = CallHangup::TYPE;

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
rwi_event!(CallHeld, "call_held");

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
rwi_event!(CallUnheld, "call_unheld");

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
rwi_event!(CallNoAnswer, "call_no_answer");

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
rwi_event!(CallBusy, "call_busy");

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

impl RwiEventSpec for DbWriteFailed {
    const TYPE: &'static str = "db_write_failed";
    fn call_id(&self) -> Option<&str> {
        self.call_id.as_deref()
    }
}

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
rwi_event!(CallTransferred, "call_transferred");

/// Each producer carries the same committed release, independent of delivery order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BlindTransferRelease {
    pub id: uuid::Uuid,
    pub at: chrono::DateTime<chrono::Utc>,
    pub root: String,
    pub event: serde_json::Value,
}

#[derive(Serialize)]
pub(crate) struct BlindTransferDispatched {
    #[serde(flatten)]
    pub transfer: CallTransferred,
    pub blind_transfer_release: BlindTransferRelease,
}

impl RwiEventSpec for BlindTransferDispatched {
    const TYPE: &'static str = CallTransferred::TYPE;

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

    fn call_id(&self) -> Option<&str> {
        Some(self.call_id)
    }
}

/// The dispatcher decided whether an original remote consultation leg
/// continued in its attended-transfer room.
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
#[derive(Serialize)]
pub(crate) struct IvrJumpTransferred<'a> {
    #[serde(flatten)]
    pub transfer: CallTransferred,
    pub handoff_id: &'a str,
}

impl RwiEventSpec for IvrJumpTransferred<'_> {
    const TYPE: &'static str = CallTransferred::TYPE;

    fn call_id(&self) -> Option<&str> {
        self.transfer.call_id()
    }
}

/// Last answered SIP-trunk IVR jump, retained for the root hangup callback.
/// An empty result means the call advertised the protocol and no correlated jump answered.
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

#[derive(Serialize)]
pub(crate) struct RootHangupWithIvrJump {
    #[serde(flatten)]
    pub hangup: CallHangup,
    pub ivr_jump_result: IvrJumpResult,
}

impl RwiEventSpec for RootHangupWithIvrJump {
    const TYPE: &'static str = CallHangup::TYPE;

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
    /// Which sides carry their own ASR stream ("caller", "callee").
    pub sides: Vec<String>,
    /// Provider identifier (e.g. "deepgram").
    pub provider: Option<String>,
}
rwi_event!(TranscriptStarted, "transcript_started");

#[derive(Debug, Clone, Serialize)]
pub struct TranscriptSegmentEvent {
    pub call_id: String,
    /// "caller" | "callee"
    pub side: String,
    pub text: String,
    /// `true` for interim hypotheses, `false` for finalized utterances.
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
/// hypotheses. Emitted in addition to the corresponding `transcript_segment`
/// event (`partial == false`); fields are identical plus `provider`.
#[derive(Debug, Clone, Serialize)]
pub struct TranscriptFinal {
    pub call_id: String,
    /// "caller" | "callee"
    pub side: String,
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub lang: Option<String>,
    /// Provider identifier (e.g. "deepgram").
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
impl RwiEventSpec for MediaRingbackPassthroughStarted {
    const TYPE: &'static str = "media_ringback_passthrough_started";
    fn call_id(&self) -> Option<&str> {
        Some(&self.source)
    }
}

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
rwi_event!(MediaPlayStarted, "media_play_started");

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
rwi_event!(MediaPlayFinished, "media_play_finished");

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
rwi_event!(Dtmf, "dtmf");

#[derive(Debug, Clone, Serialize)]
pub struct CallBridged {
    pub leg_a: String,
    pub leg_b: String,
}
impl RwiEventSpec for CallBridged {
    const TYPE: &'static str = "call_bridged";
    fn call_id(&self) -> Option<&str> {
        None
    }
}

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
impl RwiEventSpec for ConferenceCreated {
    const TYPE: &'static str = "conference_created";
    fn call_id(&self) -> Option<&str> {
        self.call_id.as_deref()
    }
}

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
rwi_event!(QueueAgentOffered, "queue_agent_offered");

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
rwi_event!(QueueAgentConnected, "queue_agent_connected");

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
rwi_event!(QueueAgentNoAnswer, "queue_agent_no_answer");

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
rwi_event!(QueueAgentRejected, "queue_agent_rejected");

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
rwi_event!(DtmfCollected, "dtmf_collected");

#[derive(Debug, Clone, Serialize)]
pub struct DtmfCollectionTimeout {
    pub call_id: String,
    pub leg_id: String,
    /// Role of the leg that was collecting (see [`DtmfCollected::leg_role`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leg_role: Option<String>,
}
rwi_event!(DtmfCollectionTimeout, "dtmf_collection_timeout");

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
impl RwiEventSpec for SupervisorListenStarted {
    const TYPE: &'static str = "supervisor_listen_started";
    fn call_id(&self) -> Option<&str> {
        Some(&self.target_call_id)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SupervisorWhisperStarted {
    pub supervisor_call_id: String,
    pub target_call_id: String,
}
impl RwiEventSpec for SupervisorWhisperStarted {
    const TYPE: &'static str = "supervisor_whisper_started";
    fn call_id(&self) -> Option<&str> {
        Some(&self.target_call_id)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SupervisorBargeStarted {
    pub supervisor_call_id: String,
    pub target_call_id: String,
}
impl RwiEventSpec for SupervisorBargeStarted {
    const TYPE: &'static str = "supervisor_barge_started";
    fn call_id(&self) -> Option<&str> {
        Some(&self.target_call_id)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SupervisorTakeoverStarted {
    pub supervisor_call_id: String,
    pub target_call_id: String,
}
impl RwiEventSpec for SupervisorTakeoverStarted {
    const TYPE: &'static str = "supervisor_takeover_started";
    fn call_id(&self) -> Option<&str> {
        Some(&self.target_call_id)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SupervisorModeStopped {
    pub supervisor_call_id: String,
    pub target_call_id: String,
}
impl RwiEventSpec for SupervisorModeStopped {
    const TYPE: &'static str = "supervisor_mode_stopped";
    fn call_id(&self) -> Option<&str> {
        Some(&self.target_call_id)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceError {
    pub conf_id: String,
    pub error: String,
}
impl RwiEventSpec for ConferenceError {
    const TYPE: &'static str = "conference_error";
    fn call_id(&self) -> Option<&str> {
        None
    }
}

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
impl RwiEventSpec for ConferenceDestroyed {
    const TYPE: &'static str = "conference_destroyed";
    fn call_id(&self) -> Option<&str> {
        None
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceEndedByHost {
    pub conf_id: String,
    pub host_call_id: String,
    pub removed_call_ids: Vec<String>,
}
impl RwiEventSpec for ConferenceEndedByHost {
    const TYPE: &'static str = "conference_ended_by_host";
    fn call_id(&self) -> Option<&str> {
        Some(&self.host_call_id)
    }
}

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
rwi_event!(ConferenceJoined, "conference_joined");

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
rwi_event!(ConferenceLeft, "conference_left");

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceSeatReplaceStarted {
    pub conf_id: String,
    pub old_call_id: String,
    pub new_call_id: String,
}
impl RwiEventSpec for ConferenceSeatReplaceStarted {
    const TYPE: &'static str = "conference_seat_replace_started";
    fn call_id(&self) -> Option<&str> {
        Some(&self.new_call_id)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceSeatReplaceSucceeded {
    pub conf_id: String,
    pub old_call_id: String,
    pub new_call_id: String,
}
impl RwiEventSpec for ConferenceSeatReplaceSucceeded {
    const TYPE: &'static str = "conference_seat_replace_succeeded";
    fn call_id(&self) -> Option<&str> {
        Some(&self.new_call_id)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ConferenceSeatReplaceFailed {
    pub conf_id: String,
    pub old_call_id: String,
    pub new_call_id: String,
    pub reason: String,
}
impl RwiEventSpec for ConferenceSeatReplaceFailed {
    const TYPE: &'static str = "conference_seat_replace_failed";
    fn call_id(&self) -> Option<&str> {
        Some(&self.new_call_id)
    }
}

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
/// Serialized as a nested object: `{"type": "dtmf", "detail": {"digit": "2"}}`.
#[derive(Debug, Clone, Serialize)]
pub struct TriggerInfo {
    /// Trigger source type, e.g. `dtmf`, `dtmf_menu`, `audio_complete`,
    /// `session_start`, `action_execute`, `chained`, `dtmf_menu_timeout`, ...
    #[serde(rename = "type")]
    pub r#type: String,
    /// Structured detail for the trigger. For DTMF this is `{"digit": "2"}`,
    /// for an API response `{"status": 200}`, for phone collection
    /// `{"number": "..."}`. `None` when the trigger carries no detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}

impl TriggerInfo {
    pub fn new(r#type: impl Into<String>) -> Self {
        Self {
            r#type: r#type.into(),
            detail: None,
        }
    }

    pub fn with_detail(r#type: impl Into<String>, detail: serde_json::Value) -> Self {
        Self {
            r#type: r#type.into(),
            detail: Some(detail),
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
            trigger: TriggerInfo::new("ivr_fallback"),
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
        let mut payload = chairman_origin.clone();
        merge_event_context(&mut payload, Some(&consulted));
        assert_eq!(payload["agent_id"], "1001", "the event's own id wins");
        assert!(
            payload.get("agent_name").is_none(),
            "another agent's name must not be attached: {payload}"
        );

        // Same agent: the name is filled as before.
        let mut same = serde_json::json!({ "agent_id": "1002" });
        merge_event_context(&mut same, Some(&consulted));
        assert_eq!(same["agent_name"], "Agent 1002");

        // No agent_id on the event: the context attributes as before.
        let mut bare = serde_json::json!({ "event_type": "call_hangup" });
        merge_event_context(&mut bare, Some(&consulted));
        assert_eq!(bare["agent_id"], "1002");
        assert_eq!(bare["agent_name"], "Agent 1002");

        // Context without an agent id: nothing to disagree with.
        let mut unnamed = chairman_origin.clone();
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
