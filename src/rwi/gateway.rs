use crate::rwi::auth::RwiIdentity;
use crate::rwi::event::{EventKind, RwiEvent, RwiEventSpec, merge_event_context};
use crate::rwi::proto::CallMetaStore;
use crate::rwi::session::{OwnershipMode, RwiSession};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use parking_lot::Mutex;
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Arc as StdArc, Weak as StdWeak};
use tokio::sync::{broadcast, mpsc};
use tracing::warn;

/// Per-leg typed sections: leg id → section KEY → section JSON.
type LegSections = std::collections::BTreeMap<String, std::collections::BTreeMap<String, serde_json::Value>>;

/// Resolve the user-data object for a call: the session's own map, or the
/// root session's for transfer children. `None` when nothing is set.
/// Free-function variant used by the enrichment pipeline: same nearest-session
/// order (own → routing → root), first hit wins as a whole object.
fn resolve_user_data(
    user_data: &DashMap<SessionId, SessionUserData>,
    leg_data_key: Option<&str>,
    call_id: &str,
    routing: Option<&str>,
    root: Option<&str>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    [leg_data_key, Some(call_id), routing, root]
        .into_iter()
        .flatten()
        .find_map(|key| user_data.get(key).map(|entry| entry.data.clone()))
}

/// Attach the user-data object under `user_data`. Insert-if-absent: the
/// event's own field (e.g. `call_userdata_updated`) is never shadowed.
fn attach_user_data(
    map: &mut serde_json::Map<String, serde_json::Value>,
    leg_data_key: Option<&str>,
    call_id: &str,
    routing: Option<&str>,
    root: Option<&str>,
    user_data: &DashMap<SessionId, SessionUserData>,
) {
    if let Some(data) = resolve_user_data(user_data, leg_data_key, call_id, routing, root) {
        map.entry("user_data".to_string())
            .or_insert(serde_json::Value::Object(data));
    }
}

/// Phase-1 result: the context-merged payload plus the snapshots the later
/// enrichment stages need (root id for user-data inheritance on transfer
/// children, per-leg typed sections keyed by leg id).
struct MergedCallContext {
    payload: serde_json::Value,
    /// Agent attribution from the merged call context (CallMeta) — covers
    /// events whose own struct carries no `agent_id` field.
    ctx_agent_id: Option<String>,
    leg_sections: LegSections,
}

pub type SessionId = String;
pub type CallId = String;
pub type Context = String;

#[derive(Debug, Clone, serde::Serialize)]
pub struct EventCacheEntry {
    pub cached_at: DateTime<Utc>,
    pub call_id: CallId,
    pub event: RwiEvent,
    #[serde(skip)]
    pub(crate) delivery: Option<WebhookDelivery>,
}

#[derive(Debug, Clone)]
pub(crate) struct WebhookDelivery {
    pub event_id: String,
    pub wire_event_type: &'static str,
    pub receipt: Arc<Mutex<Option<tokio::sync::oneshot::Sender<bool>>>>,
}

impl WebhookDelivery {
    pub(crate) fn complete(&self, delivered: bool) {
        if let Some(receipt) = self.receipt.lock().take() {
            let _ = receipt.send(delivered);
        }
    }
}

/// Sender for pushing JSON-serialized events to a WebSocket session.
pub type WsEventSender = mpsc::UnboundedSender<serde_json::Value>;

pub type RwiGatewayRef = StdArc<RwLock<RwiGateway>>;

/// Resolve an agent-stage recording identity for a call, agent and lifecycle event.
pub type RecordingIdentityLookup = StdArc<dyn Fn(&str, &str, &str) -> Option<String> + Send + Sync>;

/// Resolve the registered client IP of an agent id (CC AgentRegistry).
pub type ClientIpLookup = StdArc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Keeps gateway-owned call state alive until the `CallRecord` and all of its
/// completion hooks have finished. `CallRecord.extensions` requires cloneable
/// values, so cleanup belongs to the shared inner value and runs exactly once
/// when its final guard is dropped.
#[derive(Clone)]
pub struct RwiCallRecordGuard {
    _inner: StdArc<RwiCallRecordGuardInner>,
}

struct RwiCallRecordGuardInner {
    gateway: StdWeak<RwLock<RwiGateway>>,
    call_id: CallId,
    /// Owner registry + this session's instance token: a newer instance
    /// owning the same key (transfer successor) disables the cleanup wipe.
    owner: Option<(
        std::sync::Weak<crate::proxy::active_call_registry::ActiveProxyCallRegistry>,
        uuid::Uuid,
    )>,
    /// An old physical session must not clear a successor that reused its key.
    cleanup_allowed: bool,
    /// False for a session that had to adopt its logical root's id (a
    /// dispatching node that does not split the dial): its teardown shares
    /// the root's key, so it must not clear the local replica nor ask peers
    /// to drop theirs — the main call's home node owns that lifecycle
    /// (case 096 review P1-2: a consult leg's hangup broadcast `(M, None)`
    /// and the home node dropped the live main call's data).
    remove_user_data: bool,
}

impl RwiCallRecordGuard {
    pub fn new(gateway: &RwiGatewayRef, call_id: CallId) -> Self {
        Self {
            _inner: StdArc::new(RwiCallRecordGuardInner {
                gateway: StdArc::downgrade(gateway),
                call_id,
                owner: None,
                cleanup_allowed: true,
                remove_user_data: true,
            }),
        }
    }

    /// An old physical session must not clear a successor that reused its key.
    /// `remove_user_data=false` marks a session that merely adopted its
    /// logical root's session id: its finish must not touch `user_data[root]`.
    pub(crate) fn for_session(
        gateway: &RwiGatewayRef,
        call_id: CallId,
        registry: &StdArc<crate::proxy::active_call_registry::ActiveProxyCallRegistry>,
        instance: uuid::Uuid,
        remove_user_data: bool,
    ) -> Self {
        let cleanup_allowed = registry
            .get_handle(&call_id)
            .is_none_or(|handle| handle.instance_token() == instance);
        Self {
            _inner: StdArc::new(RwiCallRecordGuardInner {
                gateway: StdArc::downgrade(gateway),
                call_id,
                owner: Some((std::sync::Arc::downgrade(registry), instance)),
                cleanup_allowed,
                remove_user_data,
            }),
        }
    }
}

impl Drop for RwiCallRecordGuardInner {
    fn drop(&mut self) {
        // Invariant: no caller may drop this guard while holding any gateway
        // lock — the Drop takes `gateway.write()` and parking_lot RwLocks are
        // not reentrant (see the scoped read guard in `processor.rs`
        // `originate_call`, which releases before `cleanup()`).
        // The critical section is pure in-memory bookkeeping (microseconds),
        // so a blocking lock here is fine; do not defer it.
        if !self.cleanup_allowed {
            return;
        }
        if let Some((registry, instance)) = self.owner.as_ref()
            && let Some(registry) = registry.upgrade()
            && registry
                .get_handle(&self.call_id)
                .is_some_and(|handle| handle.instance_token() != *instance)
        {
            // A newer instance owns the same key: the successor decides when
            // the gateway state clears — never from the old session's guard.
            return;
        }
        if let Some(gateway) = self.gateway.upgrade() {
            gateway
                .write()
                .call_finished_inner(&self.call_id, self.remove_user_data);
        }
    }
}

/// Cross-node replication hook for session user data: the e2e harness
/// simulates the cluster's replication by forwarding every local write to
/// the peer gateway (`Some(object)` = upsert, `None` = removal). Production
/// wiring stays node-local (#11) — today only the e2e harness installs this.
pub type UserDataSyncHook = std::sync::Arc<dyn Fn(&SessionId, Option<serde_json::Value>) + Send + Sync>;

pub struct RwiGateway {
    sessions: HashMap<SessionId, Arc<RwLock<RwiSession>>>,
    /// Per-session WebSocket event senders.
    session_event_senders: HashMap<SessionId, WsEventSender>,
    context_subscriptions: HashMap<Context, HashSet<SessionId>>,
    call_ownership: HashMap<CallId, SessionId>,
    event_cache: Mutex<EventCacheState>,
    max_cache_size: usize,
    max_cache_age_secs: u64,
    /// Per-call DTMF taps for active DtmfCollect operations.
    dtmf_taps: DashMap<CallId, tokio::sync::mpsc::UnboundedSender<(Option<String>, char)>>,
    /// Per-call channel variables (key/value store).
    call_vars: HashMap<CallId, HashMap<String, String>>,
    /// Per-session user data: one arbitrary JSON object per call session,
    /// keyed by session_id (the main call's `call_id` equals its session_id).
    /// Written wholesale via REST `PUT /calls/active/{session_id}/userdata`
    /// or the RWI `call.set_userdata` command; merged into every call-scoped
    /// event payload under `user_data` and persisted into the CDR
    /// `metadata["user_data"]`. Same lifecycle as `meta_store`: present from
    /// session construction until `call_finished`.
    user_data: DashMap<SessionId, SessionUserData>,
    /// Per-session event type filter; if set, only events whose type name is in the set are delivered.
    session_event_filters: HashMap<SessionId, HashSet<String>>,
    /// Optional broadcast sender for the RWI webhook handler.
    webhook_tx: Option<broadcast::Sender<EventCacheEntry>>,
    /// Always-on event tap — every cached event is fanned out here.
    /// Used by the outbound SSE interface to subscribe to call progress events.
    event_tap: broadcast::Sender<EventCacheEntry>,
    /// In-memory call context store for event enrichment.
    pub meta_store: Arc<CallMetaStore>,
    /// This node's cluster-internal IP, injected into every dispatched event as
    /// `node_ip`. `None` in single-node mode (cluster disabled or no self peer
    /// match) — no injection happens then.
    node_ip: Option<String>,
    /// Optional source of the agent's client IP. When set, events attributed
    /// to an agent get a `client_ip` field injected (looked up via the CC
    /// AgentRegistry at dispatch time — no per-event locator/DB query).
    client_ip_lookup: Option<ClientIpLookup>,
    recording_identity_lookup: Option<RecordingIdentityLookup>,
    /// Optional handle to the CC addon's database holding the shared
    /// `cc_acd_queue` table. Injected by the CC addon at init (next to the
    /// shared-queue tracker); consumed by `queue.set_priority` so runtime
    /// priority bumps hit the same rows the FIFO gate reads. `None` in
    /// deployments without the CC addon — priority updates keep their
    /// legacy no-op-success behavior.
    shared_queue_db: Option<sea_orm::DatabaseConnection>,
    /// Replication plumbing (see [`UserDataSyncHook`]).
    user_data_sync: Option<UserDataSyncHook>,
}

#[derive(Debug)]
struct EventCacheState {
    cache: VecDeque<EventCacheEntry>,
}

struct SessionUserData {
    data: serde_json::Map<String, serde_json::Value>,
    /// A replicated or local cleanup must wait for remaining local consumers.
    removal_requested: bool,
}

impl SessionUserData {
    fn new(data: serde_json::Map<String, serde_json::Value>) -> Self {
        Self {
            data,
            removal_requested: false,
        }
    }
}

/// Delivery target for the unified [`RwiGateway::dispatch`] primitive.
#[derive(Debug, Clone, Copy)]
enum DispatchTarget<'a> {
    /// Deliver to the session that owns the routed `call_id`.
    Owner(&'a CallId),
    /// Deliver to the owning session AND to every session subscribed to the
    /// call id as a context — one cache/webhook pass for both audiences
    /// (transcript events: the owner controls the call, monitoring /
    /// dashboard subscribers mirror the stream).
    OwnerAndFanOut,
    /// Deliver to every session subscribed to `context`, optionally excluding
    /// one session.
    FanOut(&'a str, Option<&'a SessionId>),
    /// Deliver to every online session (global events).
    Broadcast { webhook: bool },
}

impl RwiGateway {
    pub fn new() -> Self {
        Self::with_config(1000, 60) // Default: 1000 events, 60 seconds
    }

    /// Create gateway with custom cache configuration
    ///
    /// # Arguments
    /// * `max_cache_size` - Maximum number of events to cache
    /// * `max_cache_age_secs` - Maximum age of cached events in seconds
    pub fn with_config(max_cache_size: usize, max_cache_age_secs: u64) -> Self {
        let (event_tap, _) = broadcast::channel(512);
        Self {
            user_data_sync: None,
            sessions: HashMap::new(),
            session_event_senders: HashMap::new(),
            context_subscriptions: HashMap::new(),
            call_ownership: HashMap::new(),
            event_cache: Mutex::new(EventCacheState {
                cache: VecDeque::new(),
            }),
            max_cache_size,
            max_cache_age_secs,
            dtmf_taps: DashMap::new(),
            call_vars: HashMap::new(),
            user_data: DashMap::new(),
            session_event_filters: HashMap::new(),
            webhook_tx: None,
            event_tap,
            meta_store: CallMetaStore::new(),
            node_ip: None,
            client_ip_lookup: None,
            recording_identity_lookup: None,
            shared_queue_db: None,
        }
    }

    /// Inject the CC shared-queue DB handle (`cc_acd_queue`). Called once by
    /// the CC addon at init; `None` (the default) keeps `queue.set_priority`
    /// on its legacy in-memory-only path.
    pub fn set_shared_queue_db(&mut self, db: Option<sea_orm::DatabaseConnection>) {
        self.shared_queue_db = db;
    }

    /// The shared-queue DB handle, if the CC addon injected one.
    pub fn shared_queue_db(&self) -> Option<sea_orm::DatabaseConnection> {
        self.shared_queue_db.clone()
    }

    /// Set this node's cluster-internal IP (`node_ip`). Called once at startup
    /// when cluster is enabled. `None` disables injection.
    pub fn set_node_ip(&mut self, ip: Option<String>) {
        self.node_ip = ip;
    }

    /// Set an optional agent client-IP lookup used to enrich `agent_id`-carrying
    /// events with a `client_ip` field. `None` disables client-IP injection.
    pub fn set_client_ip_lookup(
        &mut self,
        lookup: Option<Arc<dyn Fn(&str) -> Option<String> + Send + Sync>>,
    ) {
        self.client_ip_lookup = lookup;
    }

    /// Install the addon-owned identity source; snapshots are pinned before event caching.
    pub fn set_recording_identity_lookup(&mut self, lookup: Option<RecordingIdentityLookup>) {
        self.recording_identity_lookup = lookup;
    }

    /// Apply a user-data change replicated from a peer node.
    ///
    /// Session user data is node-local state (#11) — this node never
    /// replicates its own changes outward. The receive side stays live for
    /// one release so peers on older builds that still broadcast do not 404
    /// during a rolling upgrade; once the cluster is uniformly upgraded the
    /// broadcast ceases everywhere and this becomes unreachable.
    ///
    /// Does NOT re-broadcast (avoids a replication storm) and does NOT emit a
    /// `call_userdata_updated` event (peers observe the change silently, then
    /// enrich their own subsequent events with it).
    /// Install (or clear) the cross-node replication hook: every successful
    /// [`Self::set_user_data`] / [`Self::remove_user_data`] publishes through
    /// it. Installed today only by the e2e harness (production keeps user
    /// data node-local); the hook fires after the local change is applied.
    pub fn set_user_data_sync(&mut self, hook: Option<UserDataSyncHook>) {
        self.user_data_sync = hook;
    }

    pub fn apply_remote_user_data(
        &mut self,
        session_id: &SessionId,
        data: Option<serde_json::Value>,
    ) {
        match data {
            Some(serde_json::Value::Object(map)) => {
                self.user_data
                    .insert(session_id.clone(), SessionUserData::new(map));
            }
            // Keep business context until remaining local calls finish their terminal events.
            _ => {
                self.request_user_data_removal(session_id);
            }
        }
    }

    /// Install an adopted leg's dispatched user data under its own
    /// leg-private key `leg_key` and pin the key on the leg's meta, BEFORE
    /// the leg's first callback. The snapshot is the leg's own object for its
    /// whole lifetime: neither a late-arriving replica of the root's object
    /// nor any root-keyed write changes what this leg reports (vendor review
    /// rows 1-3 — the shared root key let both do exactly that). The install
    /// is node-local bookkeeping: it does not replicate and does not announce
    /// an update. The key is stamped only when the snapshot exists, so a leg
    /// without a carry (nothing set, or a failed fetch) keeps the plain
    /// nearest-object order.
    pub(crate) fn install_dispatch_snapshot(
        &mut self,
        session_id: &SessionId,
        leg_key: &str,
        data: serde_json::Value,
    ) {
        let serde_json::Value::Object(data) = data else {
            warn!(
                session_id = %session_id,
                "dispatch user data install skipped: the carried value is not an object"
            );
            return;
        };
        let Some(mut meta) = self.meta_store.get_sync(session_id) else {
            warn!(
                session_id = %session_id,
                "dispatch user data install skipped: no call meta for the leg"
            );
            return;
        };
        if let Some(old_key) = meta.dispatch_data_key.replace(leg_key.to_string())
            && old_key != leg_key
        {
            self.user_data.remove(&old_key);
        }
        self.user_data
            .insert(leg_key.to_string(), SessionUserData::new(data));
        self.meta_store.insert(session_id.clone(), meta);
    }

    /// Create a new RWI session and return the Arc handle.
    /// The caller must call [`set_session_event_sender`] with the WS sender after this.
    pub fn create_session(&mut self, identity: RwiIdentity) -> Arc<RwLock<RwiSession>> {
        let session = RwiSession::new(identity);
        let session_id = session.id.clone();
        let session = Arc::new(RwLock::new(session));
        self.sessions.insert(session_id.clone(), session.clone());
        session
    }

    /// Register the WebSocket event sender for a session so that events can be
    /// delivered to it.
    pub fn set_session_event_sender(&mut self, session_id: &SessionId, sender: WsEventSender) {
        self.session_event_senders
            .insert(session_id.clone(), sender);
    }

    /// Set the broadcast sender for the RWI webhook handler.
    pub fn set_webhook_tx(&mut self, tx: broadcast::Sender<EventCacheEntry>) {
        self.webhook_tx = Some(tx);
    }

    /// Drop the webhook sender. The existing handler task drains any buffered
    /// events and exits once it observes the channel closing.
    pub fn remove_webhook_tx(&mut self) {
        self.webhook_tx = None;
    }

    /// Subscribe to the always-on event tap.
    ///
    /// Every event that flows through the gateway (via `send_to_owner`,
    /// `send_to_owner_at`, `fan_out`, `broadcast`, and `broadcast_event`) is
    /// fanned out to this broadcast channel.
    ///
    /// Callers should filter by `call_id` and handle `RecvError::Lagged`
    /// gracefully (e.g. skip missed events and continue).
    pub fn subscribe_events(&self) -> broadcast::Receiver<EventCacheEntry> {
        self.event_tap.subscribe()
    }

    /// Returns true if a webhook handler is configured and wired.
    pub fn webhook_configured(&self) -> bool {
        self.webhook_tx.is_some()
    }

    pub fn remove_session(&mut self, session_id: &SessionId) -> Vec<CallId> {
        self.session_event_senders.remove(session_id);
        self.session_event_filters.remove(session_id);
        let mut cleanup_call_ids = Vec::new();
        if let Some(session) = self.sessions.remove(session_id) {
            let session = session.read();
            for ctx in &session.subscribed_contexts {
                if let Some(subs) = self.context_subscriptions.get_mut(ctx) {
                    subs.remove(session_id);
                }
            }
            for call_id in session.owned_calls.keys() {
                self.call_ownership.remove(call_id);
                self.remove_call_vars(call_id);
                cleanup_call_ids.push(call_id.clone());
            }
        }
        cleanup_call_ids
    }

    pub fn subscribe(
        &mut self,
        session_id: &SessionId,
        contexts: Vec<Context>,
        events: Option<Vec<String>>,
    ) -> bool {
        if let Some(session) = self.sessions.get(session_id) {
            let mut session = session.write();
            session.subscribe(contexts.clone());
            for ctx in contexts {
                self.context_subscriptions
                    .entry(ctx)
                    .or_default()
                    .insert(session_id.clone());
            }
            // Store event type filter if provided
            match events {
                Some(ev) if !ev.is_empty() => {
                    self.session_event_filters
                        .insert(session_id.clone(), ev.into_iter().collect());
                }
                _ => {
                    // No filter (or empty list) means receive all events
                    self.session_event_filters.remove(session_id);
                }
            }
            true
        } else {
            false
        }
    }

    pub fn unsubscribe(&mut self, session_id: &SessionId, contexts: &[Context]) -> bool {
        if let Some(session) = self.sessions.get(session_id) {
            let mut session = session.write();
            session.unsubscribe(contexts);
            for ctx in contexts {
                if let Some(subs) = self.context_subscriptions.get_mut(ctx) {
                    subs.remove(session_id);
                }
            }
            true
        } else {
            false
        }
    }

    pub fn claim_call_ownership(
        &mut self,
        session_id: &SessionId,
        call_id: CallId,
        mode: OwnershipMode,
    ) -> Result<(), ClaimError> {
        if let Some(current_owner) = self.call_ownership.get(&call_id)
            && current_owner != session_id
        {
            return Err(ClaimError::AlreadyOwned);
        }

        if let Some(session) = self.sessions.get(session_id) {
            let mut session = session.write();
            if session.claim_call(call_id.clone(), mode) {
                self.call_ownership.insert(call_id, session_id.clone());
                return Ok(());
            }
            Err(ClaimError::AlreadyOwned)
        } else {
            Err(ClaimError::SessionNotFound)
        }
    }

    pub fn release_call_ownership(&mut self, session_id: &SessionId, call_id: &CallId) -> bool {
        if let Some(current_owner) = self.call_ownership.get(call_id)
            && current_owner != session_id
        {
            return false;
        }

        if self.call_ownership.contains_key(call_id) {
            return self.call_finished(call_id);
        }

        let released = self
            .sessions
            .get(session_id)
            .is_some_and(|session| session.write().release_call(call_id));
        if released {
            self.remove_call_vars(call_id);
            self.dtmf_taps.remove(call_id);
            return true;
        }
        false
    }

    /// Remove all gateway-owned state after the call-record completion guard
    /// is dropped, or immediately when ownership is explicitly detached.
    pub fn call_finished(&mut self, call_id: &CallId) -> bool {
        self.call_finished_inner(call_id, true)
    }

    /// `remove_user_data=false`: a session that merely adopted its logical
    /// root's session id finishes — the root's data on this node and its
    /// peers' replicas belong to the root's home node lifecycle, not to
    /// this leg.
    fn call_finished_inner(&mut self, call_id: &CallId, remove_user_data: bool) -> bool {
        let owner_id = self.call_ownership.remove(call_id);
        let released = owner_id
            .as_ref()
            .and_then(|session_id| self.sessions.get(session_id))
            .is_some_and(|session| session.write().release_call(call_id));

        self.remove_call_vars(call_id);
        // Read the leg's private snapshot key before the meta goes: an
        // adopted leg cleans its OWN dispatched object here — locally, no
        // broadcast. The root's key is never this leg's business (its
        // remove_user_data flag is false for exactly that reason).
        let leg_data_key = self
            .meta_store
            .get_sync(call_id)
            .and_then(|meta| meta.dispatch_data_key);
        self.meta_store.remove(call_id);
        if let Some(leg_key) = leg_data_key {
            self.user_data.remove(&leg_key);
        }
        if remove_user_data {
            self.remove_user_data(call_id);
        }
        self.dtmf_taps.remove(call_id);
        // A child may be the final local consumer of a deferred root removal.
        self.user_data.retain(|session_id, entry| {
            !entry.removal_requested || self.meta_store.uses_user_data(session_id)
        });

        owner_id.is_some() || released
    }

    /// Fan an event entry out to the RWI webhook handler (if configured) and
    /// the always-on event tap.
    fn fanout_webhook_tap(&self, entry: &EventCacheEntry) {
        if let Some(tx) = &self.webhook_tx {
            let _ = tx.send(entry.clone());
            metrics::counter!(
                "rwi_event_enqueued_total",
                "event_type" => entry.event.event_type
            )
            .increment(1);
        }
        let _ = self.event_tap.send(entry.clone());
    }

    /// Single dispatch primitive shared by every event path.
    ///
    /// Owner / FanOut targets cache the (raw) event for session resume, enrich
    /// it from the `CallMetaStore`, and forward one enriched entry to both the
    /// webhook handler and the event tap. Broadcast targets do not cache —
    /// they are direct global sends. Every arm shares the enrich → entry →
    /// fan-out spine below; only the delivery target differs.
    fn dispatch(&self, dispatch_call_id: &CallId, event: &RwiEvent, target: DispatchTarget) {
        let event = self.snapshot_recording_identity(event);
        let caches = !matches!(target, DispatchTarget::Broadcast { .. });
        if caches {
            if let DispatchTarget::Owner(owner_call_id) = &target
                && event.kind.contains(EventKind::DTMF)
            {
                // Feed DTMF digits to any active DtmfCollect tap for this
                // call — typed extraction, no payload key reads.
                if let Some(digit) = event.meta.dtmf_digit {
                    if let Some(tx) = self.dtmf_taps.get(owner_call_id.as_str()) {
                        let _ = tx.send((event.meta.leg_id.clone(), digit));
                    }
                }
            }
            self.cache_event(dispatch_call_id, &event);
        }
        let enriched = self.enrich_flat_event(event.into_owned());
        let entry = EventCacheEntry {
            cached_at: chrono::Utc::now(),
            call_id: match target {
                // Broadcast entries key on the event's own call scope
                // (empty for truly global events).
                DispatchTarget::Broadcast { .. } => enriched.call_id.clone().unwrap_or_default(),
                _ => dispatch_call_id.clone(),
            },
            event: enriched,
            delivery: None,
        };
        // Broadcast-without-webhook feeds the event tap only (cache/session
        // mirrors below are unchanged): the committed-writer path publishes
        // its own confirmed webhook and must not double-deliver.
        if matches!(target, DispatchTarget::Broadcast { webhook: false }) {
            let _ = self.event_tap.send(entry.clone());
        } else {
            self.fanout_webhook_tap(&entry);
        }
        match target {
            DispatchTarget::Broadcast { .. } => {
                for session_id in self.session_event_senders.keys() {
                    self.send_flat_to_session(session_id, &entry.event);
                }
            }
            DispatchTarget::Owner(owner_call_id) => {
                if let Some(owner_id) = self.call_ownership.get(owner_call_id.as_str()) {
                    self.send_flat_to_session(owner_id, &entry.event);
                }
            }
            DispatchTarget::OwnerAndFanOut => {
                if let Some(owner_id) = self.call_ownership.get(dispatch_call_id.as_str()) {
                    self.send_flat_to_session(owner_id, &entry.event);
                }
                if let Some(subscribers) = self.context_subscriptions.get(dispatch_call_id.as_str())
                {
                    for session_id in subscribers {
                        self.send_flat_to_session(session_id, &entry.event);
                    }
                }
            }
            DispatchTarget::FanOut(context, exclude) => {
                if let Some(subscribers) = self.context_subscriptions.get(context) {
                    for session_id in subscribers {
                        if exclude.map_or(false, |e| e == session_id) {
                            continue;
                        }
                        self.send_flat_to_session(session_id, &entry.event);
                    }
                }
            }
        }
    }

    /// Preserve the recording identity for lifecycle events. Borrowed (no
    /// copy) on the hot path — every non-lifecycle event and lifecycle event
    /// that already carries an identity or has no call id — and cloned only
    /// when the lifecycle snapshot machinery below may actually mutate.
    fn snapshot_recording_identity<'e>(&self, event: &'e RwiEvent) -> std::borrow::Cow<'e, RwiEvent> {
        use std::borrow::Cow;
        // The routed consultation's release carries the ORIGINATING agent's
        // recording identity (the external call outlives their leg).
        let consultation_released = event.event_type == crate::rwi::event::CallConsultationOrigin::TYPE
            && event.payload["consultation_stage"] == "released";
        if !event.kind.contains(EventKind::LIFECYCLE) && !consultation_released {
            return Cow::Borrowed(event);
        }
        let Some(call_id) = event.call_id.as_deref() else {
            return Cow::Borrowed(event);
        };
        if event.meta.has_recording_id {
            return Cow::Borrowed(event);
        }
        let mut snapshot = event.clone();
        let meta = self.meta_store.get_sync(call_id);
        if event.kind.contains(EventKind::TRANSFER)
            && let Some(meta) = meta.as_ref()
        {
            // Completion and replay must retain the origin, not synthesize
            // it from the live target. Applied before the agent resolution
            // below — the merged source may itself carry the agent id.
            Self::snapshot_transfer_source(
                &mut snapshot.payload,
                meta,
                snapshot.meta.has_transfer_source,
            );
            // The payload's source is now authoritative (own or merged) —
            // enrichment on the replay path must not re-synthesize it.
            snapshot.meta.has_transfer_source = true;
        }
        // The payload's transfer source is the event's own source plus the
        // possible meta merge above — typed equivalent of reading the key.
        let source_agent = snapshot
            .meta
            .transfer_source_agent
            .clone()
            .or_else(|| {
                event.kind.contains(EventKind::TRANSFER)
                    .then(|| {
                        meta.as_ref()
                            .and_then(|m| m.transfer_source.as_ref())
                            .and_then(|s| s.agent_id.clone())
                    })
                    .flatten()
            })
            .filter(|id| !id.is_empty());
        let agent_id = source_agent.as_deref().or_else(|| {
            event
                .meta
                .agent_id
                .as_deref()
                .or_else(|| meta.as_ref().and_then(|m| m.agent_id.as_deref()))
        });
        let Some(agent_id) = agent_id else {
            return Cow::Owned(snapshot);
        };
        let identity = source_agent.as_deref().and_then(|id| meta.as_ref()
            .filter(|m| m.transfer_source.as_ref().and_then(|source| source.agent_id.as_deref()) == Some(id))
            .and_then(|m| m.transfer_recording_id.clone()))
            .or_else(|| self.recording_identity_for_agent(call_id, agent_id, event.event_type));
        if let Some(identity) = identity {
            if let Some(payload) = snapshot.payload.as_object_mut() {
                payload.insert("recording_id".into(), serde_json::Value::String(identity));
            }
            // Keep the identity's agent scope intact when cached events are
            // replayed later — the event's own field wins over the stamp.
            if snapshot.meta.agent_id.is_none() {
                if let Some(payload) = snapshot.payload.as_object_mut() {
                    payload
                        .entry("agent_id".to_string())
                        .or_insert_with(|| serde_json::Value::String(agent_id.into()));
                }
                snapshot.meta.agent_id = Some(agent_id.to_string());
            }
            snapshot.meta.has_recording_id = true;
        }
        Cow::Owned(snapshot)
    }

    /// Synthesize the transfer-source object from the call meta when the
    /// event does not carry its own (`has_own` — an event-declared source
    /// stays authoritative). The payload write is the wire contract; the
    /// presence decision comes from the typed extraction.
    fn snapshot_transfer_source(
        payload: &mut serde_json::Value,
        meta: &crate::rwi::proto::CallMeta,
        has_own: bool,
    ) {
        if has_own {
            return;
        }
        let Some(obj) = payload.as_object_mut() else { return };
        let source = if let Some(source) = meta.transfer_source.as_ref() {
            serde_json::json!(source)
        } else if let Some(agent_id) = meta.agent_id.as_ref() {
            serde_json::json!({
                "source_type": "agent", "agent_id": agent_id, "agent_name": meta.agent_name,
            })
        } else {
            return;
        };
        obj.insert("transfer_source".into(), source);
    }

    pub(crate) fn recording_identity_for_agent(&self, call_id: &str, agent_id: &str, event_type: &str) -> Option<String> {
        self.recording_identity_lookup.as_ref()
            .and_then(|lookup| lookup(call_id, agent_id, event_type))
            .or_else(|| {
                // End hooks release reservations before the final hangup is dispatched.
                self.meta_store.get_sync(call_id)
                    .filter(|m| m.agent_id.as_deref() == Some(agent_id))
                    .and_then(|m| m.recording_id)
            })
    }

    /// Set a channel variable for the given call.
    pub fn set_call_var(&mut self, call_id: &CallId, key: String, value: String) {
        self.call_vars
            .entry(call_id.clone())
            .or_default()
            .insert(key, value);
    }

    /// Get a channel variable for the given call. Returns `None` if not set.
    pub fn get_call_var(&self, call_id: &CallId, key: &str) -> Option<String> {
        self.call_vars
            .get(call_id)
            .and_then(|vars| vars.get(key).cloned())
    }

    /// Remove all channel variables for the given call (call hangup cleanup).
    pub fn remove_call_vars(&mut self, call_id: &CallId) {
        self.call_vars.remove(call_id);
    }

    /// Replace the entire user data object of a session (keyed by session_id).
    ///
    /// Replace-all semantics: the previous object is discarded. On success a
    /// `call_userdata_updated` event carrying the full new value is dispatched
    /// to the call owner (and fanned out to webhook/event-tap subscribers).
    ///
    /// Fails when the session is unknown (no live call meta) or the serialized
    /// payload exceeds [`MAX_USER_DATA_BYTES`].
    pub fn set_user_data(
        &mut self,
        session_id: &SessionId,
        data: serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), SetUserDataError> {
        self.write_user_data(session_id, data, true)
    }

    /// Fill missing initial context without announcing a user-data update.
    /// Existing context, including inherited root values, takes precedence.
    pub(crate) fn initialize_user_data(
        &mut self,
        session_id: &SessionId,
        data: serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), SetUserDataError> {
        let mut merged = self.get_user_data(session_id);
        for (key, value) in data {
            merged.entry(key).or_insert(value);
        }
        self.write_user_data(session_id, merged, false)
    }

    fn write_user_data(
        &mut self,
        session_id: &SessionId,
        data: serde_json::Map<String, serde_json::Value>,
        notify: bool,
    ) -> Result<(), SetUserDataError> {
        let Some(mut meta) = self.meta_store.get_sync(session_id) else {
            return Err(SetUserDataError::SessionNotFound);
        };
        // An adopted leg hosts the root's id on a foreign node: a write
        // addressed to the root here would store the LEG's view under the
        // root's key and replicate it over the home node's object. The root
        // is writable on its home node only (review row 3).
        if meta.is_adopted_root_key(session_id) {
            metrics::counter!("rwi_user_data_root_write_refused_total").increment(1);
            warn!(
                session_id = %session_id,
                "root-keyed user data write refused: the id addresses an adopted leg; \
                 write the root's user data on its home node"
            );
            return Err(SetUserDataError::AdoptedLegKey);
        }
        let size = serde_json::to_vec(&data)
            .map(|bytes| bytes.len())
            .unwrap_or(usize::MAX);
        if size > MAX_USER_DATA_BYTES {
            return Err(SetUserDataError::TooLarge { size });
        }
        // A split child leg (e.g. a consult leg whose own session_id != root)
        // may have had a carried dispatch snapshot installed under a private
        // leg key. Once the caller explicitly writes to this leg's own
        // session_id, clear the snapshot key so `resolve_user_data` reads the
        // new object instead of the stale dispatch snapshot.
        if let Some(old_key) = meta.dispatch_data_key.take() {
            self.user_data.remove(&old_key);
            self.meta_store.insert(session_id.clone(), meta);
        }
        self.user_data
            .insert(session_id.clone(), SessionUserData::new(data.clone()));
        if let Some(hook) = &self.user_data_sync {
            hook(session_id, Some(serde_json::Value::Object(data.clone())));
        }
        if notify {
            self.send_to_owner(&crate::rwi::CallUserDataUpdated {
                call_id: session_id.clone(),
                user_data: serde_json::Value::Object(data.clone()),
            });
        }
        // Session user data is node-local state (#11): never replicated
        // outward. The `apply_remote_user_data` receive side exists only for
        // the mixed-version rolling window (see its doc).
        Ok(())
    }

    /// Get the business data a session's events carry.
    /// Returns an empty map when nothing was set.
    ///
    /// A leg inherits what it does not own: a child session's
    /// `CallMeta.session_id` points at its root, so the payload attached to
    /// the root is returned through either leg (screen-pop templates render
    /// it for consult legs too). See [`Self::resolve_user_data`] for the
    /// full order.
    pub fn get_user_data(
        &self,
        session_id: &SessionId,
    ) -> serde_json::Map<String, serde_json::Value> {
        self.resolved_user_data(session_id).unwrap_or_default()
    }

    /// The object a leg of `session_id` reports, resolved through its chain
    /// ([`Self::resolve_user_data`]). `None` when no session of the chain
    /// holds an object; `Some` of an empty map for an explicit clear. The two
    /// are different facts and a caller that freezes the value (the dispatch
    /// carry) must keep them apart: a clear has to travel, "nothing" must not
    /// be turned into one.
    pub fn resolved_user_data(
        &self,
        session_id: &SessionId,
    ) -> Option<serde_json::Map<String, serde_json::Value>> {
        let meta = self.meta_store.get_sync(session_id);
        self.resolve_user_data(
            meta.as_ref()
                .and_then(|meta| meta.dispatch_data_key.as_deref()),
            session_id,
            meta.as_ref().and_then(|meta| meta.routing_session_id.as_deref()),
            meta.as_ref().and_then(|meta| meta.session_id.as_deref()),
        )
    }

    /// The business data of a leg, from the nearest session that holds an
    /// object: the leg's own dispatch snapshot (an adopted leg's leg-private
    /// key — the object it was dispatched with, immune to root-keyed writes
    /// and late replicas), then the leg's own session, then the routing
    /// session that dispatched the leg (`CallMeta.routing_session_id`), then
    /// the business root (`CallMeta.session_id`).
    ///
    /// First hit wins as a whole object. `set_user_data` replaces a session's
    /// object wholesale, so a nearer session's explicit value — an empty one
    /// included — is authoritative for that leg and is never patched from a
    /// farther session.
    fn resolve_user_data(
        &self,
        leg_data_key: Option<&str>,
        session_id: &str,
        routing: Option<&str>,
        root: Option<&str>,
    ) -> Option<serde_json::Map<String, serde_json::Value>> {
        [leg_data_key, Some(session_id), routing, root]
            .into_iter()
            .flatten()
            .find_map(|key| self.user_data.get(key).map(|entry| entry.data.clone()))
    }

    /// Remove all user data for the given session (call hangup cleanup,
    /// same lifecycle as the call-meta store). Node-local state (#11): the
    /// removal is never pushed to peers; the `/cluster/event/user_data`
    /// receive side exists only for the mixed-version rolling window.
    pub fn remove_user_data(&mut self, session_id: &SessionId) {
        let _existed = self.request_user_data_removal(session_id);
        if let Some(hook) = &self.user_data_sync {
            hook(session_id, None);
        }
    }

    fn request_user_data_removal(&mut self, session_id: &SessionId) -> bool {
        if self.meta_store.uses_user_data(session_id) {
            if let Some(mut entry) = self.user_data.get_mut(session_id) {
                let first_request = !entry.removal_requested;
                entry.removal_requested = true;
                return first_request;
            }
            return false;
        }
        self.user_data
            .remove(session_id)
            .is_some_and(|(_, entry)| !entry.removal_requested)
    }

    /// Cache an event for later session/call resume replay.
    pub fn cache_event(&self, call_id: &CallId, event: &RwiEvent) {
        let mut cache_state = self.event_cache.lock();
        let max_age = self.max_cache_age_secs;
        let now = chrono::Utc::now();
        while let Some(front) = cache_state.cache.front() {
            if now.signed_duration_since(front.cached_at).num_seconds() as u64 > max_age {
                cache_state.cache.pop_front();
            } else {
                break;
            }
        }

        let entry = EventCacheEntry {
            cached_at: now,
            call_id: call_id.clone(),
            event: event.clone(),
            delivery: None,
        };

        cache_state.cache.push_back(entry);

        // Remove oldest events if cache is too large
        while cache_state.cache.len() > self.max_cache_size {
            cache_state.cache.pop_front();
        }
    }

    /// Get all cached events for a specific call.
    ///
    /// Like [`Self::resume_session`], entries are re-enriched with the current
    /// context/user data before being returned for replay.
    pub fn get_events_for_call(&self, call_id: &CallId) -> Vec<EventCacheEntry> {
        let cache_state = self.event_cache.lock();

        cache_state
            .cache
            .iter()
            .filter(|entry| entry.call_id == *call_id)
            .map(|entry| self.reenrich_cache_entry(entry))
            .collect()
    }

    /// Register a DTMF tap for an active DtmfCollect on `call_id`.
    pub fn add_dtmf_tap(
        &self,
        call_id: CallId,
        tx: tokio::sync::mpsc::UnboundedSender<(Option<String>, char)>,
    ) {
        self.dtmf_taps.insert(call_id, tx);
    }

    /// Remove the DTMF tap for `call_id` (called when collection completes).
    pub fn remove_dtmf_tap(&self, call_id: &CallId) {
        self.dtmf_taps.remove(call_id);
    }

    /// Feed a PBX-injected DTMF digit (`call.send_dtmf`) to any active
    /// DtmfCollect tap for this call, mirroring how inbound `dtmf` events are
    /// tapped in `dispatch`. Without this, collections never observe digits
    /// that originate from the PBX side.
    pub fn feed_dtmf_tap(&self, call_id: &CallId, leg_id: Option<String>, digit: char) {
        if let Some(tx) = self.dtmf_taps.get(call_id) {
            let _ = tx.send((leg_id, digit));
        }
    }

    /// Send an event to every known session (broadcast).
    /// Call-scoped events (with `call_id`) carry it in the envelope so webhook
    /// consumers can correlate. Truly global events (agent_state_changed, etc.)
    /// have `call_id = None` and the envelope field is empty.
    ///
    /// This is the dispatch path used by addons that construct events
    /// dynamically (e.g. the CC addon's agent / queue / skill-group events).
    /// Contract: dynamically-built [`RwiEvent`]s declare their
    /// dispatch/enrichment-relevant fields on `meta` ([`EventMeta`]) — the
    /// gateway reads typed extractions only, never payload keys.
    /// Call-scoped broadcasts are enriched with flat context (caller/callee/
    /// names/direction) from the `CallMetaStore` exactly like call_owner events.
    pub fn broadcast_event(&self, event: &RwiEvent) {
        self.dispatch(&String::new(), event, DispatchTarget::Broadcast { webhook: true });
    }

    /// Broadcast without the webhook tap — the committed-writer path
    /// publishes its own confirmed webhook for the same fact, so this mirrors
    /// only the session fan-out and the event tap.
    // Wired by the cc committed agent-logout writer (cc Phase D cluster).
    #[allow(dead_code)]
    pub(crate) fn broadcast_event_without_webhook(&self, event: &RwiEvent) {
        self.dispatch(&String::new(), event, DispatchTarget::Broadcast { webhook: false });
    }

    /// Whether any webhook consumer is attached (the outbox may be shared
    /// with another node, so absence here does not prove absence everywhere).
    // Wired by the cc committed agent-logout writer (cc Phase D cluster).
    #[allow(dead_code)]
    pub fn has_webhook(&self) -> bool {
        self.webhook_tx
            .as_ref()
            .is_some_and(|tx| tx.receiver_count() > 0)
    }

    /// Enqueue an event with a caller-provided wire type and require an
    /// application acknowledgement (see `WebhookDelivery`).
    ///
    /// Contract: the receiver resolves the returned oneshot with `true` only
    /// after the event is durably applied (HTTP 2xx AND an event-specific
    /// ACK naming `event_id`, gated by
    /// `[rwi_webhook] require_event_ack`). When no webhook consumer is
    /// attached on this node the receipt resolves `false` immediately — the
    /// caller decides whether that is acceptable (another node sharing the
    /// outbox may still deliver). Consumed by the committed agent-logout
    /// writer (cc logout cluster).
    // Wired by the cc committed agent-logout writer (cc Phase D cluster).
    #[allow(dead_code)]
    pub fn enqueue_confirmed_webhook(
        &self,
        event: RwiEvent,
        event_id: String,
        wire_event_type: &'static str,
        cached_at: DateTime<Utc>,
    ) -> anyhow::Result<tokio::sync::oneshot::Receiver<bool>> {
        let (receipt, receiver) = tokio::sync::oneshot::channel();
        if let Some(tx) = &self.webhook_tx {
            let call_id = event.call_id.clone().unwrap_or_default();
            tx.send(EventCacheEntry {
                cached_at,
                call_id,
                event: self.enrich_flat_event(event),
                delivery: Some(WebhookDelivery {
                    event_id,
                    wire_event_type,
                    receipt: Arc::new(Mutex::new(Some(receipt))),
                }),
            })
            .map_err(|_| anyhow::anyhow!("RWI webhook handler is closed"))?;
        } else {
            // Another node may share the outbox and still have webhook delivery.
            let _ = receipt.send(false);
        }
        Ok(receiver)
    }

    /// Resume a session after disconnect.
    ///
    /// Returns all cached events (bounded by the cache's size/age window) for
    /// replay to the reconnecting session. Cached events are stored raw, so
    /// they are re-enriched here with the CURRENT call context and session
    /// user data — otherwise a replayed event would silently lose fields
    /// (e.g. `user_data`) that a live event carried.
    pub fn resume_session(&self) -> Vec<EventCacheEntry> {
        let cache_state = self.event_cache.lock();
        cache_state
            .cache
            .iter()
            .map(|entry| self.reenrich_cache_entry(entry))
            .collect()
    }

    /// Resume a specific call after disconnect.
    ///
    /// Returns the call's cached events for replay to the reconnecting session.
    pub fn resume_call(&self, call_id: &CallId) -> Vec<EventCacheEntry> {
        self.get_events_for_call(call_id)
    }

    /// Clone a cached entry, re-running enrichment against the live stores.
    fn reenrich_cache_entry(&self, entry: &EventCacheEntry) -> EventCacheEntry {
        EventCacheEntry {
            cached_at: entry.cached_at,
            call_id: entry.call_id.clone(),
            event: self.enrich_flat_event(entry.event.clone()),
            delivery: None,
        }
    }

    fn enrich_flat_event(&self, flat: RwiEvent) -> RwiEvent {
        // Destructure-move: the pipeline consumes the payload (zero clones);
        // identity fields are moved back into the rebuilt event below.
        let RwiEvent {
            event_type,
            kind,
            call_id,
            meta,
            payload,
        } = flat;
        let MergedCallContext {
            mut payload,
            ctx_agent_id,
            leg_sections,
        } = self.merge_call_context(
            &call_id,
            kind,
            payload,
            meta.has_transfer_source,
        );
        self.normalize_transfer_target(&mut payload, kind, meta.transfer_target.as_deref());
        self.merge_leg_sections(&mut payload, meta.leg_id.as_deref(), &leg_sections);
        let agent_id = meta.agent_id.as_deref().or(ctx_agent_id.as_deref());
        self.inject_origin_fields(&mut payload, agent_id);
        // Preserve the IVR execution id while carrying the trusted business
        // root of a split trunk re-entry (the visit runs on a control session
        // distinct from the root).
        if event_type == "ivr_step_trace"
            && let Some(call_id) = call_id.as_deref()
            && let Some(stored) = self.meta_store.get_sync(call_id)
            && stored.routing_session_id.as_deref() == Some(call_id)
            && let Some(root) = stored.session_id.as_deref().filter(|root| *root != call_id)
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert("root_session_id".to_string(), serde_json::Value::String(root.to_owned()));
        }
        RwiEvent {
            event_type,
            kind,
            meta,
            call_id,
            payload,
        }
    }

    fn merge_call_context(
        &self,
        call_id: &Option<String>,
        kind: EventKind,
        payload: serde_json::Value,
        has_transfer_source: bool,
    ) -> MergedCallContext {
        if let Some(call_id) = call_id
            && let Some(mut meta) = self.meta_store.get_sync(call_id)
        {
            let root = meta.session_id.clone();
            let routing = meta.routing_session_id.clone();
            let leg_data_key = meta.dispatch_data_key.clone();
            let ctx_agent_id = meta.agent_id.clone();
            // Take (not clone) — `From<CallMeta>` never maps leg sections,
            // so moving them out loses nothing.
            let leg_sections = std::mem::take(&mut meta.leg_sections);
            // The child's own stashed transfer origin (0.5.1: ride it on
            // EVERY call-scoped event) — captured before `from(meta)` moves
            // the meta. Synthesis from the attributed agent stays
            // transfer-only; an origin already on the child's own meta wins
            // over the root's.
            let own_transfer_stash = meta.transfer_source.clone();
            let mut payload = payload;
            if kind.contains(EventKind::TRANSFER) {
                // Idempotent on the dispatch path (the identity snapshot in
                // `dispatch` already merged) and fills the source on the
                // replay path. `has_own` keeps an event-declared source
                // authoritative over a meta-synthesized one.
                Self::snapshot_transfer_source(&mut payload, &meta, has_transfer_source);
                // (The authoritative stamp itself lives on the event meta —
                // set by the identity snapshot before caching.)
            }
            let ctx = crate::rwi::proto::EventCallContext::from(meta);
            let serde_json::Value::Object(mut map) = payload else {
                unreachable!("event payloads are objects by construction");
            };
            merge_event_context(&mut map, Some(&ctx));
            if let Some(source) = own_transfer_stash {
                map.entry("transfer_source".to_string()).or_insert(
                    serde_json::to_value(&source).unwrap_or(serde_json::Value::Null),
                );
            }
            // Root-session fallback for the transfer-flow marker: a child
            // leg dispatches under its own call_id whose meta carries no
            // `transfer_source` — the stash landed on the ROOT session's
            // meta. Borrow the root's marker so every leg of the logical
            // call reports the same origin (existing keys win).
            if let Some(src_root) = root.as_deref().filter(|root| *root != call_id.as_str())
                && let Some(source) = self
                    .meta_store
                    .get_sync(src_root)
                    .and_then(|m| m.transfer_source)
            {
                map.entry("transfer_source".to_string()).or_insert(
                    serde_json::to_value(&source).unwrap_or(serde_json::Value::Null),
                );
            }
            // Business context set on the root call rides every leg's
            // events (the root id lives in the leg's CallMeta).
            attach_user_data(
                &mut map,
                leg_data_key.as_deref(),
                call_id,
                routing.as_deref(),
                root.as_deref(),
                &self.user_data,
            );
            return MergedCallContext {
                payload: serde_json::Value::Object(map),
                ctx_agent_id,
                leg_sections,
            };
        }
        if let Some(call_id) = call_id {
            tracing::debug!(
                call_id = %call_id,
                "event enrichment missed: no CallMeta entry"
            );
            // Deferred-removal window: the call meta may be gone while the
            // business context lingers — keep attaching it.
            let mut map = match payload {
                serde_json::Value::Object(map) => map,
                other => unreachable!("event payloads are objects by construction: {other:?}"),
            };
            attach_user_data(&mut map, None, call_id, None, None, &self.user_data);
            return MergedCallContext {
                payload: serde_json::Value::Object(map),
                ctx_agent_id: None,
                leg_sections: Default::default(),
            };
        }
        MergedCallContext {
            payload,
            ctx_agent_id: None,
            leg_sections: Default::default(),
        }
    }

    /// Canonical `transfer_target` form for transfer events: several
    /// emitters report the raw Refer-To / consult target, which for a bare
    /// extension is `"1003"`. Normalize scheme-less, host-less values to
    /// `sip:1003` so webhook consumers see one stable, URI-shaped contract.
    /// Values that already carry a host (`@`) or any scheme (`:`) pass
    /// through untouched. The target is read from the typed extraction —
    /// the payload write is the wire contract itself.
    fn normalize_transfer_target(
        &self,
        payload: &mut serde_json::Value,
        kind: EventKind,
        transfer_target: Option<&str>,
    ) {
        if !kind.contains(EventKind::TRANSFER) {
            return;
        }
        let Some(target) = transfer_target else {
            return;
        };
        let t = target.trim();
        if t.is_empty() || t.contains('@') || t.contains(':') {
            return;
        }
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "transfer_target".to_string(),
                serde_json::Value::String(format!("sip:{t}")),
            );
        }
    }

    /// Per-leg typed sections ride only the events of their own leg. The
    /// leg id comes from the typed extraction.
    fn merge_leg_sections(
        &self,
        payload: &mut serde_json::Value,
        leg_id: Option<&str>,
        leg_sections: &LegSections,
    ) {
        if let Some(leg_id) = leg_id
            && let Some(sections) = leg_sections.get(leg_id)
            && let Some(obj) = payload.as_object_mut()
        {
            for (key, val) in sections {
                obj.entry(key.clone()).or_insert_with(|| val.clone());
            }
        }
    }

    /// Build the committed blind-transfer release for `transfer`: only an
    /// agent / queue / refer source with a non-empty agent id qualifies, and
    /// the event must still be rooted at the transfer's own call id. The
    /// retained payload holds just the business fields needed to reconstruct
    /// the release on the transferor's node (user data is already replicated
    /// by the gateway; `sip_headers` never leaves the node).
    pub(crate) fn blind_transfer_release(
        &self,
        transfer: &crate::rwi::CallTransferred,
    ) -> Option<crate::rwi::event::BlindTransferRelease> {
        let source = transfer.transfer_source.as_ref()?;
        let agent = source.agent_id.as_deref()?.trim();
        if agent.is_empty() || !matches!(source.source_type.as_str(), "agent" | "queue" | "refer") {
            return None;
        }
        let flat_event = RwiEvent::from_spec(transfer, None);
        let flat = self.snapshot_recording_identity(&flat_event);
        let mut event = self.enrich_flat_event(flat.into_owned()).payload;
        let root = transfer.call_id.as_str();
        let fields = event.as_object_mut()?;
        if fields.get("session_id").and_then(serde_json::Value::as_str) != Some(root) {
            return None;
        }
        fields.retain(|key, _| {
            matches!(
                key.as_str(),
                "call_id"
                    | "session_id"
                    | "direction"
                    | "agent_id"
                    | "queue_id"
                    | "root"
                    | "caller"
                    | "callee"
                    | "caller_name"
                    | "callee_name"
                    | "transfer_source"
                    | "transfer_target"
                    | "transfer_target_type"
                    | "node_ip"
                    | "recording_id"
            )
        });
        fields.insert("agent_id".into(), serde_json::json!(agent));
        Some(crate::rwi::event::BlindTransferRelease {
            id: uuid::Uuid::new_v4(),
            at: Utc::now(),
            root: root.to_owned(),
            event,
        })
    }

    /// Preserve only business data before asynchronous delivery; other fields stay dispatch-time values.
    pub fn snapshot_user_data(&self, mut event: RwiEvent) -> RwiEvent {
        let (leg_key, routing, root) = event
            .call_id
            .as_ref()
            .and_then(|call_id| self.meta_store.get_sync(call_id))
            .map(|meta| {
                (
                    meta.dispatch_data_key.clone(),
                    meta.routing_session_id.clone(),
                    meta.session_id.clone(),
                )
            })
            .unwrap_or_default();
        self.inject_user_data(
            &mut event.payload,
            leg_key.as_deref(),
            event.call_id.as_deref(),
            routing.as_deref(),
            root.as_deref(),
        );
        event
    }

    fn inject_user_data(
        &self,
        payload: &mut serde_json::Value,
        leg_data_key: Option<&str>,
        call_id: Option<&str>,
        routing: Option<&str>,
        root: Option<&str>,
    ) {
        let Some(call_id) = call_id else { return };
        let Some(obj) = payload
            .as_object_mut()
            .filter(|obj| !obj.contains_key("user_data"))
        else {
            return;
        };
        if let Some(data) = self.resolve_user_data(leg_data_key, call_id, routing, root) {
            obj.insert("user_data".to_string(), serde_json::Value::Object(data));
        }
    }

    /// Stamp origin fields onto an event payload:
    /// - `node_ip` — this node's cluster IP (when cluster is enabled).
    /// - `client_ip` — the registered client IP of the attributed agent
    ///   (typed `agent_id` extraction), when a lookup is configured.
    ///
    /// Stamp semantics: existing keys win (`entry().or_insert`), matching
    /// the `merge_event_context` convention — hand-built payloads may
    /// pre-carry origin fields.
    fn inject_origin_fields(&self, payload: &mut serde_json::Value, agent_id: Option<&str>) {
        if let Some(obj) = payload.as_object_mut() {
            if let Some(ip) = &self.node_ip {
                obj.entry("node_ip".to_string())
                    .or_insert_with(|| serde_json::Value::String(ip.clone()));
            }
            if let Some(lookup) = &self.client_ip_lookup
                && let Some(ip) = agent_id.and_then(|agent_id| lookup(agent_id))
            {
                obj.entry("client_ip".to_string())
                    .or_insert_with(|| serde_json::Value::String(ip.to_string()));
            }
        }
    }

    fn send_flat_to_session(&self, session_id: &SessionId, flat: &RwiEvent) {
        if let Some(sender) = self.session_event_senders.get(session_id) {
            if let Some(filter) = self.session_event_filters.get(session_id) {
                if !filter.contains(flat.event_type) {
                    return;
                }
            }
            let _ = sender.send(flat.payload.clone());
        }
    }

    pub fn broadcast<E: RwiEventSpec>(&self, event: &E) {
        let flat = RwiEvent::from_spec(event, None);
        self.dispatch(&String::new(), &flat, DispatchTarget::Broadcast { webhook: true });
    }

    pub fn send_to_owner<E: RwiEventSpec>(&self, event: &E) {
        let Some(cid) = event.call_id().map(ToOwned::to_owned) else {
            warn!("send_to_owner: event has no call_id, skipping");
            return;
        };
        let flat = RwiEvent::from_spec(event, None);
        self.dispatch(&cid, &flat, DispatchTarget::Owner(&cid));
    }

    /// Publish a mirror transition only to the controlling WebSocket
    /// session: cached for resume, never sent to the webhook tap (the
    /// registration node owns webhook publication and session hooks).
    pub(crate) fn send_to_owner_socket<E: RwiEventSpec>(&self, event: &E) {
        if let Some(call_id) = event.call_id()
            && let Some(owner) = self.call_ownership.get(call_id)
        {
            let flat = RwiEvent::from_spec(event, None);
            self.cache_event(&call_id.to_owned(), &flat);
            let enriched = self.enrich_flat_event(flat);
            self.send_flat_to_session(owner, &enriched);
        }
    }

    /// call id as a context — one cache entry and one webhook pass for both
    /// audiences. Used by the transcript event family so non-owner monitors
    /// (dashboards, coach panels) mirror the stream without a second dispatch
    /// duplicating cache/webhook traffic.
    pub fn send_to_owner_and_fan_out<E: RwiEventSpec>(&self, event: &E) {
        let Some(cid) = event.call_id().map(ToOwned::to_owned) else {
            warn!("send_to_owner_and_fan_out: event has no call_id, skipping");
            return;
        };
        let flat = RwiEvent::from_spec(event, None);
        self.dispatch(&cid, &flat, DispatchTarget::OwnerAndFanOut);
    }

    /// single event out to several call owners. Caches and forwards to the
    /// webhook/tap exactly like [`Self::send_to_owner`].
    pub(crate) fn send_flat_to_owner(&self, event: &RwiEvent) {
        if let Some(call_id) = event.call_id.as_ref() {
            self.dispatch(call_id, event, DispatchTarget::Owner(call_id));
        }
    }

    pub fn send_to_owner_at<E: RwiEventSpec>(&self, call_id: &CallId, event: &E) {
        let flat = RwiEvent::from_spec(event, None);
        self.dispatch(call_id, &flat, DispatchTarget::Owner(call_id));
    }

    pub fn fan_out<E: RwiEventSpec>(&self, context: &str, event: &E) {
        self.fan_out_excluding(context, event, None);
    }

    pub fn fan_out_excluding<E: RwiEventSpec>(
        &self,
        context: &str,
        event: &E,
        exclude: Option<&SessionId>,
    ) {
        let Some(cid) = event.call_id().map(ToOwned::to_owned) else {
            warn!("fan_out: event has no call_id, skipping");
            return;
        };
        let flat = RwiEvent::from_spec(event, None);
        self.dispatch(&cid, &flat, DispatchTarget::FanOut(context, exclude));
    }
}

impl Default for RwiGateway {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ClaimError {
    AlreadyOwned,
    SessionNotFound,
}

/// Upper bound for the serialized session user data object (16 KiB). Guards
/// against unbounded memory growth from REST/RWI writers.
pub const MAX_USER_DATA_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum SetUserDataError {
    /// No live call meta for the session — the call is unknown or finished.
    SessionNotFound,
    /// Serialized user data exceeds [`MAX_USER_DATA_BYTES`].
    TooLarge { size: usize },
    /// The key belongs to an adopted leg's root on a foreign node: the root's
    /// user data is owned by its home node, and this node only hosts the
    /// agent leg's own (leg-private) snapshot. Writing the root's key here
    /// would replicate the leg's view over the home node's object.
    AdoptedLegKey,
}

impl std::fmt::Display for SetUserDataError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SetUserDataError::SessionNotFound => write!(f, "session not found"),
            SetUserDataError::AdoptedLegKey => write!(
                f,
                "the call id addresses an adopted leg's root: write the root's user data on its home node"
            ),
            SetUserDataError::TooLarge { size } => write!(
                f,
                "user data too large: {} bytes (max {})",
                size, MAX_USER_DATA_BYTES
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rwi::auth::RwiIdentity;

    fn create_identity() -> RwiIdentity {
        RwiIdentity {
            token: "t".into(),
            scopes: vec![],
            description: None,
        }
    }

    /// Addon typed sections merge into the payload under their reserved key
    /// (existing keys win), and per-leg sections ride only the matching
    /// leg's events.
    #[tokio::test]
    async fn test_sections_merge_into_payload() {
        let gw = RwiGateway::new();
        let mut meta = crate::rwi::proto::CallMeta::default();
        meta.sections
            .insert("cc".to_string(), serde_json::json!({"skill": "l2"}));
        meta.leg_sections.insert(
            "agent".to_string(),
            std::collections::BTreeMap::from([("wrapup".to_string(), serde_json::json!(30))]),
        );
        gw.meta_store
            .insert("call-s1".to_string(), meta);

        // Session-level section rides the plain event.
        let ev = crate::rwi::event::RwiEvent::from_spec(
            &crate::rwi::CallAnswered {
                leg_id: None,
                leg_role: None,
                call_id: "call-s1".into(),
            },
            None,
        );
        let enriched = gw.enrich_flat_event(ev);
        assert_eq!(enriched.payload["cc"]["skill"], "l2");

        // Leg section rides only the event carrying that leg_id.
        let leg_ev = crate::rwi::event::RwiEvent::from_spec(
            &crate::rwi::CallHeld {
                leg_role: Some("agent".into()),
                call_id: "call-s1".into(),
                leg_id: "agent".into(),
            },
            None,
        );
        let enriched_leg = gw.enrich_flat_event(leg_ev);
        assert_eq!(enriched_leg.payload["cc"]["skill"], "l2");
        assert_eq!(enriched_leg.payload["wrapup"], 30);

        // An unrelated leg's event gets the session section but not the
        // leg section.
        let other = crate::rwi::event::RwiEvent::from_spec(
            &crate::rwi::CallHeld {
                leg_role: Some("caller".into()),
                call_id: "call-s1".into(),
                leg_id: "caller".into(),
            },
            None,
        );
        let enriched_other = gw.enrich_flat_event(other);
        assert_eq!(enriched_other.payload["cc"]["skill"], "l2");
        assert!(enriched_other.payload.get("wrapup").is_none());
    }

    #[tokio::test]
    async fn test_broadcast_generic() {
        let mut gw = RwiGateway::new();
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);
        gw.broadcast(&crate::rwi::CallRinging {
            leg_id: None,
            call_id: "c1".into(),
            early_media: false,
                agent_id: None,
                agent_name: None,
            leg_role: None,
            });
        let v = rx.recv().await.unwrap();
        assert!(v.to_string().contains("call_ringing"));
    }

    #[tokio::test]
    async fn test_send_to_owner_generic() {
        let mut gw = RwiGateway::new();
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);
        gw.claim_call_ownership(&sid, "c1".into(), OwnershipMode::Control)
            .unwrap();
        gw.meta_store.insert("c1".into(), Default::default());
        gw.send_to_owner(&crate::rwi::CallAnswered {
            leg_id: None,
            call_id: "c1".into(),
            leg_role: None,
            });
        let v = rx.recv().await.unwrap();
        assert!(v.to_string().contains("call_answered"));
    }

    /// Transcript delivery: `send_to_owner_and_fan_out` reaches the owning
    /// session AND every session subscribed to the call id as a context, in
    /// exactly ONE cache/webhook pass — a non-subscribed session sees nothing
    /// and the event tap receives a single copy.
    #[tokio::test]
    async fn test_send_to_owner_and_fan_out_reaches_owner_and_subscribers() {
        let mut gw = RwiGateway::new();
        let owner_sid = gw.create_session(create_identity()).read().id.clone();
        let (owner_tx, mut owner_rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&owner_sid, owner_tx);
        gw.claim_call_ownership(&owner_sid, "c1".into(), OwnershipMode::Control)
            .unwrap();
        gw.meta_store.insert("c1".into(), Default::default());

        let sub_sid = gw.create_session(create_identity()).read().id.clone();
        let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sub_sid, sub_tx);
        assert!(
            gw.subscribe(&sub_sid, vec!["c1".to_string()], None),
            "subscribe to the call-id context"
        );

        let bystander_sid = gw.create_session(create_identity()).read().id.clone();
        let (bystander_tx, mut bystander_rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&bystander_sid, bystander_tx);

        let mut tap = gw.subscribe_events();

        gw.send_to_owner_and_fan_out(&crate::rwi::TranscriptFinal {
            call_id: "c1".into(),
            side: "caller".into(),
            text: "hello".into(),
            start_ms: 0,
            end_ms: 900,
            lang: None,
            provider: None,
        });

        // Owner received the event.
        let owner_v = owner_rx.recv().await.unwrap();
        assert!(owner_v.to_string().contains("transcript_final"));
        // Context subscriber mirrored the same event.
        let sub_v = sub_rx.recv().await.unwrap();
        assert!(sub_v.to_string().contains("transcript_final"));
        // Exactly one event-tap copy (single cache/webhook pass).
        let tap_entry = tap.recv().await.unwrap();
        assert_eq!(tap_entry.event.event_type, "transcript_final");
        assert!(
            tap.try_recv().is_err(),
            "the tap must not receive a duplicate copy"
        );
        // The bystander session saw nothing.
        assert!(bystander_rx.try_recv().is_err(), "non-subscriber must stay silent");
    }

    /// Agent-initiated originates seed `CallMeta` with the originating agent
    /// before `call_created` is sent (the CC hook only publishes agent context
    /// at ringing — too late for `call_created`). The enrichment must flatten
    /// the agent attribution into the event payload.
    #[tokio::test]
    async fn test_call_created_enriched_with_originating_agent() {
        let mut gw = RwiGateway::new();
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);
        gw.claim_call_ownership(&sid, "cti-1".into(), OwnershipMode::Control)
            .unwrap();
        gw.meta_store.insert(
            "cti-1".into(),
            crate::rwi::proto::CallMeta {
                direction: Some("outbound".into()),
                agent_id: Some("1001".into()),
                agent_name: Some("Alice".into()),
                ..Default::default()
            },
        );

        gw.send_to_owner(&crate::rwi::CallCreated {
            leg_id: None,
            leg_role: None,
            call_id: "cti-1".into(),
            context: "default".into(),
            caller: "sip:1001@rustpbx.com".into(),
            callee: "sip:10086@carrier".into(),
            trunk: None,
            sip_headers: Default::default(),
            caller_name: None,
            callee_name: None,
            called_phone: None,
            app_id: None,
            routing_target: None,
            uuid: None,
            routing_path: None,
        });

        let v = rx.recv().await.unwrap();
        assert_eq!(v["event_type"], "call_created");
        assert_eq!(v["direction"], "outbound");
        assert_eq!(v["agent_id"], "1001");
        assert_eq!(v["agent_name"], "Alice");
    }

    /// queue_agent_* events always describe the CC agent leg: `leg_role`
    /// must serialize as `"agent"` (and stay absent when unset — the
    /// `skip_serializing_if` contract leg-scoped consumers rely on).
    #[test]
    fn queue_agent_events_carry_agent_leg_role() {
        let offered = crate::rwi::QueueAgentOffered {
            call_id: "c1".into(),
            queue_id: "support".into(),
            agent_id: "1003".into(),
            leg_id: Some("leg-1".into()),
            leg_role: Some("agent".into()),
        };
        let v = serde_json::to_value(&offered).expect("serialize");
        assert_eq!(
            <crate::rwi::QueueAgentOffered as crate::rwi::RwiEventSpec>::TYPE,
            "queue_agent_offered"
        );
        assert_eq!(v["leg_role"], "agent");
        assert_eq!(v["leg_id"], "leg-1");

        let no_answer = crate::rwi::QueueAgentNoAnswer {
            call_id: "c1".into(),
            queue_id: "support".into(),
            agent_id: "1003".into(),
            attempt: 1,
            leg_id: None,
            leg_role: Some("agent".into()),
        };
        let v = serde_json::to_value(&no_answer).expect("serialize");
        assert_eq!(v["leg_role"], "agent");
        assert!(v.get("leg_id").is_none(), "unset leg_id must be omitted");

        let rejected = crate::rwi::QueueAgentRejected {
            call_id: "c1".into(),
            queue_id: "support".into(),
            agent_id: "1003".into(),
            attempt: 2,
            leg_id: Some("leg-2".into()),
            leg_role: Some("agent".into()),
        };
        let v = serde_json::to_value(&rejected).expect("serialize");
        assert_eq!(
            <crate::rwi::QueueAgentRejected as crate::rwi::RwiEventSpec>::TYPE,
            "queue_agent_rejected"
        );
        assert_eq!(v["leg_role"], "agent");
        assert_eq!(v["leg_id"], "leg-2");
        assert_eq!(v["attempt"], 2);

        // Session-scoped events keep the "leg_role only on leg events"
        // contract: the field must not appear at all.
        let session_hangup = crate::rwi::CallHangup {
            scope: crate::rwi::CallHangupScope::Call,
            leg_id: None,
            leg_role: None,
            call_id: "c1".into(),
            reason: None,
            hangup_by: None,
            sip_status: None,
            duration_secs: None,
        };
        let v = serde_json::to_value(&session_hangup).expect("serialize");
        assert!(
            v.get("leg_role").is_none(),
            "session-scoped events must not carry leg_role"
        );

        // `call_answered` is session-scoped BY POLICY (the winner's connect is
        // described by leg-level `call_ringing`/`call_hangup` and
        // `queue_agent_connected`; a leg-level answered event is forbidden —
        // see the sip_session session-level-only test). The session event must
        // therefore omit BOTH leg fields entirely.
        let session_answered = crate::rwi::CallAnswered {
            leg_id: None,
            leg_role: None,
            call_id: "c1".into(),
        };
        let v = serde_json::to_value(&session_answered).expect("serialize");
        assert!(
            v.get("leg_id").is_none() && v.get("leg_role").is_none(),
            "session-scoped call_answered must not carry leg fields, got {v}"
        );

        // The leg-scoped `call_hangup` is the `leg_role == "agent"` filter
        // surface: it must serialize the complete attribution payload
        // (leg_id + leg_role + hangup_by + duration_secs), and the
        // session-scoped variant must omit every leg-only field.
        let leg_hangup = crate::rwi::CallHangup {
            scope: crate::rwi::CallHangupScope::Leg,
            leg_id: Some("callee".into()),
            leg_role: Some("agent".into()),
            call_id: "c1".into(),
            reason: Some("UasBye".into()),
            hangup_by: Some("agent".into()),
            sip_status: None,
            duration_secs: Some(48),
        };
        let v = serde_json::to_value(&leg_hangup).expect("serialize");
        assert_eq!(v["leg_role"], "agent");
        assert_eq!(v["leg_id"], "callee");
        assert_eq!(v["hangup_by"], "agent");
        assert_eq!(v["duration_secs"], 48);
        assert_eq!(v["reason"], "UasBye");
    }

    #[test]
    fn recording_identity_synthesized_transfer_origin_is_pinned_for_replay() {
        let gw = RwiGateway::new();
        let source_id = "12345678-1234-4123-8123-123456789abc";
        gw.meta_store.insert("call-transfer".into(), crate::rwi::proto::CallMeta {
            agent_id: Some("1001".into()), recording_id: Some(source_id.into()),
            ..Default::default()
        });
        gw.send_to_owner(&crate::rwi::CallTransferred {
            call_id: "call-transfer".into(), transfer_target: Some("sip:1002@example.test".into()),
            transfer_target_type: Some("sip".into()), transfer_source: None, direction: None,
        });
        gw.meta_store.insert("call-transfer".into(), crate::rwi::proto::CallMeta {
            agent_id: Some("1002".into()),
            recording_id: Some("87654321-4321-4321-8321-cba987654321".into()),
            ..Default::default()
        });
        let replay = gw.get_events_for_call(&"call-transfer".into());
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].event.payload["transfer_source"]["agent_id"], "1001");
        assert_eq!(replay[0].event.payload["recording_id"], source_id);
    }

    /// Transfers attributed to an agent keep the nested `transfer_source`
    /// object intact through enrichment — the flat agent context must not
    /// shadow or overwrite the nested attribution.
    #[tokio::test]
    async fn test_call_transferred_enrichment_keeps_transfer_source() {
        let mut gw = RwiGateway::new();
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);
        gw.claim_call_ownership(&sid, "c1".into(), OwnershipMode::Control)
            .unwrap();
        gw.meta_store.insert(
            "c1".into(),
            crate::rwi::proto::CallMeta {
                agent_id: Some("2002".into()),
                transfer_source: Some(crate::rwi::TransferSource {
                    source_type: "agent".into(),
                    name: None,
                    ivr_node_id: None,
                    agent_id: Some("2002".into()),
                    agent_name: Some("Bob".into()),
                }),
                ..Default::default()
            },
        );

        gw.send_to_owner(&crate::rwi::CallTransferred {
            call_id: "c1".into(),
            direction: None,
            transfer_target: Some("sip:1003@rustpbx.com".into()),
            transfer_target_type: Some("sip".into()),
            transfer_source: Some(crate::rwi::TransferSource {
                source_type: "agent".into(),
                name: None,
                ivr_node_id: None,
                agent_id: Some("2002".into()),
                agent_name: Some("Bob".into()),
            }),
        });

        let v = rx.recv().await.unwrap();
        assert_eq!(v["event_type"], "call_transferred");
        assert_eq!(v["agent_id"], "2002");
        assert_eq!(v["transfer_source"]["source_type"], "agent");
        assert_eq!(v["transfer_source"]["agent_id"], "2002");
        assert_eq!(v["transfer_source"]["agent_name"], "Bob");
    }

    /// Every call-scoped event — not just `call_transferred` — carries the
    /// transfer-flow origin once the call meta holds it, and omits the key
    /// entirely for calls without a transfer context (default none).
    #[tokio::test]
    async fn plain_call_events_carry_transfer_source_from_call_meta() {
        let mut gw = RwiGateway::new();
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);
        gw.claim_call_ownership(&sid, "transferred".into(), OwnershipMode::Control)
            .unwrap();
        gw.claim_call_ownership(&sid, "plain".into(), OwnershipMode::Control)
            .unwrap();
        gw.meta_store.insert(
            "transferred".into(),
            crate::rwi::proto::CallMeta {
                transfer_source: Some(crate::rwi::TransferSource {
                    source_type: "queue".into(),
                    name: Some("support".into()),
                    ivr_node_id: None,
                    agent_id: Some("1001".into()),
                    agent_name: None,
                }),
                ..Default::default()
            },
        );
        gw.meta_store.insert("plain".into(), Default::default());

        for call_id in ["transferred", "plain"] {
            gw.send_to_owner(&crate::rwi::CallHangup {
                scope: crate::rwi::CallHangupScope::Call,
                leg_id: None,
                call_id: call_id.into(),
                reason: Some("normal".into()),
                hangup_by: Some("callee".into()),
                sip_status: None,
                duration_secs: None,
                leg_role: None,
            });
        }

        let transferred = rx.recv().await.unwrap();
        assert_eq!(transferred["event_type"], "call_hangup");
        assert_eq!(transferred["call_id"], "transferred");
        assert_eq!(transferred["transfer_source"]["source_type"], "queue");
        assert_eq!(transferred["transfer_source"]["name"], "support");
        assert_eq!(transferred["transfer_source"]["agent_id"], "1001");

        let plain = rx.recv().await.unwrap();
        assert_eq!(plain["event_type"], "call_hangup");
        assert_eq!(plain["call_id"], "plain");
        assert!(
            plain.get("transfer_source").is_none(),
            "no transfer context → key absent, got {plain}"
        );
    }

    /// A child leg dispatches under its own call_id whose meta carries no
    /// origin (the stash landed on the ROOT session) — enrichment borrows
    /// the root's marker so every leg of the logical call reports the same
    /// transfer origin. An origin already on the child's own meta wins.
    #[tokio::test]
    async fn child_events_inherit_transfer_source_from_root_meta() {
        let mut gw = RwiGateway::new();
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);
        for call_id in ["root-call", "consult-leg", "own-origin-leg"] {
            gw.claim_call_ownership(&sid, call_id.into(), OwnershipMode::Control)
                .unwrap();
        }
        let root_source = crate::rwi::TransferSource {
            source_type: "agent".into(),
            name: None,
            ivr_node_id: None,
            agent_id: Some("1001".into()),
            agent_name: None,
        };
        gw.meta_store.insert(
            "root-call".into(),
            crate::rwi::proto::CallMeta {
                session_id: Some("root-call".into()),
                transfer_source: Some(root_source.clone()),
                ..Default::default()
            },
        );
        gw.meta_store.insert(
            "consult-leg".into(),
            crate::rwi::proto::CallMeta {
                session_id: Some("root-call".into()),
                ..Default::default()
            },
        );
        gw.meta_store.insert(
            "own-origin-leg".into(),
            crate::rwi::proto::CallMeta {
                session_id: Some("root-call".into()),
                transfer_source: Some(crate::rwi::TransferSource {
                    source_type: "ivr".into(),
                    name: Some("sales".into()),
                    ivr_node_id: None,
                    agent_id: None,
                    agent_name: None,
                }),
                ..Default::default()
            },
        );

        for call_id in ["consult-leg", "own-origin-leg"] {
            gw.send_to_owner(&crate::rwi::CallAnswered {
                leg_id: Some("leg-1".into()),
                leg_role: Some("consult".into()),
                call_id: call_id.into(),
            });
        }

        let inherited = rx.recv().await.unwrap();
        assert_eq!(inherited["call_id"], "consult-leg");
        assert_eq!(
            inherited["transfer_source"]["source_type"], "agent",
            "child without own origin borrows the root's: {inherited}"
        );
        assert_eq!(inherited["transfer_source"]["agent_id"], "1001");

        let own = rx.recv().await.unwrap();
        assert_eq!(own["call_id"], "own-origin-leg");
        assert_eq!(
            own["transfer_source"]["source_type"], "ivr",
            "the child's own origin must not be overwritten by the root's: {own}"
        );
    }

    #[tokio::test]
    async fn test_call_finished_releases_both_ownership_indexes() {
        let mut gw = RwiGateway::new();
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);
        gw.claim_call_ownership(&sid, "c1".into(), OwnershipMode::Control)
            .unwrap();

        // The final SipSession event is routed before the finished
        // notification removes ownership.
        gw.send_to_owner(&crate::rwi::CallHangup {
            scope: crate::rwi::CallHangupScope::Call,
            leg_id: None,
            call_id: "c1".into(),
            reason: Some("normal".into()),
            hangup_by: Some("callee".into()),
            sip_status: None,
            duration_secs: None,
            leg_role: None,
            });
        assert_eq!(rx.recv().await.unwrap()["event_type"], "call_hangup");

        assert!(gw.call_finished(&"c1".to_string()));
        assert!(!gw.call_ownership.contains_key("c1"));
        assert!(!gw.sessions[&sid].read().owns_call("c1"));
        assert!(gw.meta_store.get_sync("c1").is_none());
        assert!(!gw.call_finished(&"c1".to_string()));
    }

    // ── session user data ──────────────────────────────────────────────────

    fn setup_owned_call(
        gw: &mut RwiGateway,
        call_id: &str,
    ) -> mpsc::UnboundedReceiver<serde_json::Value> {
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);
        gw.claim_call_ownership(&sid, call_id.to_string(), OwnershipMode::Control)
            .unwrap();
        gw.meta_store
            .insert(call_id.to_string(), Default::default());
        rx
    }

    #[tokio::test]
    async fn test_initial_user_data_syncs_without_an_update_event() {
        let mut gw = RwiGateway::new();
        let mut rx = setup_owned_call(&mut gw, "sess-1");
        let session_id = "sess-1".to_string();
        gw.apply_remote_user_data(&session_id, Some(serde_json::json!({"ticket": ""})));
        gw.initialize_user_data(
            &session_id,
            serde_json::json!({
                "ticket": "must-not-overwrite", "context": "context_test"
            })
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "initialization must not announce an update"
        );
        gw.send_to_owner(&crate::rwi::CallAnswered {
            leg_id: None,
            call_id: session_id.clone(),
            leg_role: None,
        });
        let event = rx.recv().await.unwrap();
        assert_eq!(event["user_data"]["ticket"], "");
        assert_eq!(event["user_data"]["context"], "context_test");
        gw.call_finished(&session_id);
        assert!(gw.get_user_data(&session_id).is_empty());
    }

    /// Case 096 review P1-2: a session that adopted its logical root's id
    /// must not clear `user_data[root]` nor broadcast the removal to peers
    /// when it finishes — the root's home node owns that lifecycle.
    #[tokio::test]
    async fn adopted_root_key_session_finish_keeps_user_data_and_broadcasts_nothing() {
        let mut gw = RwiGateway::new();
        let _rx = setup_owned_call(&mut gw, "root-m");
        let session_id = "root-m".to_string();
        let log = StdArc::new(parking_lot::Mutex::new(Vec::new()));
        let hook_log = log.clone();
        gw.set_user_data_sync(Some(StdArc::new(move |sid: &SessionId, data| {
            hook_log.lock().push((sid.clone(), data));
        })));
        gw.set_user_data(
            &session_id.clone(),
            serde_json::json!({"kz_GVPID": "s_1"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();

        // The finish path itself carries the gate (the guard passes it).
        gw.call_finished_inner(&session_id, false);
        let entries = log.lock();
        assert!(
            entries.iter().all(|(_, data)| data.is_some()),
            "no removal sync may be broadcast for the shared root key: {entries:?}"
        );
        drop(entries);
        assert!(
            gw.user_data.contains_key(&session_id),
            "the root's data must survive an adopted leg's finish"
        );

        // The root's own finish removes and broadcasts exactly once.
        gw.call_finished(&session_id);
        assert!(gw.get_user_data(&session_id).is_empty());
        let entries = log.lock();
        assert!(
            entries.iter().any(|(sid, data)| *sid == session_id && data.is_none()),
            "the root's own finish still broadcasts the removal"
        );
    }

    #[tokio::test]
    async fn test_set_user_data_replaces_wholesale_and_emits_event() {
        let mut gw = RwiGateway::new();
        let mut rx = setup_owned_call(&mut gw, "sess-1");

        let mut data = serde_json::Map::new();
        data.insert("crm_id".to_string(), serde_json::json!("C-1001"));
        data.insert("nested".to_string(), serde_json::json!({"tier": "gold"}));
        gw.set_user_data(&"sess-1".to_string(), data).unwrap();

        // Stored wholesale, keyed by session_id.
        let stored = gw.get_user_data(&"sess-1".to_string());
        assert_eq!(
            stored.get("crm_id").and_then(|v| v.as_str()),
            Some("C-1001")
        );

        // Replace-all: the previous object is fully discarded.
        let mut replacement = serde_json::Map::new();
        replacement.insert("ticket_id".to_string(), serde_json::json!("T-9"));
        gw.set_user_data(&"sess-1".to_string(), replacement)
            .unwrap();
        let stored = gw.get_user_data(&"sess-1".to_string());
        assert!(stored.get("crm_id").is_none(), "old keys must not survive");
        assert_eq!(
            stored.get("ticket_id").and_then(|v| v.as_str()),
            Some("T-9")
        );

        // Both updates announced with the full new value.
        let first = rx.recv().await.unwrap();
        assert_eq!(first["event_type"], "call_userdata_updated");
        assert_eq!(first["user_data"]["crm_id"], "C-1001");
        let second = rx.recv().await.unwrap();
        assert_eq!(second["event_type"], "call_userdata_updated");
        assert_eq!(second["user_data"]["ticket_id"], "T-9");
        assert!(second["user_data"].get("crm_id").is_none());
    }

    #[tokio::test]
    async fn test_set_user_data_unknown_session_rejected() {
        let mut gw = RwiGateway::new();
        let err = gw
            .set_user_data(&"ghost".to_string(), serde_json::Map::new())
            .unwrap_err();
        assert_eq!(err, SetUserDataError::SessionNotFound);
        assert!(gw.get_user_data(&"ghost".to_string()).is_empty());
    }

    /// A transfer CHILD session (CallMeta.session_id pointing at its root)
    /// reads the root's user data — the shared screen-pop payload travels
    /// with the logical call, not the individual leg.
    #[tokio::test]
    async fn test_get_user_data_transfer_child_inherits_root() {
        let mut gw = RwiGateway::new();
        let mut rx = setup_owned_call(&mut gw, "sess-root");
        gw.meta_store
            .insert("sess-root".into(), crate::rwi::proto::CallMeta {
                session_id: Some("sess-root".into()),
                ..Default::default()
            });
        gw.meta_store
            .insert("sess-child".into(), crate::rwi::proto::CallMeta {
                session_id: Some("sess-root".into()),
                ..Default::default()
            });

        let mut data = serde_json::Map::new();
        data.insert("crm_id".to_string(), serde_json::json!("C-7"));
        gw.set_user_data(&"sess-root".to_string(), data).unwrap();
        let _ = rx.try_recv();

        // Child has no entry of its own but resolves through its root meta.
        let stored = gw.get_user_data(&"sess-child".to_string());
        assert_eq!(stored.get("crm_id").and_then(|v| v.as_str()), Some("C-7"));

        // Unknown session (no meta, no data) stays empty.
        assert!(gw.get_user_data(&"sess-unknown".to_string()).is_empty());

        // Self-referential meta must not loop or fabricate data.
        gw.meta_store
            .insert("sess-orphan".into(), crate::rwi::proto::CallMeta {
                session_id: Some("sess-orphan".into()),
                ..Default::default()
            });
        assert!(gw.get_user_data(&"sess-orphan".to_string()).is_empty());
    }

    #[tokio::test]
    async fn test_set_user_data_too_large_rejected() {
        let mut gw = RwiGateway::new();
        let mut rx = setup_owned_call(&mut gw, "sess-1");

        let mut data = serde_json::Map::new();
        data.insert(
            "blob".to_string(),
            serde_json::Value::String("x".repeat(MAX_USER_DATA_BYTES + 1)),
        );
        let err = gw.set_user_data(&"sess-1".to_string(), data).unwrap_err();
        assert!(matches!(err, SetUserDataError::TooLarge { .. }));
        // Nothing stored, no event emitted.
        assert!(gw.get_user_data(&"sess-1".to_string()).is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_user_data_rides_call_events() {
        let mut gw = RwiGateway::new();
        let mut rx = setup_owned_call(&mut gw, "sess-1");

        let mut data = serde_json::Map::new();
        data.insert("customer_id".to_string(), serde_json::json!(42));
        gw.set_user_data(&"sess-1".to_string(), data).unwrap();
        let _ = rx.recv().await.unwrap(); // consume the call_userdata_updated event

        // A subsequent call-scoped event carries user_data via enrichment.
        gw.send_to_owner(&crate::rwi::CallAnswered {
            leg_id: None,
            call_id: "sess-1".into(),
            leg_role: None,
            });
        let event = rx.recv().await.unwrap();
        assert_eq!(event["event_type"], "call_answered");
        assert_eq!(event["user_data"]["customer_id"], 42);
    }

    /// Business context is set on the root session, but a transferred leg runs
    /// in a child session. Its events must still carry the root's `user_data`
    /// (docs promise it on every call-scoped event).
    #[tokio::test]
    async fn test_user_data_falls_back_to_root_session_on_child_events() {
        let mut gw = RwiGateway::new();
        let mut rx = setup_owned_call(&mut gw, "root-1");
        let mut data = serde_json::Map::new();
        data.insert("context_id".to_string(), serde_json::json!("root-value"));
        gw.set_user_data(&"root-1".to_string(), data).unwrap();
        let _ = rx.recv().await.unwrap(); // consume call_userdata_updated

        // A transfer-target leg: its CallMeta points back at the root session.
        gw.meta_store.insert(
            "child-1".to_string(),
            crate::rwi::proto::CallMeta {
                session_id: Some("root-1".to_string()),
                ..Default::default()
            },
        );

        let flat = RwiEvent::from_spec(
            &crate::rwi::CallHangup {
                scope: crate::rwi::CallHangupScope::Call,
                leg_id: None,
                call_id: "child-1".into(),
                reason: None,
                hangup_by: None,
                sip_status: None,
                duration_secs: None,
                leg_role: None,
},
            None,
        );
        let enriched = gw.enrich_flat_event(flat.clone());
        assert_eq!(enriched.payload["user_data"]["context_id"], "root-value");
        assert_eq!(gw.get_user_data(&"child-1".into())["context_id"], "root-value");

        // A child-owned object replaces the inherited object, including empty.
        gw.set_user_data(
            &"child-1".into(),
            serde_json::json!({"context_id": "child-value"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
        assert_eq!(gw.get_user_data(&"child-1".into())["context_id"], "child-value");
        assert_eq!(
            gw.enrich_flat_event(flat.clone()).payload["user_data"]["context_id"],
            "child-value"
        );
        gw.set_user_data(&"child-1".into(), serde_json::Map::new())
            .unwrap();
        assert!(gw.get_user_data(&"child-1".into()).is_empty());
        assert_eq!(
            gw.enrich_flat_event(flat.clone()).payload["user_data"],
            serde_json::json!({})
        );
    }

    /// An adopted leg's dispatched object lives under its leg-private key and
    /// wins outright: a replica of the root's object landing afterwards, and
    /// the root's own object, cannot change what the leg reports (review rows
    /// 1-3). A leg WITHOUT a snapshot keeps the plain nearest-object order.
    #[tokio::test]
    async fn test_adopted_leg_resolves_its_dispatch_snapshot_over_the_root_key() {
        let mut gw = RwiGateway::new();
        let mut rx = setup_owned_call(&mut gw, "root-1");
        // The adopted leg: own id = the root's id, declared child role.
        gw.meta_store.insert(
            "root-1".to_string(),
            crate::rwi::proto::CallMeta {
                session_id: Some("root-1".to_string()),
                child_leg_role: Some("agent".to_string()),
                ..Default::default()
            },
        );

        // The dispatch carried the queue access's object; it installs under
        // the leg-private key.
        let leg_key = "leg-snapshot-1".to_string();
        gw.install_dispatch_snapshot(
            &"root-1".to_string(),
            &leg_key,
            serde_json::json!({"kz_GVPID": "current"}),
        );
        assert!(rx.try_recv().is_err(), "the install must not announce an update");

        // A replica of the root's object arrives late — the leg still reports
        // the dispatched object.
        gw.apply_remote_user_data(&"root-1".to_string(), Some(serde_json::json!({"main_only": "m1"})));
        assert_eq!(
            gw.get_user_data(&"root-1".into())["kz_GVPID"],
            "current",
            "the leg's snapshot must win over a late root replica"
        );

        // The explicit-clear carry pins an empty object the same way: a
        // farther object does not leak back in.
        let leg_key_clear = "leg-snapshot-2".to_string();
        gw.install_dispatch_snapshot(
            &"root-1".to_string(),
            &leg_key_clear,
            serde_json::json!({}),
        );
        assert_eq!(
            gw.get_user_data(&"root-1".into()),
            serde_json::Map::new(),
            "the explicit clear must win like any other object"
        );

        // A leg without a snapshot (no carry, failed fetch) keeps the
        // nearest-object order: the root's replica is what it reports.
        gw.meta_store.insert(
            "root-1".to_string(),
            crate::rwi::proto::CallMeta {
                session_id: Some("root-1".to_string()),
                child_leg_role: Some("agent".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(
            gw.get_user_data(&"root-1".into())["main_only"],
            "m1",
            "without a snapshot the leg falls back to the root's replica"
        );
    }

    #[tokio::test]
    async fn test_split_child_leg_set_user_data_overrides_dispatch_snapshot() {
        let mut gw = RwiGateway::new();
        let _rx = setup_owned_call(&mut gw, "consult-1");
        gw.meta_store.insert(
            "consult-1".to_string(),
            crate::rwi::proto::CallMeta {
                session_id: Some("root-1".to_string()),
                child_leg_role: Some("consult".to_string()),
                ..Default::default()
            },
        );
        gw.install_dispatch_snapshot(
            &"consult-1".to_string(),
            "leg-priv-1",
            serde_json::json!({"stage": "initial"}),
        );
        assert_eq!(gw.get_user_data(&"consult-1".into())["stage"], "initial");

        // Re-installing replaces and removes the previous private key.
        gw.install_dispatch_snapshot(
            &"consult-1".to_string(),
            "leg-priv-2",
            serde_json::json!({"stage": "second"}),
        );
        assert!(!gw.user_data.contains_key("leg-priv-1"));
        assert_eq!(gw.get_user_data(&"consult-1".into())["stage"], "second");

        // Explicit write on the split child leg's own session_id must win
        // over the installed dispatch snapshot and remove the old snapshot key.
        gw.set_user_data(
            &"consult-1".to_string(),
            serde_json::json!({"stage": "updated"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
        assert_eq!(gw.get_user_data(&"consult-1".into())["stage"], "updated");
        assert!(!gw.user_data.contains_key("leg-priv-2"));
        assert!(
            gw.meta_store
                .get_sync("consult-1")
                .unwrap()
                .dispatch_data_key
                .is_none()
        );
    }

    /// A root-keyed write on a node that only hosts the adopted leg is
    /// refused, and the leg's teardown clears its private snapshot locally —
    /// the root's key entry is never this leg's business (review rows 2-3).
    #[tokio::test]
    async fn test_adopted_leg_refuses_root_writes_and_cleans_only_its_snapshot() {
        let mut gw = RwiGateway::new();
        let mut rx = setup_owned_call(&mut gw, "root-1");
        gw.meta_store.insert(
            "root-1".to_string(),
            crate::rwi::proto::CallMeta {
                session_id: Some("root-1".to_string()),
                child_leg_role: Some("agent".to_string()),
                ..Default::default()
            },
        );
        gw.apply_remote_user_data(&"root-1".to_string(), Some(serde_json::json!({"main_only": "m1"})));

        // The refused write: nothing stored, nothing replicated, no event.
        let log = StdArc::new(parking_lot::Mutex::new(Vec::new()));
        let hook_log = log.clone();
        gw.set_user_data_sync(Some(StdArc::new(move |sid: &SessionId, data| {
            hook_log.lock().push((sid.clone(), data));
        })));
        let err = gw
            .set_user_data(&"root-1".to_string(), serde_json::json!({"hacked": true}).as_object().unwrap().clone())
            .unwrap_err();
        assert!(matches!(err, SetUserDataError::AdoptedLegKey));
        assert_eq!(gw.get_user_data(&"root-1".into())["main_only"], "m1");
        assert!(log.lock().is_empty(), "the refused write must not replicate");
        assert!(rx.try_recv().is_err(), "the refused write must not announce an update");

        // A session without the child role (the root's home node) writes
        // normally through the same code path.
        gw.meta_store.insert(
            "root-1".to_string(),
            crate::rwi::proto::CallMeta {
                session_id: Some("root-1".to_string()),
                ..Default::default()
            },
        );
        gw.set_user_data(
            &"root-1".to_string(),
            serde_json::json!({"main_update": "u1"}).as_object().unwrap().clone(),
        )
        .unwrap();
        let _ = rx.recv().await.unwrap(); // consume call_userdata_updated

        // The leg's snapshot: installed, then gone with the leg — the root's
        // entry survives it.
        let leg_key = "leg-snapshot-1".to_string();
        gw.install_dispatch_snapshot(
            &"root-1".to_string(),
            &leg_key,
            serde_json::json!({"kz_GVPID": "current"}),
        );
        gw.call_finished_inner(&"root-1".to_string(), false);
        assert!(
            !gw.user_data.contains_key(&leg_key),
            "the adopted leg's teardown must clear its own snapshot"
        );
        assert_eq!(
            gw.get_user_data(&"root-1".into())["main_update"],
            "u1",
            "the root's object must survive the adopted leg's teardown"
        );
    }

    /// A leg that has no object at all and a leg whose root was explicitly
    /// cleared both read as "empty" through [`RwiGateway::get_user_data`].
    /// `resolved_user_data` keeps them apart: the dispatch carry must travel
    /// for the clear and must not for "nothing".
    #[tokio::test]
    async fn test_resolved_user_data_tells_no_object_from_an_explicit_clear() {
        let mut gw = RwiGateway::new();
        let mut rx = setup_owned_call(&mut gw, "routing-1");
        gw.meta_store.insert(
            "child-1".to_string(),
            crate::rwi::proto::CallMeta {
                session_id: Some("routing-1".to_string()),
                ..Default::default()
            },
        );

        // Nothing was written anywhere on the chain.
        assert!(gw.resolved_user_data(&"child-1".into()).is_none());
        assert!(gw.get_user_data(&"child-1".into()).is_empty());

        gw.set_user_data(&"routing-1".to_string(), serde_json::Map::new())
            .unwrap();
        let _ = rx.recv().await.unwrap(); // consume call_userdata_updated

        // The root was explicitly cleared: the leg resolves an empty object.
        assert_eq!(
            gw.resolved_user_data(&"child-1".into()),
            Some(serde_json::Map::new())
        );
    }

    /// The cluster replication hook must fire on both upsert and removal so
    /// peers track the full lifecycle.
    #[tokio::test]
    async fn test_user_data_sync_hook_fires_on_set_and_remove() {
        let mut gw = RwiGateway::new();
        let _rx = setup_owned_call(&mut gw, "sess-1");
        type Log = StdArc<parking_lot::Mutex<Vec<(String, Option<serde_json::Value>)>>>;
        let log: Log = StdArc::new(parking_lot::Mutex::new(Vec::new()));
        let log2 = log.clone();
        gw.set_user_data_sync(Some(StdArc::new(move |sid: &SessionId, data| {
            log2.lock().push((sid.clone(), data));
        })));

        let mut data = serde_json::Map::new();
        data.insert("crm_id".to_string(), serde_json::json!("C-1"));
        gw.set_user_data(&"sess-1".to_string(), data).unwrap();
        gw.call_finished(&"sess-1".to_string());

        let entries = log.lock();
        assert_eq!(entries.len(), 2, "one upsert + one removal");
        assert_eq!(entries[0].0, "sess-1");
        assert_eq!(entries[0].1.as_ref().unwrap()["crm_id"], "C-1");
        assert!(entries[1].1.is_none(), "removal must replicate as null");
    }

    #[test]
    fn remote_removal_waits_for_local_children() {
        let mut gw = RwiGateway::new();
        let data = serde_json::json!({"context_id":"context_test"});
        for child in ["child_one_test", "child_two_test"] {
            gw.meta_store.insert(
                child.into(),
                crate::rwi::proto::CallMeta {
                    session_id: Some("root_test".into()),
                    ..Default::default()
                },
            );
        }
        gw.apply_remote_user_data(&"root_test".into(), Some(data.clone()));
        gw.apply_remote_user_data(&"root_test".into(), None);
        assert_eq!(
            gw.get_user_data(&"child_one_test".into()),
            data.as_object().unwrap().clone()
        );
        gw.call_finished(&"child_one_test".into());
        assert_eq!(
            gw.get_user_data(&"child_two_test".into()),
            data.as_object().unwrap().clone()
        );
        gw.call_finished(&"child_two_test".into());
        assert!(gw.get_user_data(&"root_test".into()).is_empty());
    }

    fn user_data_object(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        value.as_object().expect("user data must be an object").clone()
    }

    /// Root + queue routing session + peer-dispatched agent leg. The root
    /// keeps the data of the first IVR entry; the routing session holds the
    /// data of the CURRENT queue access. Returns the current-access object.
    fn seed_routing_dispatch(gw: &mut RwiGateway) -> serde_json::Value {
        for (call_id, session_id, routing_session_id) in [
            ("root-1", Some("root-1"), None),
            ("queue-1", Some("root-1"), Some("queue-1")),
            ("agent-leg-1", Some("root-1"), Some("queue-1")),
        ] {
            gw.meta_store.insert(
                call_id.into(),
                crate::rwi::proto::CallMeta {
                    session_id: session_id.map(str::to_string),
                    routing_session_id: routing_session_id.map(str::to_string),
                    ..Default::default()
                },
            );
        }
        gw.set_user_data(
            &"root-1".to_string(),
            user_data_object(serde_json::json!({
                "kz_GVPID": "session-1_1700000000", "kz_connid": "conn-1"
            })),
        )
        .unwrap();
        let current_access = serde_json::json!({
            "kz_GVPID": "session-1_1700000634", "kz_connid": "conn-1"
        });
        gw.set_user_data(
            &"queue-1".to_string(),
            user_data_object(current_access.clone()),
        )
        .unwrap();
        current_access
    }

    fn agent_leg_event(call_id: &str) -> RwiEvent {
        RwiEvent::from_spec(
            &crate::rwi::CallAnswered {
                leg_id: Some("agent-leg-1".into()),
                leg_role: Some("agent".into()),
                call_id: call_id.into(),
            },
            None,
        )
    }

    /// Production shape behind the stale GVPID on agent-answer callbacks
    /// (2026-12-10): the queue routing session is not the logical root and
    /// dispatches the agent leg to a peer node. The leg's own session holds
    /// nothing, so its events resolve through the meta's
    /// `routing_session_id` and must carry exactly what the queue-side
    /// callback carries — never the root's older object.
    #[tokio::test]
    async fn dispatched_leg_reads_the_routing_session_before_the_root() {
        let mut gw = RwiGateway::new();
        let current_access = seed_routing_dispatch(&mut gw);

        let queue_side = gw
            .enrich_flat_event(RwiEvent::from_spec(
                &crate::rwi::event::QueueAgentConnected {
                    call_id: "queue-1".into(),
                    queue_id: "support".into(),
                    agent_id: "1001".into(),
                    leg_id: Some("agent-leg-1".into()),
                    leg_role: None,
                },
                None,
            ))
            .payload;
        let agent_answer = agent_leg_event("agent-leg-1");
        let agent_side = gw.enrich_flat_event(agent_answer.clone()).payload;

        assert_eq!(queue_side["user_data"], current_access);
        assert_eq!(
            queue_side["routing_session_id"], agent_side["routing_session_id"],
            "both callbacks name the same routing session"
        );
        assert_eq!(
            agent_side["user_data"], queue_side["user_data"],
            "the agent-answer callback must match the queue-side callback"
        );

        // The read path and the async-delivery snapshot resolve the same object.
        assert_eq!(
            gw.get_user_data(&"agent-leg-1".to_string()),
            user_data_object(current_access.clone())
        );
        assert_eq!(gw.snapshot_user_data(agent_answer.clone()).payload["user_data"], current_access);
    }

    /// A routing session that holds no data of its own (never written, or a
    /// peer-homed session whose replica has not landed) is not a dead end:
    /// the leg still inherits the root's context exactly as before.
    #[tokio::test]
    async fn routing_session_without_data_keeps_the_root_fallback() {
        let mut gw = RwiGateway::new();
        for (call_id, routing_session_id) in [("root-1", None), ("agent-leg-1", Some("queue-1"))] {
            gw.meta_store.insert(
                call_id.into(),
                crate::rwi::proto::CallMeta {
                    session_id: Some("root-1".into()),
                    routing_session_id: routing_session_id.map(str::to_string),
                    ..Default::default()
                },
            );
        }
        gw.set_user_data(
            &"root-1".to_string(),
            user_data_object(serde_json::json!({"context_id": "root-value"})),
        )
        .unwrap();

        assert_eq!(
            gw.enrich_flat_event(agent_leg_event("agent-leg-1")).payload["user_data"]["context_id"],
            "root-value"
        );
        assert_eq!(
            gw.get_user_data(&"agent-leg-1".to_string())["context_id"],
            "root-value"
        );
    }

    /// An object stored on the leg's own session is authoritative for that
    /// leg (the CC addon materializes recording identities there): it still
    /// replaces every inherited layer as a whole, an empty object included.
    /// The layers are alternatives, never merged key by key.
    #[tokio::test]
    async fn leg_own_object_replaces_routing_and_root_including_empty() {
        let mut gw = RwiGateway::new();
        seed_routing_dispatch(&mut gw);
        gw.set_user_data(
            &"agent-leg-1".to_string(),
            user_data_object(serde_json::json!({"kz_uuid": "rec-1"})),
        )
        .unwrap();

        let own = serde_json::json!({"kz_uuid": "rec-1"});
        assert_eq!(gw.get_user_data(&"agent-leg-1".to_string()), user_data_object(own.clone()));
        assert_eq!(gw.enrich_flat_event(agent_leg_event("agent-leg-1")).payload["user_data"], own);

        gw.set_user_data(&"agent-leg-1".to_string(), serde_json::Map::new())
            .unwrap();
        assert!(gw.get_user_data(&"agent-leg-1".to_string()).is_empty());
        assert_eq!(
            gw.enrich_flat_event(agent_leg_event("agent-leg-1")).payload["user_data"],
            serde_json::json!({})
        );
    }

    /// The routing session usually ends before the agent leg it dispatched
    /// (the caller hangs up on the queue node first and the removal
    /// replicates to the agent node). Its data must stay until the leg has
    /// emitted its terminal events, exactly like a root's data waits for its
    /// children.
    #[test]
    fn routing_session_removal_waits_for_the_dispatched_leg() {
        let mut gw = RwiGateway::new();
        gw.meta_store.insert(
            "agent-leg-1".into(),
            crate::rwi::proto::CallMeta {
                session_id: Some("root-1".into()),
                routing_session_id: Some("queue-1".into()),
                ..Default::default()
            },
        );
        let current_access = serde_json::json!({"kz_GVPID": "session-1_1700000634"});
        gw.apply_remote_user_data(&"queue-1".into(), Some(current_access.clone()));
        gw.apply_remote_user_data(&"queue-1".into(), None);

        assert_eq!(
            gw.enrich_flat_event(agent_leg_event("agent-leg-1")).payload["user_data"],
            current_access
        );
        assert_eq!(
            gw.get_user_data(&"agent-leg-1".to_string()),
            user_data_object(current_access)
        );

        gw.call_finished(&"agent-leg-1".into());
        assert!(
            gw.get_user_data(&"queue-1".to_string()).is_empty(),
            "the last consumer releases the deferred removal"
        );
    }

    #[tokio::test]
    async fn test_apply_remote_user_data_enriches_subsequent_events() {
        let mut gw = RwiGateway::new();
        let mut rx = setup_owned_call(&mut gw, "sess-1");

        gw.apply_remote_user_data(
            &"sess-1".to_string(),
            Some(serde_json::json!({ "crm_id": "C-9" })),
        );
        gw.send_to_owner(&crate::rwi::CallAnswered {
            leg_id: None,
            call_id: "sess-1".into(),
            leg_role: None,
            });
        let event = rx.recv().await.unwrap();
        assert_eq!(event["user_data"]["crm_id"], "C-9");

        gw.apply_remote_user_data(&"sess-1".to_string(), None);
        gw.send_to_owner(&crate::rwi::CallAnswered {
            leg_id: None,
            call_id: "sess-1".into(),
            leg_role: None,
            });
        let event = rx.recv().await.unwrap();
        assert_eq!(event["user_data"]["crm_id"], "C-9");
        gw.call_finished(&"sess-1".to_string());
        assert!(gw.get_user_data(&"sess-1".to_string()).is_empty());
    }

    /// Replayed (resumed) events are stored raw, so they must be re-enriched
    /// against the live stores; otherwise a replay loses `user_data` set after
    /// the event was cached.
    #[tokio::test]
    async fn test_resume_reenriches_user_data() {
        let mut gw = RwiGateway::new();
        let mut rx = setup_owned_call(&mut gw, "sess-1");

        // Event cached BEFORE user data exists.
        gw.send_to_owner(&crate::rwi::CallRinging {
            leg_id: None,
            call_id: "sess-1".into(),
            early_media: false,
                agent_id: None,
                agent_name: None,
            leg_role: None,
            });
        let _ = rx.recv().await.unwrap();

        // User data set afterwards.
        let mut data = serde_json::Map::new();
        data.insert("crm_id".to_string(), serde_json::json!("C-1"));
        gw.set_user_data(&"sess-1".to_string(), data).unwrap();
        let _ = rx.recv().await.unwrap();

        let replayed = gw.resume_call(&"sess-1".to_string());
        let ringing = replayed
            .iter()
            .find(|e| e.event.event_type == "call_ringing")
            .expect("cached call_ringing must be replayed");
        assert_eq!(ringing.event.payload["user_data"]["crm_id"], "C-1");
    }

    #[tokio::test]
    async fn test_call_finished_cleans_user_data() {
        let mut gw = RwiGateway::new();
        let _rx = setup_owned_call(&mut gw, "sess-1");

        let mut data = serde_json::Map::new();
        data.insert("k".to_string(), serde_json::json!("v"));
        gw.set_user_data(&"sess-1".to_string(), data).unwrap();
        assert!(gw.get_user_data(&"sess-1".to_string()).contains_key("k"));

        gw.call_finished(&"sess-1".to_string());
        assert!(gw.get_user_data(&"sess-1".to_string()).is_empty());
    }

    /// The session teardown holds a CLONE of the same guard instance that
    /// moved into the CDR record (`report_with_rwi_guard`). If the record
    /// drops early — the call-record channel is bounded, so on `Full`/`Closed`
    /// it drops synchronously — the cleanup must NOT run while the session is
    /// still emitting its final events: `user_data` and CallMeta have to stay
    /// alive until the LAST guard handle drops.
    #[tokio::test]
    async fn test_session_held_guard_survives_record_drop() {
        let gateway = StdArc::new(RwLock::new(RwiGateway::new()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        {
            let mut gw = gateway.write();
            let sid = gw.create_session(create_identity()).read().id.clone();
            gw.set_session_event_sender(&sid, tx);
            gw.claim_call_ownership(&sid, "c1".into(), OwnershipMode::Control)
                .unwrap();
            gw.meta_store.insert(
                "c1".into(),
                crate::rwi::proto::CallMeta {
                    caller: Some("sip:caller@example.com".into()),
                    ..Default::default()
                },
            );
            let mut data = serde_json::Map::new();
            data.insert("crm_id".to_string(), serde_json::json!("C-1"));
            gw.set_user_data(&"c1".to_string(), data).unwrap();
        }

        // One guard instance, two handles: record-side + session-side.
        let record_guard = RwiCallRecordGuard::new(&gateway, "c1".into());
        let session_guard = record_guard.clone();

        // The record drops early (channel full/closed simulation).
        drop(record_guard);

        // State must still be alive: events stay enriched with user_data and
        // context. (Drain the `call_userdata_updated` emitted during setup
        // first.)
        let setup_evt = rx.recv().await.expect("setup event");
        assert_eq!(setup_evt["event_type"], "call_userdata_updated");
        gateway.read().send_to_owner(&crate::rwi::CallAnswered {
            leg_id: None,
            call_id: "c1".into(),
            leg_role: None,
            });
        let event = rx.recv().await.expect("final event must still flow");
        assert_eq!(event["event_type"], "call_answered");
        assert_eq!(
            event["user_data"]["crm_id"],
            "C-1",
            "user_data must survive the record-side guard drop"
        );
        assert_eq!(event["caller"], "sip:caller@example.com", "meta must survive");

        // The session finishes emitting and drops its handle → cleanup.
        drop(session_guard);
        let gateway = gateway.read();
        assert!(!gateway.call_ownership.contains_key("c1"));
        assert!(gateway.meta_store.get_sync("c1").is_none());
        assert!(gateway.get_user_data(&"c1".to_string()).is_empty());
    }

    #[tokio::test]
    async fn test_call_record_guard_defers_cleanup_until_drop() {
        let gateway = StdArc::new(RwLock::new(RwiGateway::new()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sid = {
            let mut gateway = gateway.write();
            let sid = gateway.create_session(create_identity()).read().id.clone();
            gateway.set_session_event_sender(&sid, tx);
            gateway
                .claim_call_ownership(&sid, "c1".into(), OwnershipMode::Control)
                .unwrap();
            gateway.meta_store.insert(
                "c1".into(),
                crate::rwi::proto::CallMeta {
                    caller: Some("sip:caller@example.com".into()),
                    ..Default::default()
                },
            );
            sid
        };
        let guard = RwiCallRecordGuard::new(&gateway, "c1".into());

        gateway.read().send_to_owner(&crate::rwi::RecordEnd {
            call_id: "c1".into(),
            url: Some("sipflow://c1".into()),
            duration_secs: 12,
            file_size: 1024,
        });

        let event = rx.recv().await.expect("final event must reach RWI session");
        assert_eq!(event["event_type"], "record_end");
        assert_eq!(event["caller"], "sip:caller@example.com");

        {
            let gateway = gateway.read();
            assert!(gateway.call_ownership.contains_key("c1"));
            assert!(gateway.sessions[&sid].read().owns_call("c1"));
            assert!(gateway.meta_store.get_sync("c1").is_some());
        }

        drop(guard);

        // Cleanup is synchronous on drop (pure in-memory, no runtime deferral).
        let gateway = gateway.read();
        assert!(!gateway.call_ownership.contains_key("c1"));
        assert!(!gateway.sessions[&sid].read().owns_call("c1"));
        assert!(gateway.meta_store.get_sync("c1").is_none());
    }

    /// `send_to_owner` must enrich the event payload with `agent_id` /
    /// Verify send_to_owner delivers a RecordEnd event to the webhook
    /// with the payload fields intact.
    #[tokio::test]
    async fn test_send_to_owner_delivers_record_end_to_webhook() {
        let mut gw = RwiGateway::new();
        let (tx, mut rx) = broadcast::channel::<EventCacheEntry>(16);
        gw.set_webhook_tx(tx);

        gw.send_to_owner(&crate::rwi::RecordEnd {
            call_id: "call-1".to_string(),
            url: Some("https://example.com/rec.wav".to_string()),
            duration_secs: 12,
            file_size: 1024,
        });

        let entry = rx.recv().await.expect("webhook must receive record_end");
        assert_eq!(entry.event.event_type, "record_end");
        assert_eq!(
            entry.event.payload["url"].as_str(),
            Some("https://example.com/rec.wav")
        );
        assert_eq!(entry.event.payload["duration_secs"].as_u64(), Some(12));
    }

    /// When no agent context exists for a call, enrichment must leave the
    /// payload untouched (no spurious null agent fields).
    #[tokio::test]
    async fn test_send_to_owner_no_enrichment_without_meta() {
        let mut gw = RwiGateway::new();
        let (tx, mut rx) = broadcast::channel::<EventCacheEntry>(16);
        gw.set_webhook_tx(tx);

        gw.send_to_owner(&crate::rwi::RecordEnd {
            call_id: "call-unknown".to_string(),
            url: None,
            duration_secs: 0,
            file_size: 0,
        });

        let entry = rx.recv().await.unwrap();
        assert_eq!(entry.event.event_type, "record_end");
        assert!(
            entry.event.payload.get("agent_id").is_none(),
            "no agent fields when meta absent, got: {}",
            entry.event.payload
        );
    }

    /// `broadcast_event` must enrich call-scoped broadcasts with flat context
    /// (caller/callee/names/direction) from the CallMetaStore — same as
    /// call_owner events — so cc_*/queue_*/skill_group_* carry primary call info.
    #[tokio::test]
    async fn test_broadcast_event_enriches_with_meta() {
        let mut gw = RwiGateway::new();
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);

        gw.meta_store.insert(
            "c1".to_string(),
            crate::rwi::CallMeta {
                caller: Some("sip:alice@localhost".to_string()),
                callee: Some("sip:4000@localhost".to_string()),
                caller_name: Some("alice".to_string()),
                callee_name: Some("4000".to_string()),
                direction: Some("inbound".to_string()),
                ..Default::default()
            },
        );

        gw.broadcast_event(&crate::rwi::event::RwiEvent::from_spec(
            &crate::rwi::CallAnswered {
                leg_id: None,
                call_id: "c1".into(),
                leg_role: None,
},
            None,
        ));

        let v = rx.recv().await.unwrap();
        assert_eq!(v["caller"].as_str(), Some("sip:alice@localhost"));
        assert_eq!(v["callee"].as_str(), Some("sip:4000@localhost"));
        assert_eq!(v["caller_name"].as_str(), Some("alice"));
        assert_eq!(v["callee_name"].as_str(), Some("4000"));
        assert_eq!(v["direction"].as_str(), Some("inbound"));
    }

    /// Broadcast without a matching meta entry must leave the payload untouched.
    #[tokio::test]
    async fn test_broadcast_event_no_meta_untouched() {
        let mut gw = RwiGateway::new();
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);

        gw.broadcast_event(&crate::rwi::event::RwiEvent::from_spec(
            &crate::rwi::CallAnswered {
                leg_id: None,
                call_id: "call-unknown".into(),
                leg_role: None,
},
            None,
        ));

        let v = rx.recv().await.unwrap();
        assert!(v.get("caller").is_none(), "no caller injected without meta");
        assert!(v.get("callee").is_none(), "no callee injected without meta");
    }

    /// Call-scoped broadcasts must carry the `root` block (root call identity)
    /// when the CallMetaStore has it.
    #[tokio::test]
    async fn test_broadcast_event_enriches_with_root() {
        let mut gw = RwiGateway::new();
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);

        gw.meta_store.insert(
            "c1".to_string(),
            crate::rwi::CallMeta {
                caller: Some("sip:alice@localhost".to_string()),
                callee: Some("sip:4000@localhost".to_string()),
                root: Some(crate::rwi::RootCallInfo {
                    routing_session_id: None,
                    caller: Some("sip:alice@localhost".to_string()),
                    caller_name: Some("alice".to_string()),
                    callee: Some("sip:4000@localhost".to_string()),
                    callee_name: Some("4000".to_string()),
                    call_id: Some("c1".to_string()),
                    start_time: Some("2026-01-01T00:00:00Z".to_string()),
                }),
                ..Default::default()
            },
        );

        gw.broadcast_event(&crate::rwi::event::RwiEvent::from_spec(
            &crate::rwi::CallAnswered {
                leg_id: None,
                call_id: "c1".into(),
                leg_role: None,
},
            None,
        ));

        let v = rx.recv().await.unwrap();
        assert_eq!(v["root"]["call_id"].as_str(), Some("c1"));
        assert_eq!(v["root"]["caller"].as_str(), Some("sip:alice@localhost"));
        assert_eq!(v["root"]["callee_name"].as_str(), Some("4000"));
        assert_eq!(
            v["root"]["start_time"].as_str(),
            Some("2026-01-01T00:00:00Z")
        );
    }

    /// Call-scoped events must carry enrichment `session_id` from CallMetaStore
    /// so webhook consumers can correlate legs without the retired `root_call_id`.
    #[tokio::test]
    async fn test_broadcast_event_enriches_with_session_id() {
        let mut gw = RwiGateway::new();
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);

        gw.meta_store.insert(
            "leg-child".to_string(),
            crate::rwi::CallMeta {
                session_id: Some("root-call-42".to_string()),
                caller: Some("sip:alice@localhost".to_string()),
                callee: Some("sip:agent@localhost".to_string()),
                ..Default::default()
            },
        );

        gw.broadcast_event(&crate::rwi::event::RwiEvent::from_spec(
            &crate::rwi::CallAnswered {
                leg_id: None,
                call_id: "leg-child".into(),
                leg_role: None,
},
            None,
        ));

        let v = rx.recv().await.unwrap();
        assert_eq!(v["call_id"].as_str(), Some("leg-child"));
        assert_eq!(
            v["session_id"].as_str(),
            Some("root-call-42"),
            "session_id must be enriched from CallMeta for webhook correlation"
        );
    }

    /// When the event already carries its own `caller` field (e.g. call_ringing
    /// or call_created), enrichment must not overwrite it with the context value.
    #[tokio::test]
    async fn test_broadcast_event_preserves_explicit_caller() {
        let mut gw = RwiGateway::new();
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);

        gw.meta_store.insert(
            "c1".to_string(),
            crate::rwi::CallMeta {
                caller: Some("sip:ctx-caller@localhost".to_string()),
                callee: Some("sip:ctx-callee@localhost".to_string()),
                ..Default::default()
            },
        );

        gw.broadcast_event(&crate::rwi::event::RwiEvent::from_spec(
            &crate::rwi::CallCreated {
                leg_id: None,
                leg_role: None,
                call_id: "c1".into(),
                context: "default".into(),
                caller: "sip:explicit-caller@localhost".into(),
                callee: "sip:explicit-callee@localhost".into(),
                trunk: None,
                sip_headers: Default::default(),
                caller_name: None,
                callee_name: None,
                called_phone: None,
                app_id: None,
                routing_target: None,
                uuid: None,
                routing_path: None,
            },
            None,
        ));

        let v = rx.recv().await.unwrap();
        assert_eq!(
            v["caller"].as_str(),
            Some("sip:explicit-caller@localhost"),
            "event's own caller must win over context"
        );
        assert_eq!(
            v["callee"].as_str(),
            Some("sip:explicit-callee@localhost"),
            "event's own callee must win over context"
        );
    }

    /// When `node_ip` is configured, every dispatched event must carry it —
    /// including broadcast events with no call context.
    #[tokio::test]
    async fn test_node_ip_injected_into_broadcast_event() {
        let mut gw = RwiGateway::new();
        gw.set_node_ip(Some("10.0.0.1".to_string()));
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);

        gw.broadcast_event(&crate::rwi::event::RwiEvent::from_spec(
            &crate::rwi::CallAnswered {
                leg_id: None,
                call_id: "c1".into(),
                leg_role: None,
},
            None,
        ));

        let v = rx.recv().await.unwrap();
        assert_eq!(v["node_ip"].as_str(), Some("10.0.0.1"));
    }

    /// `node_ip` must also be injected for call-scoped owner events (no meta).
    #[tokio::test]
    async fn test_node_ip_injected_into_owner_event() {
        let mut gw = RwiGateway::new();
        gw.set_node_ip(Some("10.0.0.2".to_string()));
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);
        gw.claim_call_ownership(&sid, "c1".into(), OwnershipMode::Control)
            .unwrap();

        gw.send_to_owner(&crate::rwi::CallRinging {
            leg_id: None,
            call_id: "c1".into(),
            early_media: false,
                agent_id: None,
                agent_name: None,
            leg_role: None,
            });

        let v = rx.recv().await.unwrap();
        assert_eq!(v["node_ip"].as_str(), Some("10.0.0.2"));
    }

    /// No `node_ip` configured → no injection (single-node mode).
    #[tokio::test]
    async fn test_node_ip_absent_when_not_configured() {
        let mut gw = RwiGateway::new();
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);

        gw.broadcast_event(&crate::rwi::event::RwiEvent::from_spec(
            &crate::rwi::CallAnswered {
                leg_id: None,
                call_id: "c1".into(),
                leg_role: None,
},
            None,
        ));

        let v = rx.recv().await.unwrap();
        assert!(v.get("node_ip").is_none());
    }

    /// An event that already carries `node_ip` must not be overwritten.
    #[tokio::test]
    async fn test_node_ip_not_overwritten() {
        let mut gw = RwiGateway::new();
        gw.set_node_ip(Some("10.0.0.1".to_string()));
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);

        let mut payload = serde_json::json!({
            "event_type": "call_ringing",
            "call_id": "c1",
            "agent_id": "agent-1",
            "node_ip": "192.168.1.9",
        });
        payload["event_type"] = "call_ringing".into();
        gw.broadcast_event(&crate::rwi::event::RwiEvent {
            event_type: "call_ringing",
            kind: EventKind::LIFECYCLE,
            meta: Default::default(),
            call_id: Some("c1".into()),
            payload,
        });

        let v = rx.recv().await.unwrap();
        assert_eq!(
            v["node_ip"].as_str(),
            Some("192.168.1.9"),
            "event's own node_ip must win"
        );
    }

    /// With a `client_ip_lookup` configured, events carrying `agent_id` get a
    /// `client_ip` stamped from the lookup.
    #[tokio::test]
    async fn test_client_ip_injected_for_agent_events() {
        let mut gw = RwiGateway::new();
        gw.set_client_ip_lookup(Some(std::sync::Arc::new(|agent_id: &str| {
            if agent_id == "agent-1" {
                Some("192.168.1.100".to_string())
            } else {
                None
            }
        })));
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);

        // Dynamically-built addon events carry no typed struct — they
        // declare dispatch/enrichment-relevant fields on `meta` instead.
        gw.broadcast_event(&crate::rwi::event::RwiEvent {
            event_type: "agent_state_changed",
            kind: EventKind::default(),
            meta: crate::rwi::event::EventMeta {
                agent_id: Some("agent-1".into()),
                ..Default::default()
            },
            call_id: None,
            payload: serde_json::json!({
                "event_type": "agent_state_changed",
                "agent_id": "agent-1",
                "from_status": "offline",
                "to_status": "idle",
            }),
        });

        let v = rx.recv().await.unwrap();
        assert_eq!(v["client_ip"].as_str(), Some("192.168.1.100"));
        assert_eq!(v["agent_id"].as_str(), Some("agent-1"));
    }

    /// Events without an `agent_id` must not get a `client_ip`, and unknown
    /// agents (lookup returns None) must leave the payload untouched.
    #[tokio::test]
    async fn test_client_ip_absent_for_unknown_agent() {
        let mut gw = RwiGateway::new();
        gw.set_client_ip_lookup(Some(std::sync::Arc::new(|_| None)));
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);

        gw.broadcast_event(&crate::rwi::event::RwiEvent {
            event_type: "agent_state_changed",
            kind: EventKind::default(),
            meta: Default::default(),
            call_id: None,
            payload: serde_json::json!({
                "event_type": "agent_state_changed",
                "agent_id": "unknown-agent",
                "to_status": "idle",
            }),
        });

        let v = rx.recv().await.unwrap();
        assert!(
            v.get("client_ip").is_none(),
            "no client_ip injected for unknown agent"
        );
    }

    /// An event that already carries `client_ip` must not be overwritten.
    #[tokio::test]
    async fn test_client_ip_not_overwritten() {
        let mut gw = RwiGateway::new();
        gw.set_client_ip_lookup(Some(std::sync::Arc::new(|_| Some("10.9.9.9".to_string()))));
        let sid = gw.create_session(create_identity()).read().id.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);

        gw.broadcast_event(&crate::rwi::event::RwiEvent {
            event_type: "call_ringing",
            kind: EventKind::LIFECYCLE,
            meta: Default::default(),
            call_id: Some("c1".into()),
            payload: serde_json::json!({
                "event_type": "call_ringing",
                "call_id": "c1",
                "agent_id": "agent-1",
                "client_ip": "192.168.1.50",
            }),
        });

        let v = rx.recv().await.unwrap();
        assert_eq!(
            v["client_ip"].as_str(),
            Some("192.168.1.50"),
            "event's own client_ip must win"
        );
    }

    /// The committed blind release keeps the TRANSFEROR's recording identity
    /// and only the business fields the transferor's node needs — never the
    /// node-local SIP headers or user data (already replicated).
    #[test]
    fn blind_transfer_release_preserves_the_transferors_recording_identity() {
        let mut gw = RwiGateway::new();
        gw.set_recording_identity_lookup(Some(Arc::new(|call, agent, event| {
            (call == "root" && agent == "2002" && event == "call_transferred")
                .then(|| "recording-a".to_owned())
        })));
        gw.meta_store.insert("root".into(), crate::rwi::proto::CallMeta {
            session_id: Some("root".into()),
            agent_id: Some("2002".into()),
            ..Default::default()
        });
        let transfer = crate::rwi::CallTransferred {
            call_id: "root".into(),
            direction: Some("inbound".into()),
            transfer_target: Some("sip:1003@example.test".into()),
            transfer_target_type: Some("sip".into()),
            transfer_source: Some(crate::rwi::TransferSource {
                source_type: "agent".into(),
                agent_id: Some("2002".into()),
                ..Default::default()
            }),
        };
        let release = gw.blind_transfer_release(&transfer).unwrap();
        assert_eq!(release.root, "root");
        assert_eq!(release.event["recording_id"], "recording-a");
        assert_eq!(release.event["agent_id"], "2002");
        assert!(release.event.get("sip_headers").is_none());
        assert!(release.event.get("user_data").is_none());
        // No agent on the source: no release.
        let anonymous = crate::rwi::CallTransferred {
            transfer_target: None,
            transfer_target_type: None,
            transfer_source: None,
            ..transfer
        };
        assert!(gw.blind_transfer_release(&anonymous).is_none());
    }
}
