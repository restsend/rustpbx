//! Extension state machine engine.
//!
//! Formalizes extension presence transitions that were previously scattered
//! across addon guards and predicates into ONE data-driven table: whether
//! `(current state, target state, actor)` is legal is decided here and only
//! here. Core carries no CC-domain *policy* — the table encodes ownership
//! rules (who may move an extension into which state) and nothing about
//! scheduling, ACD or breaks configuration.
//!
//! Ownership model:
//! - **System-owned states** (`Ringing` / `Busy` / `Wrapup`) are entered and
//!   left only by call-lifecycle events (`System`) — a user can never
//!   declare themselves ringing or busy.
//! - **User-owned states** (`Away` / `Dnd` / `Idle`) are set through a user
//!   channel. `UaPublish` (a SIP PUBLISH from the device) cannot clear a
//!   business break — only the trusted `Api` channel can (the `g2a` rule).
//! - `Offline` exits require a registration binding; going offline while a
//!   call is live is deferred to call end (the caller retries).
//! - After a call-bound state ends the extension returns to the intent it
//!   had before the call (`interrupted_intent`), not unconditionally to
//!   `Idle`.
//!
//! Cooldown (no-answer) is a **reserved** row family: the table leaves the
//! target kinds untouched today; promoting it from a predicate to a state is
//! a separate decision.

use super::agent_registry::PresenceState;

/// Coarse kind of a [`PresenceState`] — the transition table's key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PresenceKind {
    Offline,
    Idle,
    Away,
    Dnd,
    Ringing,
    Busy,
    Wrapup,
}

impl PresenceState {
    /// Table key of this state (payload — reason / call id — is ignored).
    pub fn kind(&self) -> PresenceKind {
        match self {
            PresenceState::Offline => PresenceKind::Offline,
            PresenceState::Idle => PresenceKind::Idle,
            PresenceState::Away(_) => PresenceKind::Away,
            PresenceState::Dnd => PresenceKind::Dnd,
            PresenceState::Ringing { .. } => PresenceKind::Ringing,
            PresenceState::Busy { .. } => PresenceKind::Busy,
            PresenceState::Wrapup { .. } => PresenceKind::Wrapup,
        }
    }
}

/// How a user-originated transition reached the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserChannel {
    /// SIP PUBLISH from the device. Untrusted for business-state overrides.
    UaPublish,
    /// CTI / console REST API. Trusted.
    Api,
}

/// Call-lifecycle events. Only these may enter or leave call-bound states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemEvent {
    Register,
    Unregister,
    Offer,
    Answer,
    Hangup,
    Reject,
    Redirect,
    NoAnswerTimeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerKind {
    WrapupExpiry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogKind {
    /// Registration lost without a goodbye; the watchdog reclaims the seat.
    DurableLoss,
    /// Runtime correction of a binding whose backing sessions are all gone.
    ForceCorrection,
}

/// Who is trying to move the extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionActor {
    User { channel: UserChannel },
    System { event: SystemEvent },
    Timer { kind: TimerKind },
    Watchdog { kind: WatchdogKind },
}

/// Why the transition is happening. Modifiers never *widen* legality — they
/// only carry bookkeeping the committer needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionIntent {
    Plain,
    /// Re-applying a state read back from durable storage on startup/reload.
    Restoring,
    /// The transition happened earlier; the history row is back-dated.
    Backdated,
    /// A ring offer was not answered.
    NoAnswer,
    /// A replacement call re-enters the wrap-up slot of the call it superseded.
    Replaced,
}

/// Facts about the extension the table needs beyond `(from, to, actor)`.
#[derive(Debug, Clone, Copy, Default)]
pub struct TransitionContext<'a> {
    /// A registration binding exists.
    pub registered: bool,
    /// The intent state the extension had before the current call-bound
    /// state began — the return target once that call ends.
    pub interrupted_intent: Option<PresenceKind>,
    /// After-call work is configured for the extension.
    pub wrapup_configured: bool,
    /// Call id bound to the current call-bound state, if any.
    pub current_call: Option<&'a str>,
    /// Call id the transition is about, if any.
    pub target_call: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenialReason {
    /// This actor may never produce this state (e.g. a user declaring busy).
    NotPermittedForActor,
    /// A business break can only be cleared through the trusted API channel.
    BusinessBreakHeld,
    /// Leaving `Offline` requires a registration binding.
    NotRegistered,
    /// The event's call id does not match the bound call.
    CallMismatch,
    /// The extension is in a live call; retry after it ends.
    DeferredWhileInCall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Apply,
    Deny(DenialReason),
    /// Same state, same payload — nothing to do, nothing to emit.
    NoOp,
}

/// A transition request: target state + who + why.
#[derive(Debug, Clone, Copy)]
pub struct TransitionRequest<'a> {
    pub to: &'a PresenceState,
    pub actor: TransitionActor,
    pub intent: TransitionIntent,
}

impl<'a> TransitionRequest<'a> {
    pub fn new(to: &'a PresenceState, actor: TransitionActor) -> Self {
        Self { to, actor, intent: TransitionIntent::Plain }
    }

    pub fn with_intent(mut self, intent: TransitionIntent) -> Self {
        self.intent = intent;
        self
    }
}

/// The transition table. Pure: same inputs, same decision.
pub fn decide(
    current: &PresenceState,
    req: &TransitionRequest<'_>,
    ctx: &TransitionContext<'_>,
) -> Decision {
    use Decision::*;
    use PresenceKind::*;

    let from = current.kind();
    let to = req.to.kind();

    // Call-id consistency for call-bound events.
    let call_matches = |target: Option<&str>| match (ctx.current_call, target) {
        (Some(bound), Some(target)) => bound == target,
        // No call id supplied: the caller states "about the bound call".
        _ => true,
    };

    // Same kind: NoOp unless the payload changes (reason change, rebind).
    if from == to {
        let payload_changes = match (current, &req.to) {
            (PresenceState::Away(a), PresenceState::Away(b)) => a != b,
            (PresenceState::Ringing { call_id: a }, PresenceState::Ringing { call_id: b })
            | (PresenceState::Busy { call_id: a }, PresenceState::Busy { call_id: b })
            | (PresenceState::Wrapup { call_id: a }, PresenceState::Wrapup { call_id: b }) => {
                a != b
            }
            _ => false,
        };
        if !payload_changes {
            return NoOp;
        }
    }

    match (&req.actor, to) {
        // ------------------------------------------------------------------
        // Call-bound states: system events only.
        // ------------------------------------------------------------------
        (TransitionActor::System { event: SystemEvent::Offer }, Ringing) => match from {
            Offline => Deny(DenialReason::NotRegistered),
            Busy => Deny(DenialReason::NotPermittedForActor),
            _ if !ctx.registered => Deny(DenialReason::NotRegistered),
            // Idle / Away / Dnd / Ringing (rebind) / Wrapup (ACW offer).
            _ => Apply,
        },
        (TransitionActor::System { event: SystemEvent::Answer }, Busy) => {
            if !call_matches(ctx.target_call) {
                Deny(DenialReason::CallMismatch)
            } else {
                match from {
                    Ringing => Apply,
                    // Attended takeover: the replacement call re-occupies the
                    // seat the superseded call held.
                    Wrapup if req.intent == TransitionIntent::Replaced => Apply,
                    _ => Deny(DenialReason::NotPermittedForActor),
                }
            }
        }
        (TransitionActor::System { event: SystemEvent::Hangup }, Wrapup) => match from {
            Busy if ctx.wrapup_configured && call_matches(ctx.target_call) => Apply,
            _ => Deny(DenialReason::NotPermittedForActor),
        },
        (TransitionActor::System { event: SystemEvent::Hangup }, Idle) => match from {
            Busy if call_matches(ctx.target_call) => Apply,
            _ => Deny(DenialReason::NotPermittedForActor),
        },
        // Ringing ends without an answer: return to the interrupted intent.
        (
            TransitionActor::System {
                event: SystemEvent::Reject | SystemEvent::Redirect | SystemEvent::NoAnswerTimeout,
            },
            _,
        ) if from == Ringing => {
            if !call_matches(ctx.target_call) {
                Deny(DenialReason::CallMismatch)
            } else if Some(to) == ctx.interrupted_intent.or(Some(Idle)) {
                Apply
            } else {
                Deny(DenialReason::NotPermittedForActor)
            }
        }
        // ------------------------------------------------------------------
        // Registration-driven Idle.
        // ------------------------------------------------------------------
        (TransitionActor::System { event: SystemEvent::Register }, Idle) => match from {
            Offline if ctx.registered => Apply,
            Offline => Deny(DenialReason::NotRegistered),
            _ => Deny(DenialReason::NotPermittedForActor),
        },
        // ------------------------------------------------------------------
        // User-owned states.
        // ------------------------------------------------------------------
        (TransitionActor::User { .. }, Away | Dnd) => match from {
            Idle | Away | Dnd => Apply,
            Offline => Deny(DenialReason::NotRegistered),
            _ => Deny(DenialReason::NotPermittedForActor),
        },
        (TransitionActor::User { channel: UserChannel::UaPublish }, Idle) => match from {
            Offline => Deny(DenialReason::NotRegistered),
            // g2a: a device PUBLISH must not flip an API-set break.
            Away => Deny(DenialReason::BusinessBreakHeld),
            Dnd => Apply,
            _ => Deny(DenialReason::NotPermittedForActor),
        },
        (TransitionActor::User { channel: UserChannel::Api }, Idle) => match from {
            Offline => Deny(DenialReason::NotRegistered),
            Away | Dnd | Wrapup => Apply,
            _ => Deny(DenialReason::NotPermittedForActor),
        },
        // ------------------------------------------------------------------
        // Offline.
        // ------------------------------------------------------------------
        (
            TransitionActor::User { .. } | TransitionActor::System { event: SystemEvent::Unregister },
            Offline,
        ) => match from {
            Ringing | Busy => Deny(DenialReason::DeferredWhileInCall),
            _ => Apply,
        },
        (TransitionActor::Watchdog { kind: WatchdogKind::DurableLoss }, Offline) => Apply,
        (TransitionActor::Watchdog { kind: WatchdogKind::ForceCorrection }, Idle | Offline) => Apply,
        // ------------------------------------------------------------------
        // Timers.
        // ------------------------------------------------------------------
        (TransitionActor::Timer { kind: TimerKind::WrapupExpiry }, Idle) => match from {
            Wrapup => Apply,
            _ => Deny(DenialReason::NotPermittedForActor),
        },
        _ => Deny(DenialReason::NotPermittedForActor),
    }
}

/// One audit record per evaluated transition — the fixed input of the audit
/// log: every state change is attributable to a channel, a call event, a
/// timer or the watchdog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransitionAuditEvent {
    pub actor: TransitionActor,
    pub intent: TransitionIntent,
    pub from: PresenceKind,
    pub to: PresenceKind,
    pub decision: Decision,
}

/// Receiver of [`TransitionAuditEvent`]s. Implemented by the audit log; the
/// engine itself never persists anything.
pub trait TransitionAuditSink: Send + Sync {
    fn record(&self, event: TransitionAuditEvent);
}

/// Evaluate + report. The one call a committer makes.
pub fn evaluate(
    current: &PresenceState,
    req: &TransitionRequest<'_>,
    ctx: &TransitionContext<'_>,
    audit: Option<&dyn TransitionAuditSink>,
) -> Decision {
    let decision = decide(current, req, ctx);
    if let Some(sink) = audit {
        sink.record(TransitionAuditEvent {
            actor: req.actor,
            intent: req.intent,
            from: current.kind(),
            to: req.to.kind(),
            decision,
        });
    }
    decision
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(kind: PresenceKind) -> PresenceState {
        match kind {
            PresenceKind::Offline => PresenceState::Offline,
            PresenceKind::Idle => PresenceState::Idle,
            PresenceKind::Away => PresenceState::Away("break".into()),
            PresenceKind::Dnd => PresenceState::Dnd,
            PresenceKind::Ringing => PresenceState::Ringing { call_id: Some("c1".into()) },
            PresenceKind::Busy => PresenceState::Busy { call_id: Some("c1".into()) },
            PresenceKind::Wrapup => PresenceState::Wrapup { call_id: Some("c1".into()) },
        }
    }

    const KINDS: [PresenceKind; 7] = [
        PresenceKind::Offline,
        PresenceKind::Idle,
        PresenceKind::Away,
        PresenceKind::Dnd,
        PresenceKind::Ringing,
        PresenceKind::Busy,
        PresenceKind::Wrapup,
    ];

    fn ctx() -> TransitionContext<'static> {
        TransitionContext {
            registered: true,
            interrupted_intent: Some(PresenceKind::Idle),
            wrapup_configured: true,
            current_call: Some("c1"),
            target_call: Some("c1"),
        }
    }

    fn run(from: PresenceKind, to: PresenceKind, actor: TransitionActor) -> Decision {
        decide(&state(from), &TransitionRequest::new(&state(to), actor), &ctx())
    }

    /// Complete table: every (from, to, actor-class) triple is asserted
    /// against the ownership specification below. Each rule names who may
    /// perform the transition; everything unnamed is `NotPermittedForActor`.
    #[test]
    fn table_matches_ownership_specification() {
        for &from in &KINDS {
            for &to in &KINDS {
                for actor in actors() {
                    let got = run(from, to, actor);
                    let expected = expected(from, to, &actor);
                    assert_eq!(
                        got, expected,
                        "from={from:?} to={to:?} actor={actor:?}"
                    );
                }
            }
        }
    }

    fn actors() -> Vec<TransitionActor> {
        use SystemEvent::*;
        vec![
            TransitionActor::User { channel: UserChannel::UaPublish },
            TransitionActor::User { channel: UserChannel::Api },
            TransitionActor::System { event: Register },
            TransitionActor::System { event: Unregister },
            TransitionActor::System { event: Offer },
            TransitionActor::System { event: Answer },
            TransitionActor::System { event: Hangup },
            TransitionActor::System { event: Reject },
            TransitionActor::System { event: Redirect },
            TransitionActor::System { event: NoAnswerTimeout },
            TransitionActor::Timer { kind: TimerKind::WrapupExpiry },
            TransitionActor::Watchdog { kind: WatchdogKind::DurableLoss },
            TransitionActor::Watchdog { kind: WatchdogKind::ForceCorrection },
        ]
    }

    fn expected(from: PresenceKind, to: PresenceKind, actor: &TransitionActor) -> Decision {
        use Decision::*;
        use PresenceKind::*;
        use SystemEvent::*;
        use TransitionActor::*;

        if from == to {
            return NoOp;
        }
        match (actor, from, to) {
            // Registration brings an offline extension back.
            (System { event: Register }, Offline, Idle) => Apply,
            // Offers enter Ringing from any schedulable intent (and rebind).
            (System { event: Offer }, Offline, Ringing) => Deny(DenialReason::NotRegistered),
            (System { event: Offer }, Busy, Ringing) => Deny(DenialReason::NotPermittedForActor),
            (System { event: Offer }, _, Ringing) => Apply,
            // Answer.
            (System { event: Answer }, Ringing, Busy) => Apply,
            // Hangup: wrap-up or straight to idle.
            (System { event: Hangup }, Busy, Wrapup | Idle) => Apply,
            // Ringing ends: back to the interrupted intent (Idle here).
            (
                System { event: Reject | Redirect | NoAnswerTimeout },
                Ringing,
                Idle,
            ) => Apply,
            // User-owned intents.
            (User { .. }, Idle | Away | Dnd, Away | Dnd) => Apply,
            (User { channel: UserChannel::UaPublish }, Dnd, Idle) => Apply,
            (User { channel: UserChannel::Api }, Away | Dnd | Wrapup, Idle) => Apply,
            // Going offline.
            (User { .. } | System { event: Unregister }, Offline | Idle | Away | Dnd | Wrapup, Offline) => Apply,
            (System { event: Unregister }, Ringing | Busy, Offline) => Deny(DenialReason::DeferredWhileInCall),
            (User { .. }, Ringing | Busy, Offline) => Deny(DenialReason::DeferredWhileInCall),
            // Watchdog.
            (Watchdog { kind: WatchdogKind::DurableLoss }, _, Offline) => Apply,
            (Watchdog { kind: WatchdogKind::ForceCorrection }, _, Idle | Offline) => Apply,
            // Timer.
            (Timer { kind: TimerKind::WrapupExpiry }, Wrapup, Idle) => Apply,
            // The one denial that is not "wrong actor": the g2a rule.
            (User { channel: UserChannel::UaPublish }, Away, Idle) => Deny(DenialReason::BusinessBreakHeld),
            (User { .. }, Offline, Idle | Away | Dnd) => Deny(DenialReason::NotRegistered),
            _ => Deny(DenialReason::NotPermittedForActor),
        }
    }

    #[test]
    fn business_break_is_only_cleared_through_the_api_channel() {
        let current = PresenceState::Away("lunch".into());
        let idle = PresenceState::Idle;
        let req = TransitionRequest::new(&idle, TransitionActor::User { channel: UserChannel::UaPublish });
        assert_eq!(decide(&current, &req, &ctx()), Decision::Deny(DenialReason::BusinessBreakHeld));
        let req = TransitionRequest::new(&idle, TransitionActor::User { channel: UserChannel::Api });
        assert_eq!(decide(&current, &req, &ctx()), Decision::Apply);
    }

    #[test]
    fn ringing_returns_to_the_interrupted_intent() {
        let ringing = PresenceState::Ringing { call_id: Some("c1".into()) };
        let away = PresenceState::Away("break".into());
        let mut ctx = ctx();
        ctx.interrupted_intent = Some(PresenceKind::Away);
        let req = TransitionRequest::new(&away, TransitionActor::System { event: SystemEvent::Reject });
        assert_eq!(decide(&ringing, &req, &ctx), Decision::Apply);
        // Returning to Idle instead of the interrupted Away is not legal.
        let req = TransitionRequest::new(&PresenceState::Idle, TransitionActor::System { event: SystemEvent::Reject });
        assert_eq!(decide(&ringing, &req, &ctx), Decision::Deny(DenialReason::NotPermittedForActor));
    }

    #[test]
    fn going_offline_during_a_live_call_is_deferred_not_rejected_for_good() {
        let busy = PresenceState::Busy { call_id: Some("c1".into()) };
        let req = TransitionRequest::new(&PresenceState::Offline, TransitionActor::User { channel: UserChannel::Api });
        assert_eq!(decide(&busy, &req, &ctx()), Decision::Deny(DenialReason::DeferredWhileInCall));
        // The watchdog's durable-loss reclaim is not deferred.
        let req = TransitionRequest::new(&PresenceState::Offline, TransitionActor::Watchdog { kind: WatchdogKind::DurableLoss });
        assert_eq!(decide(&busy, &req, &ctx()), Decision::Apply);
    }

    #[test]
    fn call_events_must_match_the_bound_call() {
        let ringing = PresenceState::Ringing { call_id: Some("c1".into()) };
        let busy = PresenceState::Busy { call_id: Some("c2".into()) };
        let mut ctx = ctx();
        ctx.target_call = Some("c2");
        let req = TransitionRequest::new(&busy, TransitionActor::System { event: SystemEvent::Answer });
        assert_eq!(decide(&ringing, &req, &ctx), Decision::Deny(DenialReason::CallMismatch));
    }

    #[test]
    fn leaving_offline_requires_a_registration() {
        let mut ctx = TransitionContext::default();
        ctx.registered = false;
        let req = TransitionRequest::new(&PresenceState::Idle, TransitionActor::System { event: SystemEvent::Register });
        assert_eq!(decide(&PresenceState::Offline, &req, &ctx), Decision::Deny(DenialReason::NotRegistered));
    }

    #[test]
    fn payload_change_on_the_same_kind_is_not_a_noop() {
        let away = PresenceState::Away("lunch".into());
        let other = PresenceState::Away("meeting".into());
        let req = TransitionRequest::new(&other, TransitionActor::User { channel: UserChannel::Api });
        assert_eq!(decide(&away, &req, &ctx()), Decision::Apply);
    }

    #[test]
    fn evaluate_reports_every_decision_to_the_audit_sink() {
        use std::sync::{Arc, Mutex};
        #[derive(Default)]
        struct Sink(Arc<Mutex<Vec<TransitionAuditEvent>>>);
        impl TransitionAuditSink for Sink {
            fn record(&self, event: TransitionAuditEvent) {
                self.0.lock().unwrap().push(event);
            }
        }
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = Sink(log.clone());
        let req = TransitionRequest::new(&PresenceState::Idle, TransitionActor::User { channel: UserChannel::UaPublish });
        let decision = evaluate(&PresenceState::Away("x".into()), &req, &ctx(), Some(&sink));
        assert_eq!(decision, Decision::Deny(DenialReason::BusinessBreakHeld));
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].from, PresenceKind::Away);
        assert_eq!(log[0].decision, decision);
    }
}
