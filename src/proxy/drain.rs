//! Drain-time idle-connection registry and eviction.
//!
//! During a graceful shutdown (drain) the node lets its live calls finish
//! while nudging idle WS/WSS clients to reconnect elsewhere. Two pieces of
//! per-connection state make that safe:
//!
//! - `closes`: the cancel token of every bridged WS/WSS connection, so the
//!   eviction can disconnect exactly one connection. Entries live exactly as
//!   long as the connection — `WsChannelCleanupGuard::drop` removes them.
//! - `owners`: which connection a wire Call-ID was last seen on. WSS UAs put
//!   a random DOMAIN in Contact (RFC 7118 §5.2), so a dialog cannot be
//!   attributed to a connection by address; frame sniffing is the only
//!   reliable link. Capacity-bounded LRU: entries never depend on explicit
//!   cleanup.
//!
//! A connection is "busy" iff it owns the Call-ID of an INVITE or dialog the
//! drain itself is waiting on — the same definition as the drain predicate,
//! so eviction can never kill work the drain protects. Non-INVITE dialogs
//! (long-lived SUBSCRIBE / publication state) do not pin a connection: the
//! client re-establishes them wherever it reconnects.

use crate::call::Location;
use dashmap::DashMap;
use rsipstack::dialog::invite_dialog::InviteDialog;
use rsipstack::{sip::HostWithPort, transport::channel::ChannelConnection};
use std::time::{Duration, Instant};
use lru::LruCache;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// Wire Call-IDs tracked per connection. Bounded so the table cannot grow
/// with every Call-ID ever seen (a long-lived agent connection serves
/// hundreds of calls); live calls keep their entries hot on every frame.
///
/// Only INVITE-dialog frames enter the table (`ws::note_call_owner`): a
/// call that carries media without signaling sends no frame to refresh its
/// entry, so REGISTER/OPTIONS/presence churn from other connections must
/// not be allowed to push it out.
pub(crate) const OWNERS_CAPACITY: usize = 1 << 16;

/// Paced eviction knobs: at most this many connections per round, spread
/// with a small jitter, so a mass re-homing does not thundering-herd the
/// surviving nodes with simultaneous TLS handshakes + REGISTERs.
pub const EVICT_BATCH_CAP: usize = 20;
const EVICT_JITTER_MS: u64 = 50;

/// Per-disconnect gap inside an eviction round.
pub fn evict_gap_ms() -> u64 {
    EVICT_JITTER_MS + rand::random::<u64>() % 150
}

struct Registration {
    username: String,
    realm: Option<String>,
    binding: String,
    modified: Instant,
    expires: Instant,
    identity: String,
}

struct LiveConnection {
    close: Option<CancellationToken>,
    channel: Option<ChannelConnection>,
    registration: Option<Registration>,
}

pub struct DrainConns {
    closes: DashMap<u64, LiveConnection>,
    channels: DashMap<HostWithPort, u64>,
    by_user: DashMap<String, HashSet<u64>>,
    owners: Mutex<LruCache<String, u64>>,
    pending: parking_lot::Mutex<HashMap<Arc<str>, usize>>,
    next_id: AtomicU64,
}

/// Keep an admitted INVITE visible even before a dialog exists.
pub(crate) struct PendingInvite {
    registry: Arc<DrainConns>,
    call_id: Arc<str>,
}

impl Drop for PendingInvite {
    fn drop(&mut self) {
        let mut pending = self.registry.pending.lock();
        if let Some(count) = pending.get_mut(&self.call_id) {
            *count -= 1;
            if *count == 0 {
                pending.remove(&self.call_id);
            }
        }
    }
}

impl Default for DrainConns {
    fn default() -> Self {
        Self::new()
    }
}

impl DrainConns {
    pub fn new() -> Self {
        Self {
            closes: DashMap::new(),
            channels: DashMap::new(),
            by_user: DashMap::new(),
            owners: Mutex::new(LruCache::new(
                NonZeroUsize::new(OWNERS_CAPACITY).expect("non-zero capacity"),
            )),
            pending: Default::default(),
            next_id: AtomicU64::new(1),
        }
    }

    /// Register before checking drain admission. Concurrent transactions
    /// with the same Call-ID must not release each other's protection.
    pub(crate) fn track_invite(self: &Arc<Self>, call_id: &str) -> PendingInvite {
        let call_id = Arc::<str>::from(call_id);
        *self.pending.lock().entry(call_id.clone()).or_default() += 1;
        PendingInvite {
            registry: self.clone(),
            call_id,
        }
    }

    pub(crate) fn visit_live_invites(
        &self,
        layer: &rsipstack::dialog::dialog_layer::DialogLayer,
        mut visit: impl FnMut(String, Option<InviteDialog>),
    ) {
        // Snapshot pending work first so the handoff to a dialog cannot
        // disappear between reads. Count each established dialog as before.
        let mut pending: HashSet<_> = self
            .pending
            .lock()
            .keys()
            .map(|id| id.to_string())
            .collect();
        for (id, dialog) in invite_dialogs(layer) {
            pending.remove(&id);
            visit(id, Some(dialog));
        }
        for id in pending {
            visit(id, None);
        }
    }

    /// Register a live client connection for drain-time eviction. Returns
    /// the connection id used by every other method.
    pub fn register(&self, token: CancellationToken) -> u64 {
        self.register_channel(token, None)
    }

    pub(crate) fn register_channel(
        &self,
        token: CancellationToken,
        channel: Option<&ChannelConnection>,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.closes.insert(
            id,
            LiveConnection {
                close: Some(token),
                channel: channel.cloned(),
                registration: None,
            },
        );
        if let Some(channel) = channel {
            self.channels.insert(channel.get_addr().addr.clone(), id);
        }
        id
    }

    /// Drop the close entry when the connection is gone. Identity-keyed:
    /// a recycled peer address (NAT port reuse) cannot make one
    /// connection's cleanup touch another's entry.
    pub fn unregister(&self, conn_id: u64) {
        if let Some((_, entry)) = self.closes.remove(&conn_id)
            && let Some(channel) = entry.channel
        {
            if let Some(lease) = entry.registration {
                self.unindex(&lease.username, conn_id);
            }
            self.channels
                .remove_if(&channel.get_addr().addr, |_, id| *id == conn_id);
        }
    }

    /// Called only after locator commit, under the existing registration event lock.
    pub(crate) fn note_registration(&self, channel: &ChannelConnection, location: &Location) {
        let Some(id) = self.channels.get(&channel.get_addr().addr).map(|v| *v) else {
            return;
        };
        let Some(mut entry) = self.closes.get_mut(&id) else {
            return;
        };
        // Clones share the address field in ChannelInner. An equal socket address
        // alone does not identify the channel when a peer port has been reused.
        if !entry
            .channel
            .as_ref()
            .is_some_and(|current| std::ptr::eq(current.get_addr(), channel.get_addr()))
        {
            return;
        }
        let Some(username) = &location.registered_username else {
            return;
        };
        let binding = location.binding_key();
        let same = entry.registration.as_ref().is_some_and(|r| {
            r.username == *username && r.realm == location.registered_realm && r.binding == binding
        });
        if location.expires == 0 {
            drop(entry);
            self.forget_matching(username, |lease| {
                lease.realm == location.registered_realm && lease.binding == binding
            });
            return;
        }
        let Some(modified) = location.last_modified else {
            return;
        };
        let expires = modified + Duration::from_secs(location.expires.into());
        if same
            && let Some(lease) = &mut entry.registration
            && lease.expires > modified
        {
            lease.modified = modified;
            lease.expires = expires;
            return;
        }
        if let Some(old) = entry.registration.take() {
            self.unindex(&old.username, id);
        }
        // Registration commits are serialized by the locator event lock.
        // Release the connection shard before checking sibling sockets.
        drop(entry);
        self.forget_matching(username, |lease| {
            lease.realm == location.registered_realm && lease.binding == binding
        });
        let Some(mut entry) = self.closes.get_mut(&id) else {
            return;
        };
        self.by_user.entry(username.clone()).or_default().insert(id);
        entry.registration = Some(Registration {
            username: username.clone(),
            realm: location.registered_realm.clone(),
            binding,
            modified,
            expires,
            identity: String::new(),
        });
    }

    fn unindex(&self, username: &str, id: u64) {
        self.by_user.remove_if_mut(username, |_, ids| {
            ids.remove(&id);
            ids.is_empty()
        });
    }

    // Never hold the user index while acquiring a connection shard.
    fn forget_matching(&self, username: &str, matches: impl Fn(&Registration) -> bool) {
        let Some(ids) = self.by_user.get(username).map(|ids| ids.clone()) else {
            return;
        };
        for id in ids {
            if let Some(mut entry) = self.closes.get_mut(&id)
                && entry
                    .registration
                    .as_ref()
                    .is_some_and(|r| r.username == username && matches(r))
            {
                entry.registration = None;
                self.unindex(username, id);
            }
        }
    }

    pub(crate) fn forget_registrations(&self, username: &str, realm: Option<&str>) {
        self.forget_matching(username, |r| r.realm.as_deref() == realm);
    }

    pub(crate) fn forget_location(&self, location: &Location) {
        let (Some(addr), Some(username)) = (&location.destination, &location.registered_username)
        else {
            return;
        };
        let binding = location.binding_key();
        let Some(id) = self.channels.get(&addr.addr).map(|v| *v) else {
            return;
        };
        if let Some(mut entry) = self.closes.get_mut(&id)
            && entry
                .registration
                .as_ref()
                .is_some_and(|r| r.username == *username && r.binding == binding)
        {
            entry.registration = None;
            self.unindex(username, id);
        }
    }

    /// The addon has already resolved the authenticated user's identity.
    /// Ignore a delayed event for a previous lease or a replacement socket.
    pub(crate) fn identify_registration(&self, location: &Location, identity: &str) {
        let Some(addr) = &location.destination else {
            return;
        };
        let Some(id) = self.channels.get(&addr.addr).map(|v| *v) else {
            return;
        };
        if let Some(mut entry) = self.closes.get_mut(&id)
            && let Some(lease) = &mut entry.registration
            && Some(lease.modified) == location.last_modified
            && Some(&lease.username) == location.registered_username.as_ref()
            && lease.realm == location.registered_realm
            && lease.binding == location.binding_key()
        {
            lease.identity = identity.to_owned();
        }
    }

    pub(crate) fn connection_details(&self, limit: usize) -> (usize, Vec<String>) {
        let now = Instant::now();
        let mut items = Vec::new();
        let mut total = 0;
        for entry in self.closes.iter() {
            total += 1;
            if items.len() < limit {
                items.push(
                    entry
                        .registration
                        .as_ref()
                        .filter(|r| r.expires > now)
                        .map(|r| r.identity.clone())
                        .unwrap_or_default(),
                );
            }
        }
        (total, items)
    }

    /// Record that `call_id` (wire format, exactly as seen in the SIP
    /// frame) travels on this connection. Called for every parsed frame in
    /// BOTH directions: inbound frames attribute the client's own calls,
    /// outbound frames (a dispatch INVITE to a WSS agent) must attribute
    /// BEFORE the frame is written, or the ringing leg's connection still
    /// looks idle to the eviction.
    pub fn note_call(&self, call_id: &str, conn_id: u64) {
        if let Ok(mut owners) = self.owners.lock() {
            owners.put(call_id.to_string(), conn_id);
        }
    }

    /// Number of live client connections tracked for eviction.
    pub fn tracked_conns(&self) -> usize {
        self.closes.iter().filter(|e| e.close.is_some()).count()
    }

    /// Cancel only consumes the eviction handle. The WS cleanup guard
    /// removes the connection once the handler actually exits.
    pub(crate) fn live_connections(&self) -> usize {
        self.closes.len()
    }

    pub(crate) fn accepted_connections(&self) -> u64 {
        self.next_id.load(Ordering::Relaxed) - 1
    }

    /// TEST-ONLY: which connection a Call-ID is currently attributed to.
    #[cfg(test)]
    pub(crate) fn owner_of(&self, call_id: &str) -> Option<u64> {
        self.owners.lock().ok()?.peek(&call_id.to_string()).copied()
    }

    /// Whether this connection owns any live (INVITE) Call-ID.
    fn owns_live(&self, conn_id: u64, live: &HashSet<String>) -> bool {
        if let Ok(owners) = self.owners.lock() {
            live.iter()
                .any(|call_id| owners.peek(call_id) == Some(&conn_id))
        } else {
            // std::sync::Mutex poisons on panic: fail closed (do not evict)
            // — missing attribution must never cause a mid-call eviction.
            true
        }
    }

    /// Snapshot the eviction candidates: tracked connections that do not
    /// own a live Call-ID, capped per round. The caller MUST re-check each
    /// candidate with [`Self::evict_one`] right before cancelling — the
    /// batch walk sleeps between slots, so this snapshot goes stale.
    pub fn evict_candidates(&self, live: &HashSet<String>, cap: usize) -> Vec<u64> {
        self.closes
            .iter()
            .filter_map(|e| e.close.as_ref().map(|_| *e.key()))
            .filter(|conn_id| !self.owns_live(*conn_id, live))
            .take(cap.max(1))
            .collect()
    }

    pub fn evict_one(&self, conn_id: u64, live: &HashSet<String>, queue_busy: bool) -> bool {
        self.evict_if_idle(conn_id, || live, || queue_busy)
    }

    /// Serialize the final dialog read and eviction with INVITE admission
    /// and the pending-to-dialog handoff. Never cancel under the locks.
    pub(crate) fn evict_if_idle<I>(
        &self,
        conn_id: u64,
        dialogs: impl FnOnce() -> I,
        queue_busy: impl FnOnce() -> bool,
    ) -> bool
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        let token = {
            let pending = self.pending.lock();
            let live = dialogs();
            if queue_busy() {
                return false;
            }
            let Some(mut entry) = self.closes.get_mut(&conn_id) else {
                return false;
            };
            let Ok(owners) = self.owners.lock() else {
                return false;
            };
            if pending
                .keys()
                .any(|id| owners.peek(id.as_ref()) == Some(&conn_id))
                || live
                    .into_iter()
                    .any(|id| owners.peek(id.as_ref()) == Some(&conn_id))
            {
                return false;
            }
            entry.close.take()
        };
        if let Some(token) = token {
            debug!(conn_id, "drain: evicting idle connection");
            token.cancel();
            true
        } else {
            false
        }
    }
}

/// Wire Call-IDs of the INVITE dialogs the drain is waiting on, read from
/// the typed dialog identities. `DialogId` Display is `{call_id}-{local}-
/// {remote}` and is ambiguous whenever the wire Call-ID itself contains
/// '-' (queue re-dial legs dial `{base}-r{n}`), which is why rsipstack
/// marks `all_dialog_ids()` legacy — the typed `.call_id` is the exact
/// value the sniffing registered.
pub fn live_invite_call_ids(
    layer: &rsipstack::dialog::dialog_layer::DialogLayer,
) -> Vec<String> {
    invite_dialogs(layer).map(|(id, _)| id).collect()
}

fn invite_dialogs(
    layer: &rsipstack::dialog::dialog_layer::DialogLayer,
) -> impl Iterator<Item = (String, InviteDialog)> {
    layer
        .dialog_ids()
        .into_iter()
        .filter_map(|id| match layer.get_dialog(&id) {
            Some(rsipstack::dialog::dialog::Dialog::Invite(dialog)) => Some((id.call_id, dialog)),
            _ => None,
        })
}

/// Hang the remaining live calls up THROUGH their sessions so every CDR
/// completes before exit — a bare force-exit orphans the in-flight call
/// (UA gets 481s) and loses its record (dev-1 2026-12-09 14:46:02).
///
/// The registry indexes dialog ownership by BARE Call-ID; a `DialogId`'s
/// Display form (`{call_id}-{local}-{remote}`) never matches those keys,
/// so lookups must go through the typed identity
/// ([`ActiveProxyCallRegistry::get_handle_by_dialog_identity`]). Sessions
/// are deduped: caller and callee legs are separate dialogs of one session
/// and must receive exactly one Hangup.
pub fn hangup_live_calls(
    layer: &rsipstack::dialog::dialog_layer::DialogLayer,
    registry: &crate::proxy::active_call_registry::ActiveProxyCallRegistry,
) -> usize {
    let mut sessions: HashSet<String> = HashSet::new();
    let mut sent = 0usize;
    for id in layer.dialog_ids() {
        if !matches!(
            layer.get_dialog(&id),
            Some(rsipstack::dialog::dialog::Dialog::Invite(_))
        ) {
            continue;
        }
        let Some(handle) = registry.get_handle_by_dialog_identity(&id) else {
            continue;
        };
        if !sessions.insert(handle.session_id().to_string()) {
            continue;
        }
        let _ = handle.send_command(crate::call::domain::CallCommand::Hangup(
            crate::call::domain::HangupCommand {
                leg_id: None,
                cascade: crate::call::domain::HangupCascade::All,
                initiator: crate::call::domain::HangupInitiator::System {
                    reason: crate::call::domain::SystemHangupReason::InternalError,
                    details: Some("drain timeout reached".into()),
                },
                reason: Some(crate::callrecord::CallRecordHangupReason::BySystem),
                code: None,
                rtp_timeout_side: None,
                trace_detail: None,
            },
        ));
        sent += 1;
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn register_and_unregister_track_the_connection() {
        let drain = DrainConns::new();
        let id = drain.register(CancellationToken::new());
        assert_eq!(drain.tracked_conns(), 1);
        drain.unregister(id);
        assert_eq!(drain.tracked_conns(), 0);
    }

    #[test]
    fn evict_one_cancels_an_idle_connection_and_forgets_it() {
        let drain = DrainConns::new();
        let token = CancellationToken::new();
        let id = drain.register(token.clone());
        assert!(drain.evict_one(id, &live(&[]), false));
        assert!(token.is_cancelled(), "eviction must cancel the handler token");
        assert_eq!(drain.tracked_conns(), 0, "entry removed before the cancel");
        // Already gone: a second attempt must not re-cancel anything.
        assert!(!drain.evict_one(id, &live(&[]), false));
    }

    #[test]
    fn evict_one_spares_a_connection_owning_a_live_call() {
        let drain = DrainConns::new();
        let token = CancellationToken::new();
        let id = drain.register(token.clone());
        // Production shape: queue re-dial legs dial `{base}-r{n}` — the
        // wire Call-ID itself contains '-'.
        drain.note_call("a859f71f1a805afa-r2", id);
        assert!(
            !drain.evict_one(id, &live(&["a859f71f1a805afa-r2"]), false),
            "a connection carrying a live dialog must never be evicted"
        );
        assert!(!token.is_cancelled());
        assert_eq!(drain.tracked_conns(), 1);
    }

    #[test]
    fn evict_one_spares_when_the_queue_has_waiters() {
        let drain = DrainConns::new();
        let token = CancellationToken::new();
        let id = drain.register(token.clone());
        assert!(!drain.evict_one(id, &live(&[]), true));
        assert!(!token.is_cancelled());
    }

    #[test]
    fn evict_candidates_pick_idle_only_and_respect_the_cap() {
        let drain = DrainConns::new();
        let busy = drain.register(CancellationToken::new());
        drain.note_call("busy-call", busy);
        let mut idle_ids = Vec::new();
        for _ in 0..5 {
            idle_ids.push(drain.register(CancellationToken::new()));
        }
        let candidates = drain.evict_candidates(&live(&["busy-call"]), 3);
        assert_eq!(candidates.len(), 3);
        assert!(!candidates.contains(&busy), "busy connection is not a candidate");
        for id in &candidates {
            assert!(idle_ids.contains(id));
        }
    }

    #[test]
    fn owners_cache_is_bounded_and_keeps_recent_entries() {
        let drain = DrainConns::new();
        let id = drain.register(CancellationToken::new());
        // Overflow the cache with old call ids, then touch a recent one.
        for seq in 0..(OWNERS_CAPACITY + 64) {
            drain.note_call(&format!("old-{seq}"), id);
        }
        drain.note_call("fresh-call", id);
        let mut owners = drain.owners.lock().unwrap();
        assert!(
            owners.len() <= OWNERS_CAPACITY,
            "cache must stay capacity-bounded"
        );
        assert!(
            owners.peek("fresh-call").is_some(),
            "recently seen Call-IDs must survive"
        );
        assert!(
            owners.peek("old-0").is_none(),
            "oldest entries are the ones evicted"
        );
    }

    /// Build a dialog layer with restored Confirmed dialogs for each given
    /// wire Call-ID (the cluster-recovery path — the production source
    /// object for "a dialog exists in the layer").
    fn restored_dialog_layer(
        call_ids: &[&str],
    ) -> std::sync::Arc<rsipstack::dialog::dialog_layer::DialogLayer> {
        use rsipstack::dialog::dialog::DialogSnapshot;
        use rsipstack::dialog::dialog_layer::DialogLayer;
        use rsipstack::dialog::DialogId;
        use rsipstack::sip::typed::{From, To};
        use rsipstack::sip::uri::Uri;
        use rsipstack::transaction::endpoint::EndpointBuilder;
        use rsipstack::transaction::key::TransactionRole;

        let endpoint = EndpointBuilder::new()
            .with_transport_layer(rsipstack::transport::TransportLayer::new(
                CancellationToken::new(),
            ))
            .build();
        let layer = std::sync::Arc::new(DialogLayer::new(endpoint.inner.clone()));
        let (state_tx, _state_rx) = layer.new_dialog_state_channel();

        for (seq, call_id) in call_ids.iter().enumerate() {
            let snapshot = DialogSnapshot {
                state: rsipstack::dialog::dialog::DialogSnapshotState::Confirmed,
                role: TransactionRole::Server,
                id: DialogId {
                    call_id: call_id.to_string(),
                    local_tag: format!("local-tag-{seq}"),
                    remote_tag: "remote-tag".to_string(),
                },
                from: From::parse("Caller <sip:caller@example.com>;tag=local-tag")
                    .expect("parse From"),
                to: To::parse("sip:agent@example.com;tag=remote-tag").expect("parse To"),
                local_cseq: 1,
                remote_cseq: 1,
                local_contact: None,
                remote_uri: Uri::try_from("sip:agent@example.com").expect("parse Uri"),
                remote_contact: None,
                route_set: Vec::new(),
                supports_100rel: false,
                session_id: None,
            };
            layer
                .restore_from_snapshot(snapshot, state_tx.clone())
                .expect("restore dialog snapshot");
        }
        layer
    }

    /// Closed-loop through the production source object: a restored dialog
    /// (the cluster-recovery path) whose wire Call-ID contains '-' must
    /// surface verbatim in the live set. A `split_once('-')`-style string
    /// derivation would yield the bare prefix here and miss the dialog.
    #[tokio::test]
    async fn live_invite_call_ids_read_the_typed_call_id() {
        let layer = restored_dialog_layer(&["a859f71f1a805afa-r2"]);

        let ids = live_invite_call_ids(&layer);
        let conns = Arc::new(DrainConns::new());
        let _pending = conns.track_invite("a859f71f1a805afa-r2");
        let mut states = Vec::new();
        conns.visit_live_invites(&layer, |_, dialog| {
            states.push(dialog.is_some_and(|d| d.state().is_confirmed()));
        });
        assert_eq!(states, [true]);
        assert!(
            ids.contains(&"a859f71f1a805afa-r2".to_string()),
            "the wire Call-ID must be read from the typed identity, got {ids:?}"
        );
    }

    /// The cap-time hangup must find the session by the dialog's bare wire
    /// Call-ID (the registry's key form — Display strings never match) and
    /// send exactly one Hangup per session even when several dialogs of the
    /// same session are live.
    #[tokio::test]
    async fn hangup_live_calls_reaches_each_session_exactly_once() {
        use crate::call::domain::CallCommand;
        use crate::call::runtime::SessionId;
        use crate::proxy::active_call_registry::{
            ActiveProxyCallEntry, ActiveProxyCallRegistry, ActiveProxyCallStatus,
        };
        use crate::proxy::proxy_call::sip_session::SipSession;

        let layer = restored_dialog_layer(&["caller-leg", "a859f71f1a805afa-r2"]);

        let registry = ActiveProxyCallRegistry::new();
        let (handle, mut cmd_rx) = SipSession::with_handle(SessionId::from("sess-1"));
        registry.upsert(
            ActiveProxyCallEntry {
                session_id: "sess-1".to_string(),
                caller: None,
                callee: None,
                direction: "inbound".to_string(),
                started_at: chrono::Utc::now(),
                answered_at: None,
                status: ActiveProxyCallStatus::Talking,
            },
            handle.clone(),
        );
        registry.register_call_id("a859f71f1a805afa-r2".to_string(), handle.clone());
        registry.register_call_id("caller-leg".to_string(), handle);

        let hung = hangup_live_calls(&layer, &registry);
        assert_eq!(hung, 1, "one session, one Hangup");

        let cmd = cmd_rx
            .try_recv()
            .expect("the session must receive the system Hangup command");
        assert!(matches!(cmd, CallCommand::Hangup(_)), "got {cmd:?}");
        assert!(
            cmd_rx.try_recv().is_err(),
            "exactly one Hangup per session even with both dialogs live"
        );
    }

    /// Last-writer-wins attribution: a stale entry pointing at a
    /// unregistered connection must not keep that (gone) connection
    /// "busy", and the live carrier of the same Call-ID must be busy.
    #[test]
    fn owns_live_follows_the_latest_attribution() {
        let drain = DrainConns::new();
        let live_conn = drain.register(CancellationToken::new());
        let gone_conn = drain.register(CancellationToken::new());
        // The gone connection saw this Call-ID before it was unregistered;
        // the live carrier re-registered it later (last writer wins).
        drain.note_call("a859f71f1a805afa-r2", gone_conn);
        drain.note_call("a859f71f1a805afa-r2", live_conn);
        drain.unregister(gone_conn);
        assert!(drain.owns_live(live_conn, &live(&["a859f71f1a805afa-r2"])));
        assert!(!drain.owns_live(gone_conn, &live(&["a859f71f1a805afa-r2"])));
    }
}
