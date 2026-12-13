//! Graceful shutdown (drain) state.
//!
//! Once initiated, the node enters a *draining* state:
//! - REGISTER and CANCEL keep passing (a registration refresh is not new
//!   work — refusing it makes the restsend-family client recycle its whole
//!   WebSocket, cutting the call riding that connection; CANCEL has no
//!   To-tag and must stay cancellable),
//! - other out-of-dialog requests are rejected (OPTIONS and HTTP health
//!   checks reply 500, everything else 503) so the in-front load balancer
//!   stops routing here,
//! - new WebSocket SIP upgrades are refused: an evicted client has nowhere
//!   to reconnect to on this node, which is what makes the eviction final,
//! - idle WS/WSS connections (no live call) are disconnected so their
//!   clients re-home onto the surviving nodes; connections carrying calls
//!   are kept until the call ends,
//! - the process exits after the last call ends.
//!
//! The exit-wait itself lives in [`wait_until_drained`], shared by the
//! AMI `/shutdown` handler and the SIGTERM/SIGINT path in `main` —
//! `docker stop`, `systemctl stop` and the HTTP endpoint behave
//! identically.
//!
//! The flag is process-global: a PBX process has a single lifecycle.

use crate::app::AppState;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

static DRAINING: AtomicBool = AtomicBool::new(false);

/// Poll interval of [`wait_until_drained`].
const DRAIN_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Quiet period after `drained()` first reports true, so in-flight
/// teardown (BYE/ACK exchanges) completes before the exit.
const DRAIN_SETTLE: Duration = Duration::from_secs(2);

/// Enter draining mode. Returns `true` if this call performed the
/// transition (i.e. the node was not already draining), `false`
/// otherwise (idempotent repeat calls / already draining).
pub fn initiate() -> bool {
    !DRAINING.swap(true, Ordering::SeqCst)
}

/// Whether the node is currently draining (graceful shutdown in progress).
pub fn is_draining() -> bool {
    DRAINING.load(Ordering::SeqCst)
}

/// Outcome of [`wait_until_drained`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainOutcome {
    /// All calls/dialogs ended (confirmed after the settle window).
    Drained,
    /// The timeout elapsed with activity still remaining.
    Timeout,
}

/// Wait until the node is drained (no active calls and no dialogs),
/// polling `drained` once per second.
///
/// When `drained()` first turns true the wait sleeps an additional
/// settle window and re-checks, absorbing last-moment BYE/ACK races.
/// `timeout` of `None` waits indefinitely.
///
/// Does NOT cancel any token or exit the process — callers decide what
/// "done" means (AMI handler cancels the runtime token; tests assert).
#[must_use = "the outcome determines whether the exit is clean or forced"]
pub async fn wait_until_drained(
    mut drained: impl FnMut() -> bool,
    timeout: Option<Duration>,
) -> DrainOutcome {
    let deadline = timeout.map(|t| tokio::time::Instant::now() + t);
    loop {
        if drained() {
            tokio::time::sleep(DRAIN_SETTLE).await;
            if drained() {
                return DrainOutcome::Drained;
            }
        }
        if let Some(dl) = deadline
            && tokio::time::Instant::now() >= dl
        {
            return DrainOutcome::Timeout;
        }
        tokio::time::sleep(DRAIN_POLL_INTERVAL).await;
    }
}

/// Log helper for the shared drain loop: a one-line summary at the end
/// of a drain.
pub fn log_drain_outcome(outcome: DrainOutcome) {
    match outcome {
        DrainOutcome::Drained => {
            info!("Drain complete: no active calls/dialogs; exiting");
        }
        DrainOutcome::Timeout => {
            // Reached only after the cap hangup + bounded re-drain: what is
            // left is in forced teardown — exit anyway (CDRs have been sent
            // by the sessions' cleanup paths) rather than hang forever.
            warn!("Drain cap reached even after hanging up remaining calls; exiting");
        }
    }
}

/// What a DRAINING node answers to an inbound request: the status it is
/// rejected with, or `None` when it goes through normal processing.
///
/// Always passed through while draining:
/// - in-dialog requests (To-tag present) — BYE / re-INVITE / UPDATE / ACK
///   belong to work this process already owns;
/// - REGISTER — a registration refresh is not new work, and refusing it
///   makes the restsend-family client recycle its entire WebSocket (the
///   refresher reconnects the link on any REGISTER failure), which cuts
///   the call riding that connection (dev-1 2026-12-09 10:49:58);
/// - CANCEL — CANCEL carries no To-tag; rejecting it leaves a pre-drain
///   INVITE ringing with no way to hang it up.
///
/// Everything else out-of-dialog is rejected: OPTIONS with 500 (the load
/// balancer / siprouted probe signal), the rest with 503. New calls are
/// NOT accepted during a plain drain (deliberate divergence from the
/// main tree, which admits INVITE for its rolling-handover window — here
/// there is no successor, and every admitted call would extend the drain).
pub fn drain_reject_code(
    method: &rsipstack::sip::Method,
    to_tag: Option<&str>,
) -> Option<rsipstack::sip::StatusCode> {
    if !is_draining() || to_tag.is_some() {
        return None;
    }
    use rsipstack::sip::Method;
    match method {
        Method::Register | Method::Cancel => None,
        Method::Options => Some(rsipstack::sip::StatusCode::ServerInternalError),
        _ => Some(rsipstack::sip::StatusCode::ServiceUnavailable),
    }
}

/// HTTP status a draining node answers a WebSocket SIP-upgrade request
/// with. A draining node accepts NO new connections: an evicted client
/// would reconnect to the same node (a plain drain has no listener
/// takeover), re-register and be evicted again — a connect/evict loop
/// whose register/unregister event pairs storm the event consumers.
pub fn ws_upgrade_reject_code() -> Option<axum::http::StatusCode> {
    is_draining().then_some(axum::http::StatusCode::SERVICE_UNAVAILABLE)
}

/// Wire Call-IDs of the INVITE dialogs the drain waits on. See
/// [`crate::proxy::drain::live_invite_call_ids`].
fn live_invite_call_ids(
    inner: &crate::proxy::server::SipServerInner,
) -> Vec<String> {
    crate::proxy::drain::live_invite_call_ids(&inner.dialog_layer)
}

fn calls_drained(inner: &crate::proxy::server::SipServerInner) -> bool {
    inner.active_call_registry.count() == 0 && live_invite_call_ids(inner).is_empty()
}

/// Paced idle-connection eviction loop, started once when the node enters
/// drain mode. Every two seconds it disconnects WS/WSS connections that do
/// not carry a live call, so their clients re-home onto the surviving
/// nodes; connections with calls are left alone and become evictable on
/// the round after their call ends. Stops when the runtime token cancels
/// (drain over — the exit path closes whatever is left anyway).
///
/// Takes the server inner + the runtime token (not the whole AppState) so
/// the tests can drive the real loop against a bare harness.
pub fn start_idle_eviction(
    inner: std::sync::Arc<crate::proxy::server::SipServerInner>,
    token: CancellationToken,
) {
    // Drain mode can be entered from several entry points (signal, AMI
    // /shutdown which pre-initiates before spawning the drain, boot flag) —
    // the loop must spawn exactly once per process.
    if inner
        .drain_eviction_started
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    crate::utils::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(2));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = token.cancelled() => return,
                _ = ticker.tick() => {
                    if inner.active_call_registry.has_queued_calls() {
                        debug!("drain: eviction paused — queue has waiters (busy gate active)");
                        continue;
                    }
                    let live: HashSet<String> =
                        live_invite_call_ids(&inner).into_iter().collect();
                    let candidates = inner
                        .drain_conns
                        .evict_candidates(&live, crate::proxy::drain::EVICT_BATCH_CAP);
                    let mut evicted = 0usize;
                    for conn_id in candidates {
                        // Fresh state per candidate: the batch walk sleeps
                        // between slots, so the round-start snapshot is
                        // seconds stale by the last slot. A dispatch INVITE
                        // written in between must protect its connection,
                        // so ownership and the queue gate are re-checked
                        // immediately before the cancel — and there is no
                        // await between the checks and the cancel.
                        let live: HashSet<String> =
                            live_invite_call_ids(&inner).into_iter().collect();
                        let queue_busy = inner.active_call_registry.has_queued_calls();
                        if inner.drain_conns.evict_one(conn_id, &live, queue_busy) {
                            evicted += 1;
                            info!(
                                evicted,
                                remaining = inner.drain_conns.tracked_conns(),
                                "drain: idle connections evicted"
                            );
                            tokio::time::sleep(Duration::from_millis(
                                crate::proxy::drain::evict_gap_ms(),
                            ))
                            .await;
                        }
                    }
                    if evicted > 0 {
                        info!(evicted, "drain: idle connections evicted");
                    }
                }
            }
        }
    });
}

/// Shared drain-then-exit: enter drain mode (REGISTER/CANCEL pass, other
/// out-of-dialog requests rejected, idle connections evicted), wait for
/// the active calls to end, then cancel the runtime token.
///
/// Same behaviour for AMI `POST /shutdown` and the SIGTERM/SIGINT path:
/// `docker stop`, `systemctl stop` and the HTTP endpoint are
/// interchangeable. `timeout` is the effective drain timeout (already
/// resolved from `[graceful_shutdown].drain_timeout_secs` or an explicit
/// request override); `None` waits forever. On timeout the remaining calls
/// are hung up through their sessions (CDRs complete) before a short
/// bounded re-drain and the exit.
pub async fn drain_and_stop(state: &AppState, timeout: Option<Duration>) -> DrainOutcome {
    let first = initiate();
    let inner = state.sip_server().inner.clone();
    if first {
        let active_calls = inner.active_call_registry.count();
        info!(
            ?timeout,
            active_calls,
            "draining: REGISTER/CANCEL pass, other out-of-dialog requests rejected, \
             idle connections evicted; waiting for active calls to end"
        );
    } else {
        // Already draining (AMI /shutdown raced the signal): join the
        // same wait instead of cancelling now — an immediate cancel
        // would cut active calls the drain is protecting. Cancelling
        // the token afterwards is idempotent.
        info!("already draining; joining the drain wait");
    }
    // Idempotent: whoever entered drain mode first (this call, the AMI
    // handler's pre-initiate, or the boot flag) starts exactly one loop.
    start_idle_eviction(inner.clone(), state.token().clone());
    let mut outcome = wait_until_drained(|| calls_drained(&inner), timeout).await;
    if outcome == DrainOutcome::Timeout {
        let hung = crate::proxy::drain::hangup_live_calls(
            &inner.dialog_layer,
            &inner.active_call_registry,
        );
        warn!(
            hung,
            "drain timeout reached — hanging up remaining live calls so their CDRs complete"
        );
        // Let the teardowns complete and the sessions queue their records;
        // a short bounded re-drain, then the normal exit path lets the app
        // flush the call-record queue.
        outcome = wait_until_drained(|| calls_drained(&inner), Some(Duration::from_secs(30))).await;
    }
    log_drain_outcome(outcome);
    state.token().cancel();
    outcome
}

/// TEST-ONLY: clear the process-global draining flag. Never call this from
/// production code — the in-process flag has no reset outside tests.
#[doc(hidden)]
#[cfg(test)]
pub(crate) fn reset_for_tests() {
    DRAINING.store(false, Ordering::SeqCst);
}

/// TEST-ONLY lock serializing every test that flips the process-global
/// draining flag (the test runner is multi-threaded).
#[cfg(test)]
pub(crate) fn drain_state_lock() -> parking_lot::MutexGuard<'static, ()> {
    static STATE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    STATE_LOCK.lock()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn test_drain_reject_code_matrix() {
        let _guard = drain_state_lock();
        use rsipstack::sip::Method;
        use rsipstack::sip::StatusCode::*;
        let ping = Method::Other("PING".to_string());
        reset_for_tests();

        // Not draining: nothing is ever rejected.
        for (m, tag) in [
            (&Method::Register, None),
            (&Method::Invite, None),
            (&Method::Options, None),
            (&Method::Subscribe, None),
            (&Method::Cancel, None),
            (&ping, None),
        ] {
            assert_eq!(drain_reject_code(m, tag), None, "{m} while running");
        }

        initiate();

        // Always passed through, in every mode: in-dialog requests (To-tag),
        // registration refreshes and CANCEL (no To-tag — the caller's
        // hangup for a pre-drain INVITE that is still ringing).
        for (m, tag) in [
            (&Method::Register, None),
            (&Method::Cancel, None),
            (&Method::Invite, Some("peer-tag")),
            (&Method::Bye, Some("peer-tag")),
            (&Method::Options, Some("peer-tag")),
            (&Method::Subscribe, Some("peer-tag")),
            (&ping, Some("peer-tag")),
        ] {
            assert_eq!(drain_reject_code(m, tag), None, "{m} must pass while draining");
        }

        // Rejected while draining: OPTIONS reports 500 (LB / siprouted
        // probe), everything else out-of-dialog 503. INVITE is deliberately
        // rejected in the plain drain — no successor exists to take new
        // calls, and every admitted call would extend the drain.
        assert_eq!(drain_reject_code(&Method::Options, None), Some(ServerInternalError));
        assert_eq!(drain_reject_code(&Method::Invite, None), Some(ServiceUnavailable));
        assert_eq!(drain_reject_code(&Method::Subscribe, None), Some(ServiceUnavailable));
        assert_eq!(drain_reject_code(&Method::Message, None), Some(ServiceUnavailable));
        assert_eq!(drain_reject_code(&ping, None), Some(ServiceUnavailable));

        // The WS upgrade gate follows the same flag.
        assert_eq!(ws_upgrade_reject_code(), Some(axum::http::StatusCode::SERVICE_UNAVAILABLE));

        reset_for_tests();
        assert_eq!(ws_upgrade_reject_code(), None, "upgrade gate only while draining");
    }

    #[test]
    fn test_initiate_and_is_draining() {
        let _guard = drain_state_lock();
        // Reset for test isolation.
        DRAINING.store(false, Ordering::SeqCst);
        assert!(!is_draining());
        assert!(initiate());
        assert!(is_draining());
        // Idempotent: second call returns false.
        assert!(!initiate());
        assert!(is_draining());
        DRAINING.store(false, Ordering::SeqCst);
        assert!(!is_draining());
    }

    #[tokio::test(start_paused = true)]
    async fn test_wait_until_drained_immediate() {
        let n = AtomicUsize::new(0);
        let outcome = wait_until_drained(|| n.load(Ordering::Relaxed) == 0, None).await;
        assert_eq!(outcome, DrainOutcome::Drained);
    }

    #[tokio::test(start_paused = true)]
    async fn test_wait_until_drained_settle_recheck() {
        // "Empty" once, then busy again during the settle window — must
        // keep waiting instead of exiting on the first true.
        let checks = AtomicUsize::new(0);
        let probe = || {
            let c = checks.fetch_add(1, Ordering::Relaxed);
            // Polls: busy, busy, empty → settle re-check: busy again,
            // then busy, empty → settle re-check: empty → Drained.
            !matches!(c, 0 | 1 | 3 | 4)
        };
        let outcome = wait_until_drained(probe, None).await;
        assert_eq!(outcome, DrainOutcome::Drained);
        assert!(checks.load(Ordering::Relaxed) >= 6);
    }

    #[tokio::test(start_paused = true)]
    async fn test_wait_until_drained_timeout() {
        let outcome = wait_until_drained(|| false, Some(Duration::from_secs(10))).await;
        assert_eq!(outcome, DrainOutcome::Timeout);
    }

    #[test]
    fn test_graceful_config_defaults() {
        let cfg = crate::config::GracefulShutdownConfig::default();
        assert_eq!(cfg.drain_timeout_secs, 300);
        assert!(!cfg.enabled_at_startup);
        assert_eq!(
            cfg.effective_timeout(),
            Some(Duration::from_secs(300)),
            "default must be a finite 300s timeout"
        );
        let mut infinite = cfg.clone();
        infinite.drain_timeout_secs = 0;
        assert_eq!(infinite.effective_timeout(), None, "0 means wait forever");
    }
}
