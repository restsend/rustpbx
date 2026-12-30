//! Graceful shutdown (drain) state.
//!
//! Once initiated, the node enters a *draining* state:
//! - REGISTER and CANCEL keep passing (a registration refresh is not new
//!   work — refusing it makes the restsend-family client recycle its whole
//!   WebSocket, cutting the call riding that connection; CANCEL has no
//!   To-tag and must stay cancellable),
//! - reversible drains may keep admitting initial INVITEs during withdrawal,
//! - out-of-dialog keepalives may go unanswered during withdrawal,
//! - other out-of-dialog requests are rejected (OPTIONS and HTTP health
//!   checks reply 500, everything else 503) so the in-front load balancer
//!   stops routing here,
//! - new WebSocket SIP upgrades are refused: an evicted client has nowhere
//!   to reconnect to on this node, which is what makes the eviction final,
//! - idle WS/WSS connections (no live call) are disconnected so their
//!   clients re-home onto the surviving nodes; connections carrying calls
//!   are kept until the call ends,
//! - only real shutdown waits for calls to finish and exits.
//!
//! The exit-wait itself lives in [`wait_until_drained`], shared by the
//! AMI `/shutdown` handler and the SIGTERM/SIGINT path in `main` —
//! `docker stop`, `systemctl stop` and the HTTP endpoint behave
//! identically.
//!
//! The mode is process-global: a PBX process has a single lifecycle.

use crate::app::AppState;
use chrono::{DateTime, Utc};
use rsipstack::transaction::key::TransactionKey;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

static LIFECYCLE: parking_lot::Mutex<Lifecycle> = parking_lot::Mutex::new(Lifecycle {
    mode: Mode::Running,
    generation: 0,
    sample_seq: 0,
    accepted_invites_total: 0,
    accept_invites: false,
    last_release: None,
});

static BOOT_ID: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| uuid::Uuid::new_v4().to_string());

struct Lifecycle {
    mode: Mode,
    generation: u64,
    sample_seq: u64,
    accepted_invites_total: u64,
    accept_invites: bool,
    last_release: Option<(String, String)>,
}

enum Mode {
    Running,
    Maintenance,
    Draining {
        id: String,
        operation: String,
    },
    Releasing {
        id: String,
        operation: String,
        done: CancellationToken,
    },
    Stopping,
}

/// One slot per configured transport peer. A vacant slot is authorized but
/// has never sent a probe; it must not be counted as a live probe source.
#[derive(Default)]
pub(crate) struct DrainProbes(parking_lot::Mutex<BTreeMap<String, Option<ProbeTimes>>>);

#[derive(Default, serde::Serialize)]
struct ProbeTimes {
    source: String,
    #[serde(skip)]
    transactions: Vec<(TransactionKey, Instant)>,
    first_ok_at: Option<DateTime<Utc>>,
    last_ok_at: Option<DateTime<Utc>>,
    silent_received: u64,
    silent_unique: Option<u64>,
    first_silent_at: Option<DateTime<Utc>>,
    last_silent_at: Option<DateTime<Utc>>,
}

pub(crate) enum ProbeAction {
    Normal,
    Observe(String, u64),
    Silent,
}

impl DrainProbes {
    pub(crate) fn configure(&self, sources: Vec<String>) {
        let peers = sources
            .into_iter()
            .map(|s| (s, None))
            .collect::<BTreeMap<_, _>>();
        let mut current = self.0.lock();
        if !current.keys().eq(peers.keys()) {
            *current = peers;
        }
    }

    pub(crate) fn forget_sources(&self) {
        for slot in self.0.lock().values_mut() {
            *slot = None;
        }
    }

    fn reset(&self) {
        for probe in self.0.lock().values_mut().flatten() {
            probe.first_ok_at = None;
            probe.last_ok_at = None;
            probe.silent_received = 0;
            probe.silent_unique = Some(0);
            probe.first_silent_at = None;
            probe.last_silent_at = None;
        }
    }

    pub(crate) fn receive(
        &self,
        ip: Option<std::net::IpAddr>,
        endpoint: &str,
        key: Option<&TransactionKey>,
        lifetime: Duration,
    ) -> ProbeAction {
        let state = LIFECYCLE.lock();
        let action = if state.withdrawing() {
            ProbeAction::Silent
        } else {
            ProbeAction::Normal
        };
        let Some(ip) = ip else { return action };
        let mut peers = self.0.lock();
        let source = if peers.contains_key(endpoint) {
            endpoint.to_owned()
        } else {
            ip.to_string()
        };
        let Some(slot) = peers.get_mut(&source) else {
            return action;
        };
        let times = slot.get_or_insert_with(|| ProbeTimes {
            source,
            silent_unique: Some(0),
            ..Default::default()
        });
        if matches!(action, ProbeAction::Silent) {
            times.silent_received += 1;
        }
        // Cached transactions count as arrivals but cannot advance the probe window.
        let Some(key) = key else { return action };
        // Keep overlapping UDP transactions across drain transitions for the
        // same lifetime as the endpoint cache. At capacity, keep withholding
        // replies but do not evict live keys or advance the observation window.
        let now = Instant::now();
        times.transactions.retain(|(_, at)| now.duration_since(*at) < lifetime);
        if times.transactions.iter().any(|(seen, _)| seen == key) {
            return action;
        }
        if times.transactions.len() >= 32 {
            // A missing transaction key makes this round's unique count unknowable.
            if matches!(action, ProbeAction::Silent) {
                times.silent_unique = None;
            }
            return action;
        }
        times.transactions.push((key.clone(), now));
        if matches!(state.mode, Mode::Running) {
            return ProbeAction::Observe(times.source.clone(), state.generation);
        }
        if matches!(action, ProbeAction::Silent) {
            times.silent_unique = times.silent_unique.map(|n| n + 1);
            Self::observe(
                &mut times.first_silent_at,
                &mut times.last_silent_at,
                Some(Utc::now()),
            );
        }
        action
    }

    // Neither a failed reply nor a probe after a gap can complete a previous window.
    fn observe(
        first: &mut Option<DateTime<Utc>>,
        last: &mut Option<DateTime<Utc>>,
        now: Option<DateTime<Utc>>,
    ) {
        const MAX_GAP: chrono::Duration = chrono::Duration::seconds(90);
        if !matches!((*last, now), (Some(prev), Some(at)) if at >= prev && at - prev <= MAX_GAP) {
            *first = now;
        }
        *last = now;
    }

    pub(crate) fn replied(&self, source: &str, generation: u64, ok: bool) {
        let state = LIFECYCLE.lock();
        if !matches!(state.mode, Mode::Running) || state.generation != generation {
            return;
        }
        if let Some(Some(times)) = self.0.lock().get_mut(source) {
            Self::observe(
                &mut times.first_ok_at,
                &mut times.last_ok_at,
                ok.then(Utc::now),
            );
        }
    }

    pub(crate) fn snapshot(&self) -> Option<serde_json::Value> {
        let silent = LIFECYCLE.lock().withdrawing();
        let peers = self.0.lock();
        (!peers.is_empty()).then(|| {
            serde_json::json!({
                "silent": silent,
                "allowed_sources": peers.keys().collect::<Vec<_>>(),
                "sources": peers.values().flatten().collect::<Vec<_>>(),
            })
        })
    }
}

impl Lifecycle {
    fn withdrawing(&self) -> bool {
        self.accept_invites && matches!(self.mode, Mode::Draining { .. } | Mode::Releasing { .. })
    }
}

pub(crate) struct DrainStatus {
    pub mode: &'static str,
    pub generation: u64,
    pub boot_id: &'static str,
    pub drain_id: Option<String>,
    pub sample_seq: u64,
    pub accepted_invites_total: u64,
}

pub(crate) fn drain_status() -> DrainStatus {
    snapshot(&mut LIFECYCLE.lock())
}

fn snapshot(state: &mut Lifecycle) -> DrainStatus {
    state.sample_seq += 1;
    let (mode, drain_id) = identity(state);
    DrainStatus {
        mode,
        generation: state.generation,
        boot_id: BOOT_ID.as_str(),
        drain_id: drain_id.map(str::to_owned),
        sample_seq: state.sample_seq,
        accepted_invites_total: state.accepted_invites_total,
    }
}

fn identity(state: &Lifecycle) -> (&'static str, Option<&str>) {
    match &state.mode {
        Mode::Running => ("running", None),
        Mode::Maintenance => ("maintenance", None),
        Mode::Stopping => ("stopping", None),
        Mode::Draining { id, .. } => ("draining", Some(id.as_str())),
        Mode::Releasing { id, .. } => ("releasing", Some(id.as_str())),
    }
}

impl DrainStatus {
    pub(crate) fn is_current(&self) -> bool {
        let state = LIFECYCLE.lock();
        state.generation == self.generation
            && state.accepted_invites_total == self.accepted_invites_total
            && identity(&state) == (self.mode, self.drain_id.as_deref())
    }
}

/// Reserve before writing configuration, without holding the lifecycle lock during I/O.
pub(crate) fn request_reload(
    app: AppState,
    persist: impl FnOnce() -> Result<(), axum::response::Response>,
) -> Result<(), axum::response::Response> {
    use axum::response::IntoResponse;

    {
        let state = LIFECYCLE.lock();
        if !matches!(state.mode, Mode::Running | Mode::Maintenance)
            || app.reload_requested.swap(true, Ordering::Relaxed)
        {
            return Err(axum::http::StatusCode::CONFLICT.into_response());
        }
    }
    if let Err(error) = persist() {
        app.reload_requested.store(false, Ordering::Relaxed);
        return Err(error);
    }
    // Allow the HTTP response to flush. A shutdown can supersede this reload.
    crate::utils::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if app.reload_requested.load(Ordering::Relaxed) {
            app.token().cancel();
        }
    });
    Ok(())
}

pub(crate) fn start_drain(
    app: &AppState,
    boot: &str,
    generation: u64,
    operation: String,
) -> Option<DrainStatus> {
    let mut state = LIFECYCLE.lock();
    if boot != BOOT_ID.as_str()
        || app.token().is_cancelled()
        || app.reload_requested.load(Ordering::Relaxed)
    {
        return None;
    }
    match &state.mode {
        Mode::Running if state.generation == generation => {
            app.sip_server().inner.data_context.drain_probes.reset();
            state.generation += 1;
            state.accept_invites = app.config().accept_invites_during_drain();
            state.mode = Mode::Draining {
                id: uuid::Uuid::new_v4().to_string(),
                operation,
            };
            start_idle_eviction(app.sip_server().inner.clone(), app.token().clone());
        }
        Mode::Draining {
            operation: current, ..
        } if *current == operation
            && generation.checked_add(1) == Some(state.generation)
            && app
                .sip_server()
                .inner
                .drain_eviction_started
                .load(Ordering::SeqCst) => {}
        _ => return None,
    }
    Some(snapshot(&mut state))
}

pub(crate) async fn release_drain(
    app: &AppState,
    boot: &str,
    id: String,
    operation: String,
) -> Option<DrainStatus> {
    if boot != BOOT_ID.as_str() || app.token().is_cancelled() {
        return None;
    }
    let done = {
        let mut state = LIFECYCLE.lock();
        // An in-process app reload retires the old eviction worker.
        // Never wait for its acknowledgement or reopen the new runtime.
        if !matches!(state.mode, Mode::Running)
            && !app
                .sip_server()
                .inner
                .drain_eviction_started
                .load(Ordering::SeqCst)
        {
            return None;
        }
        match &state.mode {
            Mode::Draining { id: current, .. } if current == &id => {
                let done = CancellationToken::new();
                state.mode = Mode::Releasing {
                    id: id.clone(),
                    operation: operation.clone(),
                    done: done.clone(),
                };
                done
            }
            Mode::Releasing {
                id: current,
                operation: pending,
                done,
            } if current == &id && pending == &operation => done.clone(),
            Mode::Running
                if state.last_release.as_ref() == Some(&(id.clone(), operation.clone())) =>
            {
                return Some(snapshot(&mut state));
            }
            _ => return None,
        }
    };
    // The worker owns the transition. A lost HTTP connection cannot leave
    // the node permanently stuck half-way through a release.
    done.cancelled().await;
    let mut state = LIFECYCLE.lock();
    (matches!(state.mode, Mode::Running) && state.last_release.as_ref() == Some(&(id, operation)))
        .then(|| snapshot(&mut state))
}

fn finish_release(inner: &crate::proxy::server::SipServerInner) -> bool {
    let mut state = LIFECYCLE.lock();
    let Mode::Releasing {
        id,
        operation,
        done,
    } = &state.mode
    else {
        return false;
    };
    let receipt = (id.clone(), operation.clone());
    done.cancel();
    inner.drain_eviction_started.store(false, Ordering::SeqCst);
    inner.data_context.drain_probes.reset();
    state.last_release = Some(receipt);
    state.mode = Mode::Running;
    true
}

/// Startup maintenance must survive any operational release.
pub fn enter_maintenance() {
    let mut state = LIFECYCLE.lock();
    if matches!(state.mode, Mode::Running) {
        state.mode = Mode::Maintenance;
    }
}

/// Poll interval of [`wait_until_drained`].
const DRAIN_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Quiet period after `drained()` first reports true, so in-flight
/// teardown (BYE/ACK exchanges) completes before the exit.
const DRAIN_SETTLE: Duration = Duration::from_secs(2);

/// Irreversibly take over a maintenance or operational drain.
pub fn initiate() -> bool {
    initiate_stop(None)
}

pub(crate) fn initiate_stop(app: Option<&AppState>) -> bool {
    let mut state = LIFECYCLE.lock();
    if let Some(app) = app {
        app.reload_requested.store(false, Ordering::Relaxed);
    }
    match &state.mode {
        Mode::Stopping => return false,
        Mode::Releasing { done, .. } => done.cancel(),
        _ => {}
    }
    state.mode = Mode::Stopping;
    true
}

pub fn is_draining() -> bool {
    !matches!(LIFECYCLE.lock().mode, Mode::Running)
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
/// Other OPTIONS return 500 during withdrawal. Count initial INVITE admissions
/// under the same lock as drain transitions, including during propagation
/// when enabled. Maintenance and final shutdown always reject new calls.
pub fn drain_reject_code(
    method: &rsipstack::sip::Method,
    to_tag: Option<&str>,
) -> Option<rsipstack::sip::StatusCode> {
    use rsipstack::sip::Method;
    if to_tag.is_some() {
        return None;
    }
    let mut state = LIFECYCLE.lock();
    if matches!(state.mode, Mode::Running)
        || (*method == Method::Invite && state.withdrawing())
    {
        if *method == Method::Invite {
            state.accepted_invites_total += 1;
        }
        return None;
    }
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
pub(crate) fn live_invite_call_ids(inner: &crate::proxy::server::SipServerInner) -> Vec<String> {
    let mut ids = Vec::new();
    inner
        .drain_conns
        .visit_live_invites(&inner.dialog_layer, |id, _| ids.push(id));
    ids
}

fn calls_drained(inner: &crate::proxy::server::SipServerInner) -> bool {
    live_invite_call_ids(inner).is_empty() && inner.active_call_registry.count() == 0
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
    // at most one loop can own eviction at any time.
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
                    if finish_release(&inner) {
                        return;
                    }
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
                        if token.is_cancelled() || finish_release(&inner) {
                            return;
                        }
                        if inner.drain_conns.evict_if_idle(
                            conn_id,
                            || crate::proxy::drain::live_invite_call_ids(&inner.dialog_layer),
                            || inner.active_call_registry.has_queued_calls(),
                        ) {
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
    let first = initiate_stop(Some(state));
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

/// Reset the process-wide lifecycle between serialized tests.
#[doc(hidden)]
#[cfg(test)]
pub(crate) fn reset_for_tests() {
    let mut state = LIFECYCLE.lock();
    state.mode = Mode::Running;
    state.generation = 0;
    state.accepted_invites_total = 0;
    state.accept_invites = false;
    state.last_release = None;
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
    fn drain_probe_dedup_expires_and_does_not_evict_live_keys() {
        use crate::proxy::tests::common::create_test_request;
        use rsipstack::{sip::Method, transaction::key::TransactionRole};
        let _guard = drain_state_lock();
        reset_for_tests();
        let probes = DrainProbes::default();
        let peer = "192.0.2.10";
        let ip = Some(peer.parse().unwrap());
        probes.configure(vec![peer.into()]);
        let new_key = || {
            let req = create_test_request(Method::Options, "test", None, peer, None);
            TransactionKey::from_request(&req, TransactionRole::Server).unwrap()
        };
        let lifetime = Duration::from_secs(32);
        let first = new_key();
        assert!(matches!(
            probes.receive(ip, peer, Some(&first), lifetime),
            ProbeAction::Observe(..)
        ));
        for _ in 1..32 {
            assert!(matches!(
                probes.receive(ip, peer, Some(&new_key()), lifetime),
                ProbeAction::Observe(..)
            ));
        }
        assert!(matches!(
            probes.receive(ip, peer, Some(&new_key()), lifetime),
            ProbeAction::Normal
        ));
        assert!(matches!(
            probes.receive(ip, peer, Some(&first), lifetime),
            ProbeAction::Normal
        ));
        {
            let mut state = LIFECYCLE.lock();
            state.accept_invites = true;
            state.mode = Mode::Draining {
                id: "test".into(),
                operation: "start".into(),
            };
        }
        probes.receive(ip, peer, Some(&new_key()), lifetime);
        let snapshot = probes.snapshot().unwrap();
        reset_for_tests();
        assert_eq!(snapshot["sources"][0]["silent_received"], 1);
        assert!(snapshot["sources"][0]["silent_unique"].is_null());
        assert!(matches!(
            probes.receive(ip, peer, Some(&first), Duration::ZERO),
            ProbeAction::Observe(..)
        ));
    }

    #[test]
    fn drain_probe_after_gap_needs_two_fresh_replies() {
        let _guard = drain_state_lock();
        reset_for_tests();
        let probes = DrainProbes::default();
        let source = "192.0.2.10".to_owned();
        let stale = Utc::now() - chrono::Duration::seconds(91);
        probes.0.lock().insert(
            source.clone(),
            Some(ProbeTimes {
                source: source.clone(),
                first_ok_at: Some(stale),
                last_ok_at: Some(stale),
                ..Default::default()
            }),
        );
        probes.replied(&source, 0, true);
        let peers = probes.0.lock();
        let evidence = peers[&source].as_ref().unwrap();
        assert_ne!(evidence.last_ok_at, Some(stale));
        assert_eq!(evidence.first_ok_at, evidence.last_ok_at);
    }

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
        reset_for_tests();
        assert!(!is_draining());
        assert!(initiate());
        assert!(is_draining());
        // Idempotent: second call returns false.
        assert!(!initiate());
        assert!(is_draining());
        reset_for_tests();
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
