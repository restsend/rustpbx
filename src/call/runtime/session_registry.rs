//! # Session Registry
//!
//! Distributed session-location registry that answers the question
//! *"which cluster node owns call X?"* — the foundation for routing
//! supervisor / console / RWI commands to the node hosting a live session.
//!
//! ## Transitional-surface verdict (C6 review)
//!
//! Three surfaces were evaluated and settled as deliberate, not transitional:
//!
//! - **Legacy alias rows** (`direction = "alias:<session_id>"`, written before
//!   the `target_session_id` column existed): the read compatibility in
//!   [`SessionInfo::canonical_session_id`] / [`SessionInfo::is_alias`] **is
//!   kept** for the mixed-version rolling window — an older peer in the same
//!   cluster still writes the prefix form, and every node must resolve the
//!   aliases it writes. The surface self-cleans: rows live at most
//!   `session_max_age_secs` (default 12h) before the age sweeper reclaims
//!   them, so once the cluster is uniformly upgraded no legacy row can exist.
//!   Removing the read early would break cross-node call lookup mid-roll.
//! - **Three backends** (noop / memory / db) are a deployment selection, not
//!   duplication: noop = single-node or explicitly disabled, memory =
//!   cluster peers with an in-process map (small deploys that accept
//!   per-node routing knowledge), db = the cluster default with shared
//!   ownership. See the backend selection in `SipServerBuilder::build`.
//! - **Not folded with `ActiveProxyCallRegistry`**: this registry answers
//!   *"which node"* (cluster ownership, sweepable rows, cross-node reads),
//!   the active-call registry answers *"give me the live handle on this
//!   node"* (process-local DashMaps holding `SipSessionHandle`s, heartbeats,
//!   context meta). Folding would force one store to serve both consistency
//!   models; see `active_call_registry.rs` for the paired verdict.
//!
//! ## Design
//!
//! - [`SessionRegistry`] is a backend-agnostic trait.  Two real backends are
//!   provided: [`DbSessionRegistry`](super::db_session_registry::DbSessionRegistry)
//!   (shared PostgreSQL/MySQL — the cluster default) and
//!   [`MemorySessionRegistry`](super::memory_session_registry::MemorySessionRegistry).
//!   [`NoopSessionRegistry`] is the single-node / disabled stub.
//!
//! - [`SessionGuard`] binds a session's registry lifecycle to an object via
//!   RAII: `register` at construction, `unregister` on `Drop`.  Cleanup runs
//!   on every exit path (normal, error, panic unwind), and `release()` provides
//!   an explicit async variant for session cleanup paths.
//!
//! - [`NodeHeartbeat`] batch-refreshes `last_updated_at` for the sessions this
//!   node still holds **live** (a single bulk update per tick, scoped to the
//!   caller-supplied live call-id list).  There is deliberately **no
//!   per-session heartbeat**, so registry write cost does not scale with
//!   concurrent call count (a 10k-call node costs ~1 batch UPDATE per 30s, not
//!   333 writes/s).  Scoping to *live* sessions is load-bearing: refreshing
//!   rows unconditionally would keep ghosts (sessions whose unregister failed,
//!   or that never terminated) alive forever and defeat the sweeper.
//!
//! - SWEA (Session With Expiry Auto-cleanup): every backend runs a background
//!   sweeper that reclaims rows whose `last_updated_at` is older than the TTL.
//!   This is the safety net for crash-without-Drop (kill -9, power loss).  A
//!   second, age-based cut ([`DEFAULT_SESSION_MAX_AGE_SECS`]) deletes rows by
//!   `started_at` regardless of freshness — the last-resort bound that keeps
//!   any possible ghost mortal.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use crate::utils;

/// Default hard ceiling for any session row regardless of heartbeat
/// freshness: rows older than this are ghosts and get swept by age even if a
/// node keeps refreshing them.  Shared with the CC monitor so the console
/// filters/flags the same cutoff the sweeper enforces.
pub const DEFAULT_SESSION_MAX_AGE_SECS: u64 = 43200;

/// Retries for the fire-and-forget `unregister` issued on
/// [`SessionGuard::drop`].  A single transient DB failure must not leave an
/// immortal row behind.
const UNREGISTER_RETRY_DELAYS: &[Duration] = &[Duration::from_secs(1), Duration::from_secs(5)];

/// Immutable routing snapshot placed in the registry at session birth.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    /// SIP Call-ID or proxy session id — the registry primary key.
    pub call_id: String,
    /// Owning PBX node, e.g. `"10.0.0.2:5060"`.
    pub node_id: String,
    pub caller: String,
    /// Regular rows: the dialed callee. Unused on alias rows except for the
    /// consult parent a marked consult's consult link carries — see
    /// [`Self::with_consult_parent`].
    pub callee: String,
    /// `"inbound"` | `"outbound"` | `"alias"` (dialog Call-ID alias row).
    pub direction: String,
    /// Alias rows: the canonical proxy session id this dialog Call-ID maps
    /// to. `None` on regular session rows. Legacy rows (pre column) stashed
    /// `"alias:<session_id>"` in `direction`; [`Self::canonical_session_id`]
    /// still understands that form.
    pub target_session_id: Option<String>,
    pub started_at: chrono::DateTime<chrono::Utc>,
}

impl SessionInfo {
    /// Minimal constructor used by callers that fill metadata later.
    pub fn new(call_id: impl Into<String>, node_id: impl Into<String>) -> Self {
        Self {
            call_id: call_id.into(),
            node_id: node_id.into(),
            caller: String::new(),
            callee: String::new(),
            direction: String::new(),
            target_session_id: None,
            started_at: chrono::Utc::now(),
        }
    }

    /// Direction marker for dialog Call-ID → proxy session id alias rows.
    /// The target id itself lives in [`Self::target_session_id`] — it can be
    /// far longer than the short `direction` enum column allows.
    pub const ALIAS_DIRECTION: &'static str = "alias";

    /// Legacy prefix written into `direction` before the dedicated
    /// `target_session_id` column existed. Kept read-compatible so rows from
    /// older deployments (non-strict SQL modes) still resolve.
    pub const ALIAS_PREFIX: &'static str = "alias:";

    /// Build a registry row that maps a SIP dialog Call-ID onto a session.
    pub fn dialog_alias(
        dialog_call_id: impl Into<String>,
        session_id: impl Into<String>,
        node_id: impl Into<String>,
    ) -> Self {
        Self {
            call_id: dialog_call_id.into(),
            node_id: node_id.into(),
            caller: String::new(),
            callee: String::new(),
            direction: Self::ALIAS_DIRECTION.to_string(),
            target_session_id: Some(session_id.into()),
            started_at: chrono::Utc::now(),
        }
    }

    /// Width of the registry's `call_id` column — the primary key.
    pub const CALL_ID_MAX_LEN: usize = 200;

    /// Key of the consult link a marked consult publishes for its caller
    /// dialog: an alias-shaped row (same table, same columns) naming the
    /// consult session and, as its consult parent, the main call. It is keyed
    /// off the DIALOG, so the node accepting a REFER against that dialog
    /// reads it directly with one primary-key lookup — whether or not the
    /// dialog also has a plain alias (a dialog whose Call-ID the session
    /// adopted as its own id has none).
    pub fn consult_link_key(dialog_call_id: &str) -> String {
        format!("consult:{dialog_call_id}")
    }

    /// Attach the consult parent to an alias row: for the consult link of a
    /// marked consult, the logical root of the main call it consults on
    /// (`callee` is otherwise unused on alias rows). Any node can then
    /// confirm, from that one row, that the dialog is a consult of a given
    /// main — never from the dialog's own shape.
    pub fn with_consult_parent(mut self, parent: impl Into<String>) -> Self {
        self.callee = parent.into();
        self
    }

    /// The consult parent this alias row carries, if any.
    pub fn consult_parent(&self) -> Option<&str> {
        (self.is_alias() && !self.callee.is_empty()).then_some(self.callee.as_str())
    }

    /// Resolve the canonical proxy session id (unwrap alias rows).
    pub fn canonical_session_id(&self) -> &str {
        if let Some(target) = self.target_session_id.as_deref() {
            return target;
        }
        // Legacy rows: the target id was stuffed into `direction`.
        self.direction
            .strip_prefix(Self::ALIAS_PREFIX)
            .unwrap_or(self.call_id.as_str())
    }

    pub fn is_alias(&self) -> bool {
        self.target_session_id.is_some()
            || self.direction == Self::ALIAS_DIRECTION
            || self.direction.starts_with(Self::ALIAS_PREFIX)
    }
}

/// Look up owner + canonical session id for a CTI call_id or dialog Call-ID.
pub async fn resolve_owner_and_session(
    registry: &SessionRegistryRef,
    call_id: &str,
) -> Option<(String, String)> {
    let info = registry.lookup(call_id).await?;
    Some((
        info.node_id.clone(),
        info.canonical_session_id().to_string(),
    ))
}

/// Errors surfaced by registry backends.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("registry unavailable: {0}")]
    Unavailable(String),
}

/// Backend-agnostic session location registry.
///
/// Implementors MUST be cheap to clone (`Arc`-wrapped) and safe to share
/// across tasks.  All methods are `async` so DB backends can block on I/O
/// without holding a lock.
#[async_trait]
pub trait SessionRegistry: Send + Sync + 'static {
    /// Upsert a session record.  Called once at session birth and idempotent —
    /// a re-register overwrites stale node ownership (e.g. after a crash the
    /// resurrected session claims the same call id on the new owner node).
    /// A dialog alias must never replace an existing canonical session.
    async fn register(&self, info: &SessionInfo) -> Result<(), RegistryError>;

    /// Claim a new canonical ID atomically, never replacing a current owner.
    async fn claim(&self, _info: &SessionInfo) -> Result<bool, RegistryError> {
        Ok(false)
    }

    /// Remove only the matching registration, never a different owner or alias target.
    /// Called on normal session end via [`SessionGuard`] RAII drop.
    async fn unregister(&self, info: &SessionInfo) -> Result<(), RegistryError>;

    /// Batch-refresh `last_updated_at` for `live_call_ids` — the sessions this
    /// node still holds live.  Rows for call ids **not** in the list are left
    /// untouched so the TTL sweeper can reclaim them (ghost protection: a
    /// session whose unregister failed must not be kept alive by the
    /// heartbeat).  Invoked by [`NodeHeartbeat`] roughly once per heartbeat
    /// interval; must be a single bulk statement, never a per-session loop.
    async fn heartbeat_node(
        &self,
        node_id: &str,
        live_call_ids: &[String],
    ) -> Result<(), RegistryError>;

    /// Which node owns `call_id`?  `None` = not found / already ended.
    async fn lookup_owner(&self, call_id: &str) -> Option<String>;

    /// Like [`Self::lookup_owner`], but distinguishes "the registry has no
    /// record of this call" (`Ok(None)`) from "the registry backend could not
    /// be queried" (`Err`).  Callers use the split to answer 404 vs 503 — a
    /// locate failure must NOT degrade into a local "call not found".
    ///
    /// Default: [`Self::lookup_owner`] (cannot fail).  Backends with real
    /// failure modes (DB) override this.
    async fn lookup_owner_checked(&self, call_id: &str) -> Result<Option<String>, RegistryError> {
        Ok(self.lookup_owner(call_id).await)
    }

    /// Full session info for `call_id`.
    async fn lookup(&self, call_id: &str) -> Option<SessionInfo>;

    /// [`Self::lookup`] with the backend's failure kept distinct from "no
    /// such session" — the same split [`Self::lookup_owner_checked`] gives
    /// [`Self::lookup_owner`]. A caller that needs the owner AND the
    /// canonical session id reads the registry once instead of twice.
    ///
    /// Default: [`Self::lookup`] (cannot fail). Backends with real failure
    /// modes (DB) override this.
    async fn lookup_checked(&self, call_id: &str) -> Result<Option<SessionInfo>, RegistryError> {
        Ok(self.lookup(call_id).await)
    }
}

/// A cheap, Send+Sync, clonable reference to any [`SessionRegistry`].
pub type SessionRegistryRef = Arc<dyn SessionRegistry>;

// ---------------------------------------------------------------------------
// Noop backend — single-node / cluster-disabled
// ---------------------------------------------------------------------------

/// Registry stub used when cluster is not configured.  Every operation is a
/// cheap no-op so callers do not need to branch on backend availability.
pub struct NoopSessionRegistry;

#[async_trait]
impl SessionRegistry for NoopSessionRegistry {
    async fn register(&self, _info: &SessionInfo) -> Result<(), RegistryError> {
        Ok(())
    }
    async fn claim(&self, _info: &SessionInfo) -> Result<bool, RegistryError> {
        Ok(true) // The caller separately reserves the process-local ID.
    }
    async fn unregister(&self, _info: &SessionInfo) -> Result<(), RegistryError> {
        Ok(())
    }
    async fn heartbeat_node(
        &self,
        _node_id: &str,
        _live_call_ids: &[String],
    ) -> Result<(), RegistryError> {
        Ok(())
    }
    async fn lookup_owner(&self, _call_id: &str) -> Option<String> {
        None
    }
    async fn lookup(&self, _call_id: &str) -> Option<SessionInfo> {
        None
    }
}

#[cfg(test)]
impl NoopSessionRegistry {
    pub(crate) async fn active_count(&self) -> usize {
        0
    }
}

// ---------------------------------------------------------------------------
// RAII session guard
// ---------------------------------------------------------------------------

/// RAII guard tying a session's registry lifecycle to an owning object.
///
/// Created once per session in `SipSession::new()`:
///
/// ```ignore
/// self._session_registry_guard = Some(
///     SessionGuard::register(registry.clone(), SessionInfo::new(id, node_id)).await?,
/// );
/// ```
///
/// On `Drop` (any exit path — normal, error, panic unwind) a fire-and-forget
/// `unregister` is issued with bounded retries
/// ([`UNREGISTER_RETRY_DELAYS`]) — a transient DB blip on the one-shot path
/// used to leave an immortal row behind.  Use [`SessionGuard::release`] when
/// an explicit async unregister is wanted (e.g. in `SipSession::cleanup`).
///
/// There is intentionally NO per-session heartbeat task here — liveness of all
/// sessions owned by a node is maintained by the single [`NodeHeartbeat`].
pub struct SessionGuard {
    info: SessionInfo,
    registry: SessionRegistryRef,
    released: bool,
    retry_delays: Vec<Duration>,
}

impl SessionGuard {
    /// Register `info` and return a guard that unregisters on drop.
    pub async fn register(
        registry: SessionRegistryRef,
        info: SessionInfo,
    ) -> Result<Self, RegistryError> {
        registry.register(&info).await?;
        Ok(Self {
            info,
            registry,
            released: false,
            retry_delays: UNREGISTER_RETRY_DELAYS.to_vec(),
        })
    }

    /// Claim `info`'s canonical id atomically (never replacing a current
    /// owner); `None` when another node already owns the id.
    pub async fn claim(
        registry: SessionRegistryRef,
        info: SessionInfo,
    ) -> Result<Option<Self>, RegistryError> {
        Ok(registry.claim(&info).await?.then(|| Self {
            info,
            registry,
            released: false,
            retry_delays: UNREGISTER_RETRY_DELAYS.to_vec(),
        }))
    }

    /// Explicitly unregister (async) and prevent the Drop from double-firing.
    pub async fn release(mut self) -> Result<(), RegistryError> {
        let result = self.registry.unregister(&self.info).await;
        self.released = true;
        result
    }

    #[cfg(test)]
    fn with_retry_delays(mut self, delays: Vec<Duration>) -> Self {
        self.retry_delays = delays;
        self
    }
}

/// Fire-and-forget `unregister` with bounded backoff retries.
fn spawn_unregister_with_retry(
    registry: SessionRegistryRef,
    info: SessionInfo,
    delays: Vec<Duration>,
) {
    utils::spawn(async move {
        let mut attempt = 1usize;
        loop {
            match registry.unregister(&info).await {
                Ok(()) => return,
                Err(e) if attempt > delays.len() => {
                    crate::db_report::report_db_write_failure(
                        "cluster_sessions",
                        "delete",
                        Some(info.call_id.as_str()),
                        &e,
                    );
                    return;
                }
                Err(_) => {
                    let delay = delays[attempt - 1];
                    tracing::debug!(call_id = %info.call_id, attempt, ?delay,
                        "session registry unregister failed (RAII drop); retrying");
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
            }
        }
    });
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        spawn_unregister_with_retry(
            self.registry.clone(),
            self.info.clone(),
            self.retry_delays.clone(),
        );
    }
}

// ---------------------------------------------------------------------------
// Per-node batch heartbeat
// ---------------------------------------------------------------------------

/// One background task per cluster node that keeps that node's sessions alive.
///
/// Every `interval` it snapshots the node's **live** call ids via
/// `live_call_ids` and issues a **single**
/// [`SessionRegistry::heartbeat_node`] call refreshing just those rows.
/// Refreshing only live sessions is what keeps ghosts mortal: a row whose
/// session is gone stops being refreshed and is reclaimed by the sweeper
/// after the TTL.  The sweeper's TTL is the crash-recovery window: a node
/// that stops heartbeating (killed) has its sessions reclaimed after TTL.
pub struct NodeHeartbeat {
    cancel: tokio_util::sync::CancellationToken,
    handle: std::sync::Mutex<Option<JoinHandle<()>>>,
}

/// Provider of the node's currently-live call ids (e.g. a snapshot of the
/// local [`crate::proxy::active_call_registry::ActiveProxyCallRegistry`]).
pub type LiveCallIdsFn = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

impl NodeHeartbeat {
    pub fn spawn(
        registry: SessionRegistryRef,
        node_id: String,
        interval: Duration,
        live_call_ids: LiveCallIdsFn,
    ) -> Self {
        let cancel = tokio_util::sync::CancellationToken::new();
        let c = cancel.clone();
        let handle = utils::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.tick().await; // skip immediate tick
            loop {
                tokio::select! {
                    _ = c.cancelled() => break,
                    _ = tick.tick() => {
                        let live = (live_call_ids)();
                        if live.is_empty() {
                            // Nothing held live locally: refresh nothing so
                            // any leftover rows age out of the TTL window.
                            tracing::debug!(node_id = %node_id,
                                "no live sessions; skipping registry heartbeat");
                            continue;
                        }
                        if let Err(e) = registry.heartbeat_node(&node_id, &live).await {
                            tracing::warn!(node_id = %node_id, error = %e,
                                "session registry node heartbeat failed");
                        }
                    }
                }
            }
        });
        Self {
            cancel,
            handle: std::sync::Mutex::new(Some(handle)),
        }
    }
}

impl Drop for NodeHeartbeat {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Ok(mut guard) = self.handle.lock() {
            if let Some(h) = guard.take() {
                h.abort();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_info_new_has_node_and_call() {
        let info = SessionInfo::new("call-1", "10.0.0.2:5060");
        assert_eq!(info.call_id, "call-1");
        assert_eq!(info.node_id, "10.0.0.2:5060");
        assert!(info.direction.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn noop_registry_is_noop() {
        let reg = NoopSessionRegistry;
        let info = SessionInfo::new("call-1", "node-1");
        reg.register(&info).await.unwrap();
        assert!(reg.lookup_owner("call-1").await.is_none());
        assert!(reg.lookup("call-1").await.is_none());
        assert_eq!(reg.active_count().await, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_guard_register_then_release() {
        // Use a real memory registry so we can observe effects.
        let reg = super::super::memory_session_registry::MemorySessionRegistry::new(
            "node-1",
            Duration::from_secs(3600),
            Duration::from_secs(DEFAULT_SESSION_MAX_AGE_SECS),
        );
        let guard = SessionGuard::register(reg.clone(), SessionInfo::new("call-1", "node-1"))
            .await
            .unwrap();
        assert_eq!(reg.active_count().await, 1);
        assert_eq!(reg.lookup_owner("call-1").await.as_deref(), Some("node-1"));

        guard.release().await.unwrap();
        assert_eq!(reg.active_count().await, 0);
        assert!(reg.lookup_owner("call-1").await.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_guard_drop_unregisters() {
        let reg = super::super::memory_session_registry::MemorySessionRegistry::new(
            "node-1",
            Duration::from_secs(3600),
            Duration::from_secs(DEFAULT_SESSION_MAX_AGE_SECS),
        );
        {
            let _guard =
                SessionGuard::register(reg.clone(), SessionInfo::new("call-drop", "node-1"))
                    .await
                    .unwrap();
            assert_eq!(reg.active_count().await, 1);
        }
        // Drop is fire-and-forget: give the spawned task a beat to run.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(reg.active_count().await, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_guard_drop_does_not_double_unregister() {
        let reg = super::super::memory_session_registry::MemorySessionRegistry::new(
            "node-1",
            Duration::from_secs(3600),
            Duration::from_secs(DEFAULT_SESSION_MAX_AGE_SECS),
        );
        let guard = SessionGuard::register(reg.clone(), SessionInfo::new("call-x", "node-1"))
            .await
            .unwrap();
        // release marks released=true, Drop later is a no-op — no panic/dupe.
        guard.release().await.unwrap();
        assert_eq!(reg.active_count().await, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dialog_alias_resolves_to_canonical_session() {
        let reg = super::super::memory_session_registry::MemorySessionRegistry::new(
            "10.0.0.1:5060",
            Duration::from_secs(3600),
            Duration::from_secs(DEFAULT_SESSION_MAX_AGE_SECS),
        );
        reg.register(&SessionInfo::new("sess-abc", "10.0.0.1:5060"))
            .await
            .unwrap();
        reg.register(&SessionInfo::dialog_alias(
            "dlg-bleg-1",
            "sess-abc",
            "10.0.0.1:5060",
        ))
        .await
        .unwrap();

        let (owner, canonical) =
            resolve_owner_and_session(&(reg.clone() as SessionRegistryRef), "dlg-bleg-1")
                .await
                .expect("alias should resolve");
        assert_eq!(owner, "10.0.0.1:5060");
        assert_eq!(canonical, "sess-abc");
    }

    #[test]
    fn session_info_alias_helpers() {
        let alias = SessionInfo::dialog_alias("dlg", "sess", "node");
        assert!(alias.is_alias());
        assert_eq!(alias.direction, SessionInfo::ALIAS_DIRECTION);
        assert_eq!(alias.target_session_id.as_deref(), Some("sess"));
        assert_eq!(alias.canonical_session_id(), "sess");
        let plain = SessionInfo::new("sess", "node");
        assert!(!plain.is_alias());
        assert_eq!(plain.canonical_session_id(), "sess");
    }

    /// The consult parent rides an alias row's otherwise unused `callee`
    /// column, so one read yields both the dialog's session and the main it
    /// consults on. A plain alias — and any regular session row — carries
    /// none, and the widest logical root a main can have fits the column
    /// (2026-09-17: a value wider than its column took the alias row down).
    #[test]
    fn session_info_alias_carries_a_consult_parent_within_its_column() {
        let alias =
            SessionInfo::dialog_alias("dlg", "sess", "node").with_consult_parent("main-root");
        assert_eq!(alias.consult_parent(), Some("main-root"));
        assert_eq!(alias.canonical_session_id(), "sess");
        assert_eq!(
            SessionInfo::dialog_alias("dlg", "sess", "node").consult_parent(),
            None
        );
        let mut regular = SessionInfo::new("sess", "node");
        regular.callee = "1002".into();
        assert_eq!(
            regular.consult_parent(),
            None,
            "a session row's callee is a number, never a parent"
        );
        let widest = "a".repeat(crate::call::session_id::CUSTOM_ID_MAX);
        let wide = SessionInfo::dialog_alias("dlg", "sess", "node").with_consult_parent(widest);
        assert_eq!(wide.consult_parent().map(str::len), Some(120));
        assert!(
            wide.callee.len() <= 160,
            "must fit the callee column (VARCHAR(160))"
        );
    }

    /// The consult link is keyed off the dialog and resolves like any alias:
    /// one read names the consult's session, its node, and the main.
    #[tokio::test]
    async fn consult_link_round_trips_the_consult_parent_in_memory() {
        let r = super::super::memory_session_registry::MemorySessionRegistry::new(
            "node-1",
            Duration::from_secs(3600),
            Duration::from_secs(7200),
        );
        // The plain alias of the same dialog stays what it always was.
        r.register(&SessionInfo::dialog_alias("dlg", "remote-consult", "node-2"))
            .await
            .unwrap();
        r.register(
            &SessionInfo::dialog_alias(
                SessionInfo::consult_link_key("dlg"),
                "remote-consult",
                "node-2",
            )
            .with_consult_parent("main-root"),
        )
        .await
        .unwrap();
        let plain = r.lookup_checked("dlg").await.unwrap().expect("plain alias");
        assert_eq!(plain.consult_parent(), None, "the plain alias carries no parent");
        let link = r
            .lookup_checked(&SessionInfo::consult_link_key("dlg"))
            .await
            .unwrap()
            .expect("consult link");
        assert!(link.is_alias());
        assert_eq!(link.node_id, "node-2");
        assert_eq!(link.canonical_session_id(), "remote-consult");
        assert_eq!(link.consult_parent(), Some("main-root"));
        assert_eq!(SessionInfo::consult_link_key("dlg"), "consult:dlg");
    }

    #[test]
    fn session_info_legacy_prefix_alias_rows_still_resolve() {
        // Rows written by older builds stuffed "alias:<session_id>" into
        // `direction` (before the `target_session_id` column existed). They
        // must keep resolving after the upgrade.
        let legacy = SessionInfo {
            direction: format!("{}sess-legacy", SessionInfo::ALIAS_PREFIX),
            target_session_id: None,
            ..SessionInfo::new("dlg-legacy", "node")
        };
        assert!(legacy.is_alias());
        assert_eq!(legacy.canonical_session_id(), "sess-legacy");
    }

    #[test]
    fn session_info_alias_direction_fits_enum_column() {
        // Regression (incident 2026-09-17): the marker stored in `direction`
        // must fit the VARCHAR(16) enum column even when the target session id
        // is a long verbatim Call-ID.
        let long_session_id = "c".repeat(200);
        let alias = SessionInfo::dialog_alias("dlg", long_session_id.clone(), "node");
        assert!(alias.direction.len() <= 16, "direction must stay enum-width");
        assert_eq!(alias.canonical_session_id(), long_session_id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn node_heartbeat_batch_refreshes_own_sessions() {
        let reg = super::super::memory_session_registry::MemorySessionRegistry::new(
            "node-1",
            Duration::from_secs(3600),
            Duration::from_secs(DEFAULT_SESSION_MAX_AGE_SECS),
        );
        let _a = SessionGuard::register(reg.clone(), SessionInfo::new("a", "node-1"))
            .await
            .unwrap();
        let _b = SessionGuard::register(reg.clone(), SessionInfo::new("b", "node-1"))
            .await
            .unwrap();
        let _c = SessionGuard::register(reg.clone(), SessionInfo::new("c", "node-2"))
            .await
            .unwrap();

        // Batch heartbeat touches only node-1's rows.
        reg.heartbeat_node("node-1", &["a".to_string(), "b".to_string()])
            .await
            .unwrap();
        let refreshed = reg
            .last_heartbeat_within("node-1", Duration::from_secs(5))
            .await;
        assert_eq!(refreshed, 2, "only node-1's own sessions are refreshed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn node_heartbeat_only_refreshes_live_ids() {
        let reg = super::super::memory_session_registry::MemorySessionRegistry::new(
            "node-1",
            Duration::from_secs(3600),
            Duration::from_secs(DEFAULT_SESSION_MAX_AGE_SECS),
        );
        let _a = SessionGuard::register(reg.clone(), SessionInfo::new("a", "node-1"))
            .await
            .unwrap();
        let _b = SessionGuard::register(reg.clone(), SessionInfo::new("b", "node-1"))
            .await
            .unwrap();

        // Only "a" is reported live: "b" must not be refreshed (ghost path —
        // it stays untouched so the TTL sweeper can reclaim it).
        reg.backdate_for_test("a", Duration::from_millis(200)).await;
        reg.backdate_for_test("b", Duration::from_millis(200)).await;
        reg.heartbeat_node("node-1", &["a".to_string()])
            .await
            .unwrap();
        assert!(
            reg.touched_within("a", Duration::from_millis(50)).await,
            "the live call id is refreshed"
        );
        assert!(
            !reg.touched_within("b", Duration::from_millis(50)).await,
            "the unlisted call id stays stale"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn node_heartbeat_spawn_scopes_to_live_ids() {
        let reg = super::super::memory_session_registry::MemorySessionRegistry::new(
            "node-1",
            Duration::from_secs(3600),
            Duration::from_secs(DEFAULT_SESSION_MAX_AGE_SECS),
        );
        let _a = SessionGuard::register(reg.clone(), SessionInfo::new("a", "node-1"))
            .await
            .unwrap();
        let _ghost = SessionGuard::register(reg.clone(), SessionInfo::new("ghost", "node-1"))
            .await
            .unwrap();

        // Live-id provider reports only "a" — the "ghost" row must never be
        // refreshed by the background heartbeat.
        let live: LiveCallIdsFn = Arc::new(|| vec!["a".to_string()]);
        let _hb = NodeHeartbeat::spawn(
            reg.clone(),
            "node-1".to_string(),
            Duration::from_millis(20),
            live,
        );
        tokio::time::sleep(Duration::from_millis(200)).await;

        // "a" is re-refreshed every 20ms tick; "ghost" was seeded once at t=0
        // and is ≥200ms stale — windows are chosen well inside those bounds.
        assert!(
            reg.touched_within("a", Duration::from_millis(100)).await,
            "live session keeps being refreshed"
        );
        assert!(
            !reg.touched_within("ghost", Duration::from_millis(100))
                .await,
            "ghost is never refreshed"
        );
    }

    /// A flaky backend must not leave an immortal row behind: the RAII drop
    /// path retries `unregister` with backoff until it succeeds.
    #[tokio::test(flavor = "multi_thread")]
    async fn session_guard_drop_retries_failed_unregister() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Flaky {
            inner: Arc<super::super::memory_session_registry::MemorySessionRegistry>,
            failures_left: AtomicUsize,
        }
        #[async_trait::async_trait]
        impl SessionRegistry for Flaky {
            async fn register(&self, info: &SessionInfo) -> Result<(), RegistryError> {
                self.inner.register(info).await
            }
            async fn unregister(&self, info: &SessionInfo) -> Result<(), RegistryError> {
                if self.failures_left.load(Ordering::SeqCst) > 0 {
                    self.failures_left.fetch_sub(1, Ordering::SeqCst);
                    return Err(RegistryError::Unavailable("db blip".into()));
                }
                self.inner.unregister(info).await
            }
            async fn heartbeat_node(
                &self,
                node_id: &str,
                live_call_ids: &[String],
            ) -> Result<(), RegistryError> {
                self.inner.heartbeat_node(node_id, live_call_ids).await
            }
            async fn lookup_owner(&self, call_id: &str) -> Option<String> {
                self.inner.lookup_owner(call_id).await
            }
            async fn lookup(&self, call_id: &str) -> Option<SessionInfo> {
                self.inner.lookup(call_id).await
            }
        }

        let inner = super::super::memory_session_registry::MemorySessionRegistry::new(
            "node-1",
            Duration::from_secs(3600),
            Duration::from_secs(DEFAULT_SESSION_MAX_AGE_SECS),
        );
        let backend = Arc::new(Flaky {
            inner: inner.clone(),
            failures_left: AtomicUsize::new(2),
        });
        let reg: SessionRegistryRef = backend.clone();
        {
            let _guard =
                SessionGuard::register(reg.clone(), SessionInfo::new("call-flaky", "node-1"))
                    .await
                    .unwrap()
                    .with_retry_delays(vec![Duration::from_millis(10), Duration::from_millis(10)]);
            assert_eq!(inner.active_count().await, 1);
        }
        // Two failures then success, with 10ms backoffs — well under 1s.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            inner.active_count().await,
            0,
            "retried unregister must land"
        );
        assert_eq!(backend.failures_left.load(Ordering::SeqCst), 0);
    }
}
