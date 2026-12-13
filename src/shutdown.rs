//! Graceful shutdown (drain) state.
//!
//! Once initiated, the node enters a *draining* state:
//! - REGISTER and CANCEL keep passing (a registration refresh is not new
//!   work — refusing it makes the restsend-family client recycle its whole
//!   WebSocket, cutting the call riding that connection; CANCEL has no
//!   To-tag and must stay cancellable),
//! - it stops accepting new requests (SIP layer replies 503, OPTIONS and
//!   HTTP health checks reply 500) — the SIP 5xx is switched off by
//!   `[rolling] drain_reply_5xx = false`, see [`drain_reply_5xx`],
//! - new WebSocket SIP upgrades are refused: an evicted client has nowhere
//!   to reconnect to on this node, which is what makes the eviction final,
//! - idle WS/WSS connections (no live call) are disconnected so their
//!   clients re-home onto the surviving nodes; connections carrying calls
//!   are kept until the call ends,
//! - existing calls are allowed to finish,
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

/// Whether a draining node answers SIP with 5xx (503 to out-of-dialog
/// requests, 500 to OPTIONS) to signal "take me out of rotation". Process
/// global like [`DRAINING`]; set once at startup from
/// `[rolling] drain_reply_5xx` (default: on).
static DRAIN_REPLY_5XX: AtomicBool = AtomicBool::new(true);

/// Startup wiring for `[rolling] drain_reply_5xx`.
pub fn set_drain_reply_5xx(reply: bool) {
    DRAIN_REPLY_5XX.store(reply, Ordering::SeqCst);
}

/// Whether a draining node answers SIP requests with 5xx just because it is
/// draining. Off, the node keeps answering exactly as in steady state: in a
/// rolling handover the successor already owns the public listeners, so
/// these replies would only reach clients that still hold a connection on
/// the draining process and would turn their normally-successful requests
/// (OPTIONS keepalive, MESSAGE) into errors.
pub fn drain_reply_5xx() -> bool {
    DRAIN_REPLY_5XX.load(Ordering::SeqCst)
}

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

/// What a DRAINING node answers to an inbound request: the status it is
/// rejected with, or `None` when it goes through normal processing.
///
/// Passed through in every mode, whatever the configuration says:
/// - in-dialog requests (To-tag present) — BYE / re-INVITE / UPDATE / ACK
///   belong to work this process already owns;
/// - REGISTER: a registration refresh is not new work, and refusing it
///   strands every WebSocket agent whose periodic re-register lands here
///   (dev-1 2026-12-09 10:49:58);
/// - INVITE and its CANCEL (2026-12-10 lc2enl4en): the idle-connection
///   eviction re-homes idle agents on the successor, but a connection WITH a
///   live call is kept, and a call placed on it is unreachable from the
///   successor. The draining process serves it; the drain cap still bounds
///   its lifetime. CANCEL has no To-tag (the INVITE has no final response
///   yet) — rejecting it would make the hangup button dead while the INVITE
///   keeps ringing.
///
/// Everything else out-of-dialog is rejected only while
/// `[rolling] drain_reply_5xx` is on (the default; meant for load balancers
/// that probe with OPTIONS): OPTIONS with 500, the rest with 503. A node
/// that nothing probes this way turns it off — in a rolling handover the
/// successor already owns the public listeners, so these replies reach only
/// clients that still hold a connection on the draining process and merely
/// turn requests that succeed in steady state (OPTIONS keepalive, MESSAGE)
/// into errors for the rest of the window.
pub fn drain_reject_code(
    method: &rsipstack::sip::Method,
    to_tag: Option<&str>,
) -> Option<rsipstack::sip::StatusCode> {
    if !is_draining() || to_tag.is_some() || !drain_reply_5xx() {
        return None;
    }
    use rsipstack::sip::Method;
    match method {
        Method::Register | Method::Invite | Method::Cancel => None,
        Method::Options => Some(rsipstack::sip::StatusCode::ServerInternalError),
        _ => Some(rsipstack::sip::StatusCode::ServiceUnavailable),
    }
}

/// TEST-ONLY: clear the process-global draining flag. The in-process
/// rolling handover e2e runs two generations inside one process — the
/// predecessor's drain must not leak the draining state into the successor
/// that shares the address space. Production processes never call this.
#[doc(hidden)]
pub fn reset_for_tests() {
    DRAINING.store(false, Ordering::SeqCst);
    DRAIN_REPLY_5XX.store(true, Ordering::SeqCst);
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
    use std::sync::Mutex;

    /// `DRAINING` / `DRAIN_REPLY_5XX` are process-global: every test that
    /// writes them holds this lock (the test runner is multi-threaded).
    static STATE_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_drain_reject_code_matrix() {
        let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
            (&ping, None),
        ] {
            assert_eq!(drain_reject_code(m, tag), None, "{m} while running");
        }

        initiate();

        // Always passed through, in every mode.
        for (m, tag) in [
            (&Method::Register, None),
            (&Method::Invite, None),
            (&Method::Cancel, None),
            (&Method::Options, Some("peer-tag")),
            (&Method::Bye, Some("peer-tag")),
            (&Method::Subscribe, Some("peer-tag")),
            (&ping, Some("peer-tag")),
        ] {
            assert_eq!(drain_reject_code(m, tag), None, "{m} must pass while draining");
        }

        // Default (on): the load-balancer semantics.
        assert_eq!(drain_reject_code(&Method::Options, None), Some(ServerInternalError));
        assert_eq!(drain_reject_code(&Method::Subscribe, None), Some(ServiceUnavailable));
        assert_eq!(drain_reject_code(&Method::Message, None), Some(ServiceUnavailable));
        assert_eq!(drain_reject_code(&ping, None), Some(ServiceUnavailable));

        // Opted out: nothing is rejected just because the node is draining.
        set_drain_reply_5xx(false);
        for m in [&Method::Options, &Method::Subscribe, &Method::Message, &ping] {
            assert_eq!(drain_reject_code(m, None), None, "{m} with drain_reply_5xx off");
        }
        // ... and the always-passed set is unchanged.
        assert_eq!(drain_reject_code(&Method::Register, None), None);

        reset_for_tests();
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

    #[test]
    fn test_drain_reply_5xx_switch() {
        let _guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_drain_reply_5xx(true);
        assert!(drain_reply_5xx(), "default: a draining node answers 5xx");
        set_drain_reply_5xx(false);
        assert!(!drain_reply_5xx());
        set_drain_reply_5xx(true);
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
        assert_eq!(cfg.drain_timeout_secs, 3600);
        assert!(!cfg.enabled_at_startup);
        assert_eq!(
            cfg.effective_timeout(),
            Some(Duration::from_secs(3600)),
            "default must be a finite 3600s timeout (aligned with max_call_duration)"
        );
        let mut infinite = cfg.clone();
        infinite.drain_timeout_secs = 0;
        assert_eq!(infinite.effective_timeout(), None, "0 means wait forever");
    }
}
