use crate::call::domain::{ReturnAppSpec, RtpTimeoutSide, TransferOutcome, TransferTimeouts};
use crate::callrecord::CallRecordHangupReason;
use crate::proxy::proxy_call::state::SessionHangupMessage;
use rsipstack::dialog::DialogId;
use rsipstack::sip::StatusCode;
use std::collections::HashSet;
use std::time::Instant;

/// One outstanding synchronous transfer and its connected-segment deadline.
pub struct PendingTransfer {
    pub outcome: TransferOutcome,
    pub timeouts: TransferTimeouts,
    pub deadline: Option<tokio::time::Instant>,
}

impl PendingTransfer {
    pub fn new(timeouts: TransferTimeouts) -> Self {
        Self {
            outcome: TransferOutcome::NotConnected,
            timeouts,
            deadline: None,
        }
    }
}

#[derive(Default)]
pub struct CallMeta {
    /// Root session id for the whole logical call: the first INVITE's
    /// Call-ID for inbound calls (or generated root for originates),
    /// inherited unchanged by every child leg (queue dispatch, REFER
    /// transfer, consultation). `None` means "this session is the root"
    /// — callers resolve with the session's own id. Carried across the
    /// network boundary via the RFC 7433 `User-to-User` header
    /// (`purpose=call-center`, see `call::uui`).
    pub root_session_id: Option<String>,
    /// Verified business parent of a device-dialed consultation.
    pub consult_parent_session_id: Option<String>,
    /// Originator's consultation ID for business events on the receiving node.
    pub consult_session_id: Option<String>,
    /// Declared dial intent inherited from the dispatching node when this
    /// session terminates a child-leg INVITE of another node's logical call
    /// (`"agent"` / `"consult"` / `"transfer"` — the UUI `leg=` parameter,
    /// trusted only from cluster peers). A child session is one leg of an
    /// existing logical call, not a new call: its `call_created` /
    /// `call_answered` are suppressed (the dispatching node already emitted
    /// them) and its remaining lifecycle events are stamped with this value
    /// as `leg_role`. `None` for ordinary inbound calls.
    pub child_leg_role: Option<String>,
    /// Dial intent declared by the *caller's own device* on the initial
    /// INVITE through the RFC 7433 `User-to-User` header's `leg=` parameter
    /// (`consult` / `transfer` — restsend-call tags its consult/求助 and
    /// Replaces transfer-target dials; `X-*` headers are not allowed on the
    /// wire). A stats marker: persisted into `cc_calls.leg_role` by the CC
    /// hook and excluded from the agent's today metrics (legs of an existing
    /// logical call, not new business calls); it never shapes the call
    /// lifecycle. `None` for ordinary calls.
    pub dial_leg_role: Option<String>,
    pub connected_callee: Option<String>,
    pub connected_callee_dialog_id: Option<DialogId>,
    pub callee_call_ids: HashSet<String>,
    /// Dial sequence for agent-leg Call-IDs (`LegPurpose::Agent` / `Consult`
    /// legs). The first such leg dials with the primary session id as its SIP
    /// Call-ID; every subsequent leg appends `-r{n}` so re-dials (queue
    /// retries, consult legs) never reuse a Call-ID a phone may have already
    /// declined (Linphone rejects reused declined Call-IDs).
    pub agent_leg_seq: u32,
    pub ring_time: Option<Instant>,
    pub answer_time: Option<Instant>,
    /// When the caller was hung up (first one wins): its BYE/CANCEL to us, or
    /// our BYE to it. The CDR `end_time` — teardown can take far longer (a
    /// BYE awaiting its reply, a late ACK), and that wait is not call time.
    pub hangup_time: Option<Instant>,
    pub hangup_reason: Option<CallRecordHangupReason>,
    /// Diagnostics from the command that ended this call, persisted only in End.detail.
    pub hangup_trace_detail: Option<serde_json::Value>,
    /// Which dialog sent the FIRST BYE of the terminal hangup, plus whether
    /// that dialog's REMOTE party is a CC agent — attribution context for the
    /// RWI `call_hangup.hangup_by` normalization (and the CDR / `cc_calls`
    /// surfaces that consume the same normalized value). `ByCallee` means
    /// different parties in different call shapes: on an inbound CC call the
    /// callee side IS the agent (`"agent"`), but on an outbound direct
    /// softphone dial the callee dialog's remote is the CUSTOMER
    /// (`"callee"`), while the caller dialog's remote is the SEAT
    /// (`"agent"`). Position alone is therefore never enough. Written once,
    /// together with the FIRST `hangup_reason` assignment from a dialog
    /// termination; later cascade BYEs must not overwrite it.
    /// Values: `"caller_remote"` (legacy: remote BYE on the caller/A dialog,
    /// stamped for OUTBOUND sessions where that remote is the customer),
    /// `"callee_remote"` (legacy: remote BYE on a callee dialog, assumed to
    /// be the agent), `"caller_remote_agent"` / `"callee_remote_agent"`
    /// (remote BYE whose leg carries RAW agent attribution — `agent_id` or
    /// `LegPurpose::Agent`), `"caller_remote_customer"` /
    /// `"callee_remote_customer"` (remote BYE from a non-agent party), and
    /// `"local"` (we sent the BYE). `None` for non-BYE terminal paths
    /// (cancel, autohangup, IVR/system hangup).
    pub hangup_by_side: Option<String>,
    pub hangup_messages: Vec<SessionHangupMessage>,
    pub last_error: Option<(StatusCode, Option<String>)>,
    /// The SIP status of the INVITE transaction's final response, captured once
    /// when call setup finalizes. Later signaling (BYE, transfer failures,
    /// re-INVITE, ...) must never change it — the CDR/CallEnded status is locked
    /// to this value.
    pub invite_final_status: Option<u16>,
    pub routed_caller: Option<String>,
    pub routed_callee: Option<String>,
    pub routed_contact: Option<String>,
    pub routed_destination: Option<String>,
    /// B-leg (callee side) SIP destination `ip:port` the outbound INVITE was
    /// sent to. Stashed at dial time (`build_target_invite_option` /
    /// `initiate_sip_leg`) because `cleanup()` clears the leg dialogs before
    /// CDR reporting. Last dial wins on re-dial scenarios.
    pub callee_peer: Option<String>,
    pub queue_name: Option<String>,
    /// Primary skill-group id when the queue dials a `skill-group:{id}` target.
    /// Post-call hooks (CSAT, wrapup, hold-music) resolve skill-group
    /// configuration via this id — not via the queue name label.
    pub skill_group_id: Option<String>,
    /// Standardized error code (from the [`crate::call_errors`] registry) for
    /// the last in-call failure. Mirrors `last_error` but carries a stable,
    /// queryable code; injected into call-record metadata by `record_snapshot`.
    pub error_code: Option<&'static crate::call_errors::CallErrInfo>,
    /// Name of the application flow currently driving the session
    /// (e.g. `ivr`, `voicemail`, `conference`, `queue`). Captured at flow start
    /// so failures are attributable to the running app in the call record.
    pub app_name: Option<String>,
    /// Optional display label of the queue driving the session (distinct from
    /// `queue_name` which is the machine identifier).
    pub queue_label: Option<String>,
    /// When set and the connected B‑leg (agent / bridge) terminates, the
    /// session returns the caller to this app instead of hanging up.
    /// Set by `handle_blind_transfer` for `TransferTarget::Sip` /
    /// `TransferTarget::Bridge` and `handle_queue_transfer` when the user
    /// configures `return_app` on the action.
    /// Consumed once by the `CallCommand::StartReturnApp` handler so the
    /// return is one-shot.
    pub transfer_return_app: Option<ReturnAppSpec>,
    pub pending_transfer_outcome: Option<TransferOutcome>,
    /// Outstanding synchronous transfer with its connect/max-duration
    /// deadlines (0.5.1 awaited-transfer contract).
    pub pending_transfer: Option<PendingTransfer>,
    /// Ordered diagnostic timeline of the call (ring → answer → ivr → queue →
    /// transfer → bridge → hold/resume → plays → hangup). Persisted into the
    /// call-record `metadata["trace"]` array by `record_snapshot`.
    pub trace: Vec<crate::call_errors::TraceEvent>,
    /// Which side of the bridge fired the RTP-inactivity watchdog (if it did).
    /// Set from the `HangupCommand.rtp_timeout_side` in `handle_hangup`.
    pub rtp_timeout_side: Option<RtpTimeoutSide>,
    /// Human-readable label of the leg that went silent (display name +
    /// endpoint, or app name when an app drives the call). Persisted into the
    /// call-record `metadata["rtpTimeoutLeg"]`.
    pub rtp_timeout_leg: Option<String>,
    /// Whether the RTP-inactivity watchdog fired at any point, even if a
    /// higher-level reason (IVR end reason, caller hangup) eventually won the
    /// CDR `hangup_reason`. Lets `resolve_final_hangup_reason` preserve the
    /// RTP timeout trace without masking it.
    pub rtp_timeout_fired: bool,
    /// True while a blind transfer is in progress (new B-leg ringing / REFER
    /// awaiting completion). The RTP watchdog is suppressed during this window.
    pub transfer_in_progress: bool,
    /// Whether this session's call was transferred away to another party
    /// (inbound REFER blind transfer, consultative transfer / 3-way merge).
    /// Sticky — never reset once set. Post-call hooks use it to suppress
    /// CSAT surveys on transferred legs: the survey, if any, belongs to the
    /// final queue that served the customer.
    pub transferred: bool,
    /// Leg lifecycle timeline (added / bridged / unbridged / transferred /
    /// removed) recorded while the session runs and persisted into the CDR
    /// `leg_timeline` column by `record_snapshot`.
    pub leg_timeline: crate::callrecord::LegTimeline,
    /// Whether a real callee/agent leg ever answered (media path established
    /// to a remote party), even if that leg has since terminated. Never reset.
    /// Lets the queue-abandon detector distinguish "caller hung up while still
    /// waiting for an agent" from "caller hung up after already being served".
    pub ever_connected_callee: bool,
    /// One-shot: the fast-path relay-arm-failure monitor has been spawned.
    /// Both the app-answer and callee-answer paths would otherwise spawn a
    /// monitor on the same bridge latch, doubling the warn + the
    /// `RelayArmFailure` command (and the transcode fallback it triggers).
    pub relay_arm_monitor_spawned: bool,
    /// One-shot: the `RelayArmFailure` command was already handled (bridge
    /// forced into transcode mode). Duplicate commands are ignored.
    pub relay_arm_failure_handled: bool,
    /// One-shot: the shortened RTP watchdog (30 s) was armed after a relay
    /// arm failure. Transcoding only helps if media eventually flows —
    /// without this watchdog a call whose peer never produces usable ICE
    /// (field 2026-12-09: browser with only private host candidates) stayed
    /// "connected" but silent for 70 s until the generic RTP watchdog.
    pub relay_arm_grace_armed: bool,
    /// One-shot: the media-health snapshot monitor has been spawned for this
    /// session's bridge (writes `media_health` trace entries + fires
    /// `proxy.media_stalled`).
    pub media_health_monitor_spawned: bool,
    /// One-shot: the deferred-bridge `MediaIssue` trace event has been recorded
    /// for this session. `setup_bridge` can defer the same pair repeatedly
    /// (every re-entry while media is still landing); the CDR timeline needs
    /// the state once, not per attempt.
    pub media_bridge_defer_traced: bool,
    /// True once a supervisor takeover kicked the agent leg and moved the
    /// customer into the takeover conference. While set, B-leg termination
    /// must NOT cascade into a caller hangup (the customer keeps talking to
    /// the supervisor in the conference).
    pub supervisor_takeover_active: bool,
    /// True while an IVR flow is suspended on a resumable hand-off (voip_
    /// bridge / queue with `return_ivr_resume=1`, or a JumpIvr route point
    /// with `_ivr_resume=1`). The step-IVR executor suppresses its own
    /// session_end trace for such hand-offs; if the flow dies while
    /// suspended (caller hangup, successor start failure), the session must
    /// emit the compensating session_end `ivr_step_trace` — see
    /// `SipSession::emit_suspended_flow_session_end`.
    pub ivr_flow_suspended: bool,
}

/// Queue name for this session (authoritative store in [`CallMeta`]).
pub fn effective_queue_name(meta: &CallMeta) -> Option<String> {
    meta.queue_name
        .clone()
        .or_else(|| meta.queue_label.clone())
        .filter(|s| !s.is_empty())
}

/// Skill-group id for this session (authoritative store in [`CallMeta`]).
pub fn effective_skill_group_id(meta: &CallMeta) -> Option<String> {
    meta.skill_group_id.clone()
}

pub fn has_queue_name(meta: &CallMeta) -> bool {
    effective_queue_name(meta).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_queue_name_falls_back_to_label() {
        let mut meta = CallMeta::default();
        meta.queue_label = Some("Sales Hotline".to_string());
        assert_eq!(
            effective_queue_name(&meta).as_deref(),
            Some("Sales Hotline")
        );
    }
}

impl CallMeta {
    pub(crate) fn set_transfer_outcome(&mut self, outcome: TransferOutcome) {
        self.pending_transfer
            .get_or_insert_with(|| PendingTransfer::new(TransferTimeouts::default()))
            .outcome = outcome;
    }
}
