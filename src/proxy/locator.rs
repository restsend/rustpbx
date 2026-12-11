use super::locator_db::DbLocator;
use crate::{
    call::{LOCATOR_EXPIRE_GRACE_SECS, Location},
    config::{LocatorConfig, ProxyConfig},
};
use anyhow::Result;
use async_trait::async_trait;
use dashmap::DashMap;
use parking_lot::Mutex;
use rsipstack::{
    sip::transport::Transport,
    sip::uri::ParamsExt,
    transaction::endpoint::{EndpointInner, TargetLocator, TransportEventInspector},
    transport::{SipAddr, TransportEvent},
};
use serde::Serialize;
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tracing::{debug, info, warn};

/// Why a set of bindings went offline. Distinguishes a transport-level
/// disconnect from a registration that silently expired — downstream
/// consumers (CC agent bridge, RWI events) surface this as the
/// `reason_code` on `agent_unregistered` / `agent_state_changed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocatorOfflineReason {
    /// The client's transport closed (WebSocket close frame / TCP FIN):
    /// an ungraceful-but-immediate goodbye detected at the connection layer.
    TransportClosed,
    /// The REGISTER binding expired without an explicit unregister (browser
    /// crash, network loss, laptop sleep) and was reclaimed by the expiry
    /// sweeper or an opportunistic GC.
    Expired,
}

impl LocatorOfflineReason {
    /// Canonical wire string used by cluster messages, webhooks and the
    /// `reason_code` field of RWI agent events.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TransportClosed => "offline",
            Self::Expired => "expired",
        }
    }

    /// Parse a wire string. `None`/unknown ⇒ `None`, so a message without
    /// a reason (explicit unregistration, or an older peer) stays a plain
    /// `Unregistered` instead of being misread as an offline transition.
    pub fn parse_wire(value: Option<&str>) -> Option<Self> {
        match value {
            Some("expired") => Some(Self::Expired),
            Some("offline") => Some(Self::TransportClosed),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum LocatorEvent {
    Registered(Location),
    /// An already registered identity renewed or added a live binding.
    Refreshed(Location),
    Unregistered(Location),
    /// One or more bindings disappeared without an explicit REGISTER
    /// expires=0. The reason tells transport-close apart from TTL expiry.
    Offline(Vec<Location>, LocatorOfflineReason),
}

/// Snapshot of currently online (registered, non-expired) locations.
#[derive(Clone, Debug, Default, Serialize)]
pub struct LocatorStats {
    /// Total number of online location bindings.
    pub online_locations: usize,
    /// Number of distinct online users (identifiers).
    pub online_users: usize,
    /// Online bindings broken down by transport type (e.g. "UDP", "WS", "WSS").
    pub by_transport: HashMap<String, usize>,
    /// Online bindings that support WebRTC.
    pub webrtc_locations: usize,
    /// Online bindings that do not support WebRTC.
    pub non_webrtc_locations: usize,
}

/// Current bindings pinned while an operation authorized by a registration
/// is applied. Shared stores hold their row lock for the snapshot's lifetime.
#[derive(Default)]
pub struct ActiveRegistrationSnapshot {
    pub bindings: Vec<Location>,
    pub(super) _database_lock: Option<sea_orm::DatabaseTransaction>,
    pub(super) _local_lock: Option<tokio::sync::OwnedMutexGuard<()>>,
}

pub type LocatorEventSender = tokio::sync::broadcast::Sender<LocatorEvent>;
pub type LocatorEventReceiver = tokio::sync::broadcast::Receiver<LocatorEvent>;
pub type LocatorEventLock = Arc<tokio::sync::Mutex<()>>;
pub type LocatorCreationFuture = Pin<Box<dyn Future<Output = Result<Box<dyn Locator>>> + Send>>;
pub type RealmChecker =
    Arc<dyn Fn(&str) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

/// Whether a stream binding's connection is still reachable, answered from
/// the endpoint's live connection table.
///
/// The table already tracks every live stream connection keyed by remote
/// address, with NAT port reuse modeled as several connections per address —
/// so reachability is a lookup, not a guess. The endpoint is attached after
/// it is built, so every answer can also be `None` ("not answerable"):
/// callers must fail open and keep the time-grace behavior.
#[derive(Clone, Default)]
pub struct StreamBindingLiveness {
    endpoint: Option<Arc<EndpointInner>>,
    /// Answer override — tests inject reachability without an endpoint.
    oracle: Option<Arc<dyn Fn(&SipAddr) -> Option<bool> + Send + Sync>>,
}

impl StreamBindingLiveness {
    /// Created before the endpoint exists; [`Self::attach`] fills it in once
    /// the endpoint is built. Queries before that answer `None`.
    pub fn detached() -> Self {
        Self::default()
    }

    /// Created for an already-built endpoint (e.g. the registrar, which sees
    /// `SipServerRef.endpoint`).
    pub fn attached(inner: Arc<EndpointInner>) -> Self {
        Self {
            endpoint: Some(inner),
            oracle: None,
        }
    }

    /// Answers from `oracle` instead of a real connection table — tests.
    pub fn with_oracle(oracle: Arc<dyn Fn(&SipAddr) -> Option<bool> + Send + Sync>) -> Self {
        Self {
            endpoint: None,
            oracle: Some(oracle),
        }
    }

    pub fn attach(&mut self, inner: Arc<EndpointInner>) {
        self.endpoint = Some(inner);
    }

    /// `Some(true)` = a live stream connection exists for this remote address
    /// (the binding is reachable), `Some(false)` = none (the connection behind
    /// the binding is gone), `None` = not answerable: non-stream address (UDP
    /// rides the shared listener and has no per-client connection) or the
    /// endpoint is not attached yet.
    pub fn has_live_stream_connection(&self, addr: &SipAddr) -> Option<bool> {
        if !is_stream_transport(addr.r#type) {
            return None;
        }
        if let Some(oracle) = &self.oracle {
            return oracle(addr);
        }
        let endpoint = self.endpoint.as_ref()?;
        let transport_layer = &endpoint.transport_layer;
        let listens: HashSet<SipAddr> = transport_layer.get_listen_addrs().into_iter().collect();
        // `get_addrs()` = listeners + every tracked connection address. A
        // connection address equal to a listener address would be our own
        // socket, never a peer's, so subtracting keeps the peer set.
        Some(
            transport_layer
                .get_addrs()
                .into_iter()
                .any(|a| a == *addr && !listens.contains(addr)),
        )
    }
}

/// Transport kinds that own a dedicated connection per client (as opposed to
/// UDP, where every binding rides the shared listener socket).
fn is_stream_transport(transport: Option<Transport>) -> bool {
    matches!(
        transport,
        Some(Transport::Tcp | Transport::Tls | Transport::TlsSctp | Transport::Ws | Transport::Wss)
    )
}

#[async_trait]
pub trait Locator: Send + Sync {
    async fn get_identifier(&self, user: &str, realm: Option<&str>) -> String {
        let username = user.trim().to_ascii_lowercase();
        let realm = match realm {
            Some(r) if !r.trim().is_empty() => {
                let r = r.trim();
                if self.is_local_realm(r).await {
                    Some("localhost".to_string())
                } else {
                    Some(r.to_ascii_lowercase())
                }
            }
            _ => None,
        };

        match (username.is_empty(), realm) {
            (true, _) => String::new(),
            (false, Some(realm)) => format!("{}@{}", username, realm),
            (false, None) => username,
        }
    }
    async fn is_local_realm(&self, realm: &str) -> bool {
        is_local_realm(realm)
    }
    fn set_realm_checker(&self, _checker: RealmChecker) {}
    /// Attach an optional event sender so the backend can report bindings it
    /// removes on its own (e.g. expired rows pruned during `lookup`).
    ///
    /// Backends must NOT emit events for register / unregister /
    /// `unregister_with_address` / `sweep_expired` — those are already emitted
    /// by the registrar, [`TransportInspectorLocator`] and the sweep task in
    /// `server.rs`; emitting there as well would produce duplicates.
    fn set_event_sender(&self, _sender: Option<LocatorEventSender>) {}
    /// Share the lock that serializes locator mutations with their local
    /// registration events. Backends use it only when removing bindings on
    /// their own, so all event producers observe the same ordering boundary.
    fn set_event_lock(&self, _lock: Option<LocatorEventLock>) {}
    /// Dump all live registrations as `(aor, location)` pairs. Used by the
    /// rolling handover to push the predecessor's registration table to the
    /// successor (memory-locator deployments; DB-backed locators already
    /// share rows). Default: empty (backend does not support dumping).
    async fn dump_registrations(&self) -> Vec<(String, Location)> {
        Vec::new()
    }
    async fn register(&self, username: &str, realm: Option<&str>, location: Location)
    -> Result<()>;
    /// Persist a registration and return its refresh status under the local
    /// event lock. The caller keeps the guard until the matching event is sent.
    async fn register_serialized(
        &self,
        username: &str,
        realm: Option<&str>,
        location: Location,
        event_lock: &LocatorEventLock,
    ) -> Result<(tokio::sync::OwnedMutexGuard<()>, bool)> {
        let guard = event_lock.clone().lock_owned().await;
        let refresh = location.expires > 0 && self.has_active_bindings(username, realm).await?;
        self.register(username, realm, location).await?;
        Ok((guard, refresh))
    }
    async fn has_active_bindings(&self, username: &str, realm: Option<&str>) -> Result<bool>;
    /// True when `username` still has at least one non-expired binding.
    ///
    /// Used by the CC offline watchdog as the authoritative "is this
    /// extension still registered" check. Unlike [`Self::has_active_bindings`]
    /// the match spans ALL realms and BOTH identity forms a registration can
    /// be keyed by: the authenticated username (the locator key) and the AOR
    /// user part (`registered_aor` / contact user). Erring toward `true`
    /// (a false positive merely skips a logout; a false negative would log
    /// out a live agent) is deliberate.
    ///
    /// The default covers the canonical local-realm identifier forms only;
    /// backends with wider key spaces (Memory: arbitrary realm keys,
    /// Db: SQL scan) override it.
    async fn has_active_binding_for_user(&self, username: &str) -> Result<bool> {
        if self.has_active_bindings(username, None).await? {
            return Ok(true);
        }
        self.has_active_bindings(username, Some("localhost")).await
    }
    /// Read exact active bindings without emitting expiry or registration
    /// events. Shared stores hold a row lock across the caller's authorized
    /// operation (the snapshot's lifetime); `local_lock` is the node's
    /// locator-event lock, taken for stores without row locks.
    async fn lock_active_registrations(
        &self,
        _username: &str,
        _realm: Option<&str>,
        _local_lock: &LocatorEventLock,
    ) -> Result<ActiveRegistrationSnapshot> {
        Ok(ActiveRegistrationSnapshot::default())
    }

    /// Pin registration absence for the same identities as
    /// `has_active_binding_for_user`, across all realms, until the caller
    /// commits its decision. An unsupported backend cannot prove absence.
    async fn lock_active_registrations_for_users(
        &self,
        _users: &[String],
        _local_lock: &LocatorEventLock,
    ) -> Result<ActiveRegistrationSnapshot> {
        anyhow::bail!("locator does not support locking registration absence")
    }

    async fn unregister(&self, username: &str, realm: Option<&str>) -> Result<()>;
    async fn unregister_with_address(&self, addr: &SipAddr) -> Result<Option<Vec<Location>>>;
    /// Strict removal of ONE user's bindings riding `addr` — the
    /// connection-scoped offline-PUBLISH goodbye. Unlike
    /// [`Self::unregister_with_address`] this skips the reconnect-grace
    /// window entirely (the transport close was confirmed, not suspected)
    /// and keeps sibling identities that share the same connection (a
    /// browser holding a seat and a plain user, two extensions behind one
    /// NAT address): only bindings whose identity (key prefix or AoR user
    /// part) matches `username` go.
    /// Unsupported backends return an error; the caller falls back to the
    /// offline watchdog's durable-loss reclaim.
    async fn unregister_user_with_address_now(
        &self,
        _username: &str,
        _addr: &SipAddr,
    ) -> Result<Option<Vec<Location>>> {
        anyhow::bail!("unregister_user_with_address_now not supported by this locator backend")
    }
    /// The user's currently active (non-expired) bindings under ANY realm
    /// key — the enumerated form of [`Self::has_active_binding_for_user`]
    /// (same identity matching), for callers holding only a presence identity
    /// and no REGISTER realm, so they can judge each binding's reachability.
    /// Unsupported backends return an error; callers must fail open (treat
    /// as nothing to judge).
    async fn active_bindings_for_user(&self, _username: &str) -> Result<Vec<Location>> {
        anyhow::bail!("active_bindings_for_user not supported by this locator backend")
    }
    /// Grace-free [`Self::unregister_with_address`]: remove every binding on
    /// this address regardless of how recently it was (re)registered.
    ///
    /// Callers may only use it when the transport layer confirms no live
    /// connection holds the address anymore — then freshness cannot belong to
    /// a reconnect, and the grace that protects a replacement's registration
    /// only delays the inevitable. Backends that have no notion of connection
    /// liveness fall back to the grace-protected removal.
    async fn unregister_with_address_now(&self, addr: &SipAddr) -> Result<Option<Vec<Location>>> {
        self.unregister_with_address(addr).await
    }
    /// The user's currently active (non-expired) bindings for one exact
    /// identity — the same scope [`Self::has_active_bindings`] answers for,
    /// but enumerated so callers can judge each binding's reachability.
    /// Unsupported backends return an error; callers must fail open.
    async fn active_bindings(&self, _username: &str, _realm: Option<&str>) -> Result<Vec<Location>> {
        anyhow::bail!("active_bindings not supported by this locator backend")
    }
    /// Realm-agnostic removal of every binding for a user — same identity
    /// matching as [`Self::has_active_binding_for_user`] (authenticated
    /// username, AoR user part across realms, metadata marker), because the
    /// caller knows the presence identity but not the REGISTER's auth realm.
    /// Returns the removed bindings so the caller can publish the
    /// `Unregistered` event. Unsupported backends return an error; callers
    /// must fail soft (the offline watchdog bounds the leak).
    async fn unregister_all_for_user(&self, _username: &str) -> Result<Vec<Location>> {
        anyhow::bail!("unregister_all_for_user not supported by this locator backend")
    }
    async fn lookup(&self, uri: &rsipstack::sip::Uri) -> Result<Vec<Location>>;
    /// Read persisted registration leases without expiry cleanup or presence events.
    /// Unsupported backends must remain unknown instead of reporting a cached view.
    async fn diagnostic_lookup(&self, _uri: &rsipstack::sip::Uri) -> Result<Vec<Location>> {
        anyhow::bail!("Read-only persisted registration inspection is unavailable")
    }
    async fn sweep_expired(&self) -> Result<Vec<Location>> {
        Ok(Vec::new())
    }
    /// Snapshot of currently online (registered, non-expired) locations.
    /// Defaults to all-zero stats; backends override to report real counts.
    async fn online_stats(&self) -> Result<LocatorStats> {
        Ok(LocatorStats::default())
    }
}

/// Keep removed bindings only for identities that have no active binding left.
///
/// Binding cleanup and user presence are different facts: a reconnect can add
/// a fresh Contact before an older Contact expires or its transport closes.
/// Every removal path must cross this boundary before publishing an offline or
/// unregistered event, otherwise the stale binding can overwrite the fresh
/// registration state.
pub async fn locations_without_active_bindings(
    locator: &dyn Locator,
    removed: Vec<Location>,
) -> Vec<Location> {
    let mut grouped = HashMap::<(String, Option<String>), Vec<Location>>::new();
    for location in removed {
        let Some(username) = location.registered_username.clone() else {
            warn!(binding = %location.aor, "Removed binding has no registered username");
            continue;
        };
        grouped
            .entry((username, location.registered_realm.clone()))
            .or_default()
            .push(location);
    }

    let mut offline = Vec::new();
    for ((username, realm), locations) in grouped {
        match locator
            .has_active_bindings(&username, realm.as_deref())
            .await
        {
            Ok(true) => debug!(%username, "Binding removed while user remains registered"),
            Ok(false) => offline.extend(locations),
            Err(error) => warn!(
                %username,
                error = %error,
                "Failed to verify remaining bindings after removal"
            ),
        }
    }
    offline
}

/// [`locations_without_active_bindings`] refined with connection liveness: a
/// remaining binding that belongs to this node and rides a stream transport
/// whose connection is gone no longer counts as "the user remains
/// registered".
///
/// Why: a binding whose WebSocket died inside the unregister grace window
/// (renewed 1.5s before the reset, say) lingers until its TTL lapses. During
/// that window an explicit REGISTER expires=0 for the surviving Contact
/// removed only itself, saw the dead sibling, and skipped the
/// `Unregistered` event — so the CC agent's business state (and the login
/// interval behind `agent_unregistered`) stayed open until the next login
/// (production 2026-11-26: logout swallowed, `away:999` open overnight).
///
/// Only bindings homed on THIS node are judged (`home_proxy` mismatch = the
/// peer node owns the connection and decides); UDP bindings and any
/// unanswerable liveness query fail open to the plain remaining-bindings
/// check. The final judgment stays the locator's: bindings are fetched
/// through [`Locator::active_bindings`], and a backend that cannot enumerate
/// them keeps the old behavior.
pub async fn locations_without_active_bindings_with_stream_liveness(
    locator: &dyn Locator,
    removed: Vec<Location>,
    liveness: &StreamBindingLiveness,
    self_home: Option<&SipAddr>,
) -> Vec<Location> {
    let mut grouped = HashMap::<(String, Option<String>), Vec<Location>>::new();
    for location in removed {
        let Some(username) = location.registered_username.clone() else {
            warn!(binding = %location.aor, "Removed binding has no registered username");
            continue;
        };
        grouped
            .entry((username, location.registered_realm.clone()))
            .or_default()
            .push(location);
    }

    let mut offline = Vec::new();
    for ((username, realm), locations) in grouped {
        match locator.has_active_bindings(&username, realm.as_deref()).await {
            Ok(false) => offline.extend(locations),
            Ok(true) => match locator.active_bindings(&username, realm.as_deref()).await {
                Ok(active) => {
                    let all_unreachable = active
                        .into_iter()
                        .all(|binding| !binding_counts_as_alive(&binding, liveness, self_home));
                    if all_unreachable {
                        debug!(
                            %username,
                            "all remaining bindings ride dead stream connections"
                        );
                        offline.extend(locations);
                    } else {
                        debug!(%username, "Binding removed while user remains registered");
                    }
                }
                // Backend cannot enumerate: keep the plain check's verdict.
                Err(error) => {
                    debug!(%username, error = %error, "binding enumeration unsupported");
                    debug!(%username, "Binding removed while user remains registered");
                }
            },
            Err(error) => warn!(
                %username,
                error = %error,
                "Failed to verify remaining bindings after removal"
            ),
        }
    }
    offline
}

/// Whether one remaining binding still proves the user is registered.
/// Peer-homed bindings, UDP bindings and unanswerable liveness queries all
/// count as alive (fail open); a locally-homed stream binding counts only
/// while a live connection holds its address.
pub fn binding_counts_as_alive(
    binding: &Location,
    liveness: &StreamBindingLiveness,
    self_home: Option<&SipAddr>,
) -> bool {
    if !is_stream_transport(binding.transport) {
        return true;
    }
    if let (Some(home), Some(own)) = (binding.home_proxy.as_ref(), self_home)
        && home.addr != own.addr
    {
        return true; // peer's to judge
    }
    let Some(destination) = binding.destination.as_ref() else {
        return true;
    };
    !matches!(liveness.has_live_stream_connection(destination), Some(false))
}

pub async fn sweep_offline_locations(locator: &dyn Locator) -> Result<Vec<Location>> {
    let removed = locator.sweep_expired().await?;
    Ok(locations_without_active_bindings(locator, removed).await)
}

// ───────────────────────────────────────────────────────────────────────────
// Shared helpers for Locator backends (DbLocator, RedisLocator, …)
//
// Any custom [`Locator`] implementation (e.g. a Redis-backed one) MUST honour
// the semantics encoded here so that cluster routing, WebRTC (.invalid)
// contacts, and rapid-reconnect safety work uniformly across backends.
//
// Contract for a custom Locator backend
// -------------------------------------
// `lookup`:
//   1. Try exact AoR match first (`uri.to_string()`).
//   2. If empty **and** [`is_webrtc_invalid_host`] → use
//      [`invalid_host_fallback`] to obtain the Contact user and host, then:
//        a. AoR-pattern match: query by `user@host` so that bindings whose
//           Contact AoR has the same user and `.invalid` host are found even
//           when params differ (e.g. `;ob` in INVITE but not in REGISTER) or
//           when the Contact user part differs from the authenticated username.
//        b. Username match (fallback): query by the Contact user part against
//           the username column / key.
//   3. Filter out expired bindings via [`is_location_expired`].
//   4. Sort surviving results with [`sort_locations_by_recency`].
//
// `unregister_with_address`:
//   Only delete rows whose `last_modified` is older than the grace window
//   ([`is_within_unregister_grace`]) so a stale transport-close event cannot
//   wipe a freshly-registered binding (rapid reconnect / NAT port reuse).
//
// `register`:
//   Store `home_proxy`, `registered_aor`, `destination`, `expires` and
//   `last_modified` so that [`DialogTargetLocator`] can make correct
//   cluster-routing decisions. Resolve the canonical AoR with
//   [`choose_registered_aor`].
// ───────────────────────────────────────────────────────────────────────────

/// Grace period (seconds) protecting freshly-registered bindings from being
/// deleted by a stale transport-close event. See [`is_within_unregister_grace`].
pub const UNREGISTER_GRACE_SECS: i64 = 5;

/// Current UNIX epoch in seconds — the clock all `last_modified` values use.
pub fn now_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Returns `true` when a binding has exceeded its expiry.
///
/// `expires == 0` means "never expire".
pub fn is_location_expired(expires: i64, last_modified: i64, now_epoch: i64) -> bool {
    if expires <= 0 {
        return false; // never expire
    }
    let effective_ttl = expires + LOCATOR_EXPIRE_GRACE_SECS;
    (now_epoch - last_modified) >= effective_ttl
}

/// Returns `true` when a binding was registered so recently that a stale
/// transport-close event must not delete it (rapid-reconnect / NAT port reuse).
pub fn is_within_unregister_grace(last_modified: i64, now_epoch: i64) -> bool {
    last_modified >= (now_epoch - UNREGISTER_GRACE_SECS)
}

/// Returns `true` for WebRTC (JsSIP) `.invalid` contact hosts (RFC 7118).
pub fn is_webrtc_invalid_host(host: &str) -> bool {
    host.ends_with(".invalid")
}

/// Case-insensitive comparison of a URI's user part against `user`.
pub(crate) fn uri_user_matches(uri: &rsipstack::sip::Uri, user: &str) -> bool {
    uri.user().is_some_and(|u| u.eq_ignore_ascii_case(user))
}

// ── WebRTC `.invalid` host fallback helpers ─────────────────────────────────

/// Parameters extracted from a WebRTC `.invalid` lookup URI for fallback
/// queries.
///
/// Produced by [`invalid_host_fallback`]. All Locator backends should consult
/// these parameters when the initial exact-AoR lookup returns empty, so that
/// in-dialog requests (BYE, re-INVITE, …) can be routed to WebRTC clients
/// whose Contact uses a random `.invalid` hostname.
pub struct InvalidHostFallback {
    /// Lowercased Contact user part (e.g. `"qn27nogk"`).
    pub user: String,
    /// Contact host (e.g. `"2kbkhn3beiif.invalid"`).
    pub host: String,
}

impl InvalidHostFallback {
    /// Build a glob pattern suitable for SQL `LIKE` or Redis `SCAN MATCH`.
    ///
    /// Matches any stored AoR that contains `user@host`, ignoring leading
    /// scheme and trailing parameters:
    ///
    /// ```text
    /// %qn27nogk@2kbkhn3beiif.invalid%
    /// ```
    ///
    /// This finds e.g. `sip:qn27nogk@2kbkhn3beiif.invalid;transport=ws` when
    /// the lookup URI is `sip:qn27nogk@2kbkhn3beiif.invalid;transport=ws;ob`.
    pub fn aor_like_pattern(&self) -> String {
        format!("%{}@{}%", self.user, self.host)
    }

    /// Check whether a stored AoR matches this fallback (for in-memory
    /// backends such as [`MemoryLocator`]).
    ///
    /// Returns `true` when the AoR's user part (case-insensitive) and host
    /// match the fallback parameters, regardless of URI parameters.
    pub fn matches_aor(&self, aor: &rsipstack::sip::Uri) -> bool {
        let aor_user = aor
            .user()
            .map(|u| u.trim().to_ascii_lowercase())
            .unwrap_or_default();
        aor_user == self.user && aor.host().to_string().eq_ignore_ascii_case(&self.host)
    }
}

/// Determine whether a lookup URI requires the `.invalid` host fallback, and
/// if so, return the [`InvalidHostFallback`] parameters.
///
/// Returns `None` when the host is **not** a `.invalid` domain, or the URI has
/// no (non-empty) user part.
///
/// Backends apply the same two-step fallback when the exact AoR match is
/// empty — AoR-pattern lookup by `user@host`, then username lookup:
/// ```ignore
/// if models.is_empty() {
///     if let Some(fb) = invalid_host_fallback(uri) {
///         models = lookup_by_aor_like(fb.aor_like_pattern());
///         if models.is_empty() {
///             models = lookup_by_username(&fb.user);
///         }
///     }
/// }
/// ```
pub fn invalid_host_fallback(uri: &rsipstack::sip::Uri) -> Option<InvalidHostFallback> {
    if !is_webrtc_invalid_host(&uri.host().to_string()) {
        return None;
    }
    let user = uri.user()?.trim().to_ascii_lowercase();
    if user.is_empty() {
        return None;
    }
    Some(InvalidHostFallback {
        user,
        host: uri.host().to_string(),
    })
}

/// Resolve the canonical registered AoR, repairing legacy records where
/// `registered_aor` was incorrectly stored as the raw contact URI.
///
/// Custom backends should call this when materialising a [`Location`] from
/// storage so that downstream cluster routing sees a consistent AoR.
pub fn choose_registered_aor(
    username: &str,
    realm: &str,
    contact_aor: &rsipstack::sip::Uri,
    decoded_registered_aor: Option<rsipstack::sip::Uri>,
) -> rsipstack::sip::Uri {
    let fallback = fallback_registered_aor(username, realm, contact_aor);
    let strict_equals = |a: &rsipstack::sip::Uri, b: &rsipstack::sip::Uri| {
        a.to_string().eq_ignore_ascii_case(&b.to_string())
    };

    match decoded_registered_aor {
        Some(registered)
            if strict_equals(&registered, contact_aor)
                && !strict_equals(&fallback, contact_aor) =>
        {
            fallback
        }
        Some(registered) => registered,
        None => fallback,
    }
}

fn fallback_registered_aor(
    username: &str,
    realm: &str,
    fallback: &rsipstack::sip::Uri,
) -> rsipstack::sip::Uri {
    let user = username.trim();
    let host = realm.trim();
    if user.is_empty() || host.is_empty() {
        return fallback.clone();
    }

    let candidate = format!("sip:{}@{}", user, host);
    rsipstack::sip::Uri::try_from(candidate.as_str()).unwrap_or_else(|_| fallback.clone())
}

pub struct DialogTargetLocator {
    locator: Arc<Box<dyn Locator>>,
    local_addrs: Vec<SipAddr>,
    cluster_enabled: bool,
    /// This node's deterministic cluster-internal identity, resolved from
    /// `[cluster].peers` against the listeners AND the host interfaces
    /// (server.rs `resolve_cluster_self_addr`). The registrar stamps exactly
    /// this value as `home_proxy`, so the local-home decision must compare
    /// against it — a wildcard listener (`0.0.0.0`, docker) never enumerates
    /// the interface IPs and the `local_addrs` fallback would misread the
    /// node's OWN registrations as remote, looping in-dialog requests to the
    /// node's own listener (2026-11-06 PRD consult_state relay regression).
    cluster_self_addr: Option<SipAddr>,
}

impl DialogTargetLocator {
    #[allow(clippy::new_ret_no_self)]
    pub fn new(
        locator: Arc<Box<dyn Locator>>,
        local_addrs: Vec<SipAddr>,
        cluster_enabled: bool,
        cluster_self_addr: Option<SipAddr>,
    ) -> Box<dyn TargetLocator> {
        Box::new(Self {
            locator,
            local_addrs,
            cluster_enabled,
            cluster_self_addr,
        }) as Box<dyn TargetLocator>
    }

    fn is_local_home_proxy(&self, home_proxy: &SipAddr) -> bool {
        // Deterministic identity wins: home_proxy is stamped from
        // cluster_self_addr at REGISTER time, so exact equality is the
        // authoritative local-home test. The local_addrs fallback only
        // applies when the cluster identity is unresolved — and a wildcard
        // listener never enumerates interface IPs, which is exactly the
        // multi-homed/docker shape that misread the node's own registrations
        // as remote and looped in-dialog sends to its own listener.
        if let Some(self_addr) = &self.cluster_self_addr {
            return self_addr.addr.to_string() == home_proxy.addr.to_string();
        }
        self.local_addrs
            .iter()
            .any(|addr| addr.addr.to_string() == home_proxy.addr.to_string())
    }

    fn is_exact_contact(location: &Location, uri: &rsipstack::sip::Uri) -> bool {
        location.aor == *uri
    }

    fn effective_port(uri: &rsipstack::sip::Uri) -> u16 {
        uri.host_with_port
            .port
            .unwrap_or_else(|| {
                uri.transport()
                    .copied()
                    .unwrap_or(if uri.scheme == Some(rsipstack::sip::Scheme::Sips) {
                        rsipstack::sip::Transport::Tls
                    } else {
                        rsipstack::sip::Transport::Udp
                    })
                    .default_port()
            })
            .0
    }

    fn is_registered_aor(location: &Location, uri: &rsipstack::sip::Uri) -> bool {
        let Some(registered_aor) = location.registered_aor.as_ref() else {
            return false;
        };
        registered_aor.scheme == uri.scheme
            && registered_aor.user() == uri.user()
            && registered_aor
                .host()
                .to_string()
                .eq_ignore_ascii_case(&uri.host().to_string())
            && Self::effective_port(registered_aor) == Self::effective_port(uri)
    }

    fn is_gruu(location: &Location, uri: &rsipstack::sip::Uri) -> bool {
        let Some(gruu) = location.gruu.as_ref() else {
            return false;
        };
        let uri = uri.to_string();
        gruu == &uri || gruu.eq_ignore_ascii_case(&uri)
    }

    fn is_home_proxy_target(location: &Location, uri: &rsipstack::sip::Uri) -> bool {
        let Some(home_proxy) = location.home_proxy.as_ref() else {
            return false;
        };
        let Some(registered_aor) = location.registered_aor.as_ref() else {
            return false;
        };
        registered_aor.user() == uri.user() && home_proxy.addr == uri.host_with_port
    }
}

#[async_trait]
impl TargetLocator for DialogTargetLocator {
    async fn locate(&self, uri: &rsipstack::sip::Uri) -> Result<SipAddr, rsipstack::Error> {
        let dest = self.locate_inner(uri).await?;
        Ok(dest)
    }
}

impl DialogTargetLocator {
    async fn locate_inner(&self, uri: &rsipstack::sip::Uri) -> Result<SipAddr, rsipstack::Error> {
        let locs = self.locator.lookup(uri).await;
        if let Ok(locs) = &locs
            && !locs.is_empty()
        {
            let has_exact_contact = locs
                .iter()
                .any(|location| Self::is_exact_contact(location, uri));
            let has_registered_aor = !has_exact_contact
                && locs
                    .iter()
                    .any(|location| Self::is_registered_aor(location, uri));
            let has_gruu = !has_exact_contact
                && !has_registered_aor
                && locs.iter().any(|location| Self::is_gruu(location, uri));
            let is_invalid_contact = is_webrtc_invalid_host(&uri.host().to_string());
            let locs: Vec<_> = locs
                .iter()
                .filter(|location| {
                    if has_exact_contact {
                        Self::is_exact_contact(location, uri)
                    } else if has_registered_aor {
                        Self::is_registered_aor(location, uri)
                    } else if has_gruu {
                        Self::is_gruu(location, uri)
                    } else if is_invalid_contact {
                        true
                    } else {
                        Self::is_home_proxy_target(location, uri)
                    }
                })
                .collect();

            if let Some(loc) = locs.iter().find(|loc| {
                if !self.cluster_enabled {
                    return false;
                }
                let Some(home_proxy) = loc.home_proxy.as_ref() else {
                    return false;
                };
                let Some(registered_aor) = loc.registered_aor.as_ref() else {
                    return false;
                };
                let host_is_home = uri.host_with_port == home_proxy.addr;
                let host_is_invalid = is_webrtc_invalid_host(&uri.host().to_string());
                // Exact canonical AoR match — no host requirement. This is the
                // original cluster-forwarding path: a lookup by canonical AoR
                // must always route via home_proxy.
                if registered_aor == uri {
                    return true;
                }
                // User-level match with a host constraint: either the caller
                // already rewrote the host to home_proxy, or it is a WebRTC
                // .invalid contact (JsSIP).
                registered_aor.user() == uri.user() && (host_is_home || host_is_invalid)
            }) {
                if let Some(home_proxy) = &loc.home_proxy {
                    if self.is_local_home_proxy(home_proxy)
                        && let Some(dest) = &loc.destination
                    {
                        return Ok(dest.clone());
                    }
                    return Ok(home_proxy.clone());
                }
            }

            if let Some(loc) = locs.first() {
                // Cluster safety: never hand out a destination that belongs to a
                // remote home node — route to its home_proxy instead so the
                // request is forwarded to the node that owns the connection.
                if self.cluster_enabled
                    && let Some(home_proxy) = &loc.home_proxy
                    && !self.is_local_home_proxy(home_proxy)
                {
                    return Ok(home_proxy.clone());
                }
                if let Some(dest) = &loc.destination {
                    return Ok(dest.clone());
                }
            }
        }
        debug!(%uri, "DialogTargetLocator: location lookup returned empty, using SipAddr fallback");
        SipAddr::try_from(uri).map_err(|e| {
            rsipstack::Error::Error(format!(
                "failed to convert uri to sip addr: {}, error: {}",
                uri, e
            ))
        })
    }
}

pub struct TransportInspectorLocator {
    locator_events: LocatorEventSender,
    locator: Arc<Box<dyn Locator>>,
    locator_event_lock: LocatorEventLock,
    /// Answers `Some(false)` only when the transport layer confirms no live
    /// connection holds this address anymore, so the close handler can drop
    /// the freshness grace. Tests inject their own oracle via
    /// [`StreamBindingLiveness::with_oracle`].
    stream_liveness: StreamBindingLiveness,
}

impl TransportInspectorLocator {
    #[allow(clippy::new_ret_no_self)]
    pub fn new(
        locator: Arc<Box<dyn Locator>>,
        locator_events: LocatorEventSender,
        locator_event_lock: LocatorEventLock,
        stream_liveness: StreamBindingLiveness,
    ) -> Box<dyn TransportEventInspector> {
        Box::new(Self {
            locator,
            locator_events,
            locator_event_lock,
            stream_liveness,
        }) as Box<dyn TransportEventInspector>
    }
}

#[async_trait]
impl TransportEventInspector for TransportInspectorLocator {
    async fn handle(&self, event: TransportEvent) -> Option<TransportEvent> {
        if let TransportEvent::Closed(conn) = &event {
            let addr = conn.get_remote_addr().unwrap_or_else(|| conn.get_addr());
            let _event_guard = self.locator_event_lock.lock().await;
            // When the transport layer confirms no live connection holds this
            // address anymore, freshness cannot belong to a reconnect: remove
            // the bindings without the unregister grace. This is what closes
            // the gap where a binding renewed seconds before its WebSocket
            // died lingered for a full TTL and swallowed the client's
            // explicit logout ("Binding removed while user remains
            // registered", production 2026-11-26). When a sibling connection
            // still shares the address (NAT port reuse) or liveness is not
            // answerable, the grace-protected removal keeps protecting the
            // replacement.
            let strict = matches!(
                self.stream_liveness.has_live_stream_connection(&addr),
                Some(false)
            );
            let removal = if strict {
                self.locator.unregister_with_address_now(&addr).await
            } else {
                self.locator.unregister_with_address(&addr).await
            };
            match removal {
                Ok(Some(removed)) => {
                    if strict {
                        debug!(%addr, "strict removal: no live connection holds this address");
                    }
                    let offline =
                        locations_without_active_bindings(self.locator.as_ref().as_ref(), removed)
                            .await;
                    if !offline.is_empty() {
                        self.locator_events
                            .send(LocatorEvent::Offline(
                                offline,
                                LocatorOfflineReason::TransportClosed,
                            ))
                            .ok();
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    info!(error = %e, "Error unregistering location on transport close");
                }
            }
        }
        Some(event)
    }
}

pub struct MemoryLocator {
    locations: DashMap<String, HashMap<String, Location>>,
    realm_checker: Mutex<Option<RealmChecker>>,
}

impl Default for MemoryLocator {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryLocator {
    pub fn new() -> Self {
        Self {
            locations: DashMap::new(),
            realm_checker: Mutex::new(None),
        }
    }
    pub fn create(_config: Arc<ProxyConfig>) -> LocatorCreationFuture {
        Box::pin(async move { Ok(Box::new(MemoryLocator::new()) as Box<dyn Locator>) })
    }
}

#[async_trait]
impl Locator for MemoryLocator {
    async fn dump_registrations(&self) -> Vec<(String, Location)> {
        let now = Instant::now();
        let mut out = Vec::new();
        for entry in self.locations.iter() {
            let identifier = entry.key().clone();
            for loc in entry.value().values() {
                if !loc.is_expired_at(now) {
                    out.push((identifier.clone(), loc.clone()));
                }
            }
        }
        out
    }

    async fn is_local_realm(&self, realm: &str) -> bool {
        let checker = self.realm_checker.lock().clone();
        if let Some(checker) = checker {
            checker(realm).await
        } else {
            is_local_realm(realm)
        }
    }

    fn set_realm_checker(&self, checker: RealmChecker) {
        let mut lock = self
            .realm_checker
            .try_lock()
            .expect("failed to lock realm_checker");
        *lock = Some(checker);
    }

    async fn register(
        &self,
        username: &str,
        realm: Option<&str>,
        mut location: Location,
    ) -> Result<()> {
        let identifier = self.get_identifier(username, realm).await;
        if identifier.is_empty() {
            debug!(%username, "skip registering location with empty identifier");
            return Ok(());
        }
        location.registered_username = Some(username.to_string());
        location.registered_realm = realm.map(str::to_string);

        let binding_key = location.binding_key();
        let now = Instant::now();

        // Prune expired bindings for THIS identifier (opportunistic GC).
        if let Some(mut map) = self.locations.get_mut(&identifier) {
            map.retain(|_, loc| !loc.is_expired_at(now));
            let empty = map.is_empty();
            drop(map);
            if empty {
                self.locations.remove(&identifier);
            }
        }

        // Expires == 0 means unregister this specific binding.
        if location.expires == 0 {
            if let Some(mut map) = self.locations.get_mut(&identifier) {
                map.remove(&binding_key);
                let empty = map.is_empty();
                drop(map);
                if empty {
                    self.locations.remove(&identifier);
                }
                debug!(%identifier, binding = %binding_key, "unregistered location (expires=0)");
            }
            return Ok(());
        }

        // If the location has an instance_id, find an existing binding with the
        // same instance_id under the SAME identifier (username@realm) but a
        // different binding key and update only its destination. Scoping to the
        // same identifier prevents multi-line ATAs that reuse one
        // +sip.instance UUID across all lines from overwriting each other's
        // destination (see issue #248).
        if let Some(ref instance_id) = location.instance_id
            && let Some(mut map) = self.locations.get_mut(&identifier)
        {
            if let Some(old_loc) = map.values_mut().find(|loc| {
                loc.instance_id.as_ref() == Some(instance_id)
                    && loc.binding_key() != binding_key
                    && !loc.is_expired_at(now)
            }) {
                if let Some(ref new_dest) = location.destination {
                    old_loc.destination = Some(new_dest.clone());
                    debug!(
                        old_aor = %old_loc.aor,
                        new_aor = %location.aor,
                        %instance_id,
                        %identifier,
                        "updated destination for same-instance-id binding (rapid reconnect)"
                    );
                }
            }
        }

        // Store or update the binding for this identifier.
        let mut location = location;
        if location.last_modified.is_none() {
            location.last_modified = Some(Instant::now());
        }
        
        debug!(%identifier, binding = %binding_key, %location, "registered location");

        self.locations
            .entry(identifier.clone())
            .or_default()
            .insert(binding_key, location);
        Ok(())
    }

    async fn unregister(&self, username: &str, realm: Option<&str>) -> Result<()> {
        let identifier = self.get_identifier(username, realm).await;
        if identifier.is_empty() {
            return Ok(());
        }
        debug!(%identifier, "Memory locator: unregistering all bindings");
        self.locations.remove(&identifier);
        info!(%identifier, "unregistered all locations");
        Ok(())
    }

    async fn has_active_bindings(&self, username: &str, realm: Option<&str>) -> Result<bool> {
        let identifier = self.get_identifier(username, realm).await;
        if identifier.is_empty() {
            return Ok(false);
        }
        let now = Instant::now();
        Ok(self
            .locations
            .get(&identifier)
            .is_some_and(|map| map.values().any(|location| !location.is_expired_at(now))))
    }

    async fn lock_active_registrations(
        &self,
        username: &str,
        realm: Option<&str>,
        local_lock: &LocatorEventLock,
    ) -> Result<ActiveRegistrationSnapshot> {
        let identifier = self.get_identifier(username, realm).await;
        let lock = local_lock.clone().lock_owned().await;
        let now = Instant::now();
        let bindings = self.locations.get(&identifier).map_or_else(Vec::new, |entry| {
            entry
                .values()
                .filter(|location| !location.is_expired_at(now))
                .cloned()
                .collect()
        });
        Ok(ActiveRegistrationSnapshot {
            bindings: sort_locations_by_recency(bindings),
            _local_lock: Some(lock),
            ..Default::default()
        })
    }

    /// Same identity scope as [`Self::has_active_bindings`], enumerated and
    /// filtered to currently-active bindings.
    async fn active_bindings(&self, username: &str, realm: Option<&str>) -> Result<Vec<Location>> {
        let identifier = self.get_identifier(username, realm).await;
        if identifier.is_empty() {
            return Ok(Vec::new());
        }
        let now = Instant::now();
        Ok(self
            .locations
            .get(&identifier)
            .map(|map| {
                map.values()
                    .filter(|location| !location.is_expired_at(now))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn active_bindings_for_user(&self, username: &str) -> Result<Vec<Location>> {
        let user = username.trim().to_ascii_lowercase();
        if user.is_empty() {
            return Ok(Vec::new());
        }
        let key_prefix = format!("{user}@");
        let now = Instant::now();
        let mut bindings = Vec::new();
        for entry in self.locations.iter() {
            let ident_match =
                entry.key() == &user || entry.key().starts_with(key_prefix.as_str());
            for loc in entry.value().values() {
                if loc.is_expired_at(now) {
                    continue;
                }
                let aor_match = uri_user_matches(&loc.aor, &user)
                    || loc
                        .registered_aor
                        .as_ref()
                        .is_some_and(|aor| uri_user_matches(aor, &user));
                if ident_match || aor_match {
                    bindings.push(loc.clone());
                }
            }
        }
        Ok(bindings)
    }

    async fn lock_active_registrations_for_users(
        &self,
        users: &[String],
        local_lock: &LocatorEventLock,
    ) -> Result<ActiveRegistrationSnapshot> {
        let lock = local_lock.clone().try_lock_owned()?;
        let mut snapshot = ActiveRegistrationSnapshot {
            _local_lock: Some(lock),
            ..Default::default()
        };
        for user in users {
            snapshot.bindings.extend(self.active_bindings_for_user(user).await?);
            if !snapshot.bindings.is_empty() {
                break;
            }
        }
        Ok(snapshot)
    }

    /// Full scan: a registration may be keyed under ANY realm
    /// (`user`, `user@localhost`, `user@domain`) and the AOR user part can
    /// differ from the authenticated username, so a plain identifier lookup
    /// is not enough. See the trait docs for the false-positive bias.
    async fn has_active_binding_for_user(&self, username: &str) -> Result<bool> {
        let user = username.trim().to_ascii_lowercase();
        if user.is_empty() {
            return Ok(false);
        }
        let key_prefix = format!("{user}@");
        let now = Instant::now();
        for entry in self.locations.iter() {
            let ident_match =
                entry.key() == &user || entry.key().starts_with(key_prefix.as_str());
            if ident_match && entry.value().values().any(|loc| !loc.is_expired_at(now)) {
                return Ok(true);
            }
            for loc in entry.value().values() {
                if loc.is_expired_at(now) {
                    continue;
                }
                if uri_user_matches(&loc.aor, &user)
                    || loc
                        .registered_aor
                        .as_ref()
                        .is_some_and(|aor| uri_user_matches(aor, &user))
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Realm-agnostic removal: same identity scan as
    /// [`Self::has_active_binding_for_user`], deleting every matching
    /// binding regardless of which realm key it was registered under.
    async fn unregister_all_for_user(&self, username: &str) -> Result<Vec<Location>> {
        let user = username.trim().to_ascii_lowercase();
        if user.is_empty() {
            return Ok(Vec::new());
        }
        let key_prefix = format!("{user}@");
        let mut removed = Vec::new();
        self.locations.retain(|key, map| {
            let ident_match = key == &user || key.starts_with(key_prefix.as_str());
            let keys_to_remove: Vec<String> = map
                .iter()
                .filter_map(|(map_key, loc)| {
                    let aor_match = uri_user_matches(&loc.aor, &user)
                        || loc
                            .registered_aor
                            .as_ref()
                            .is_some_and(|aor| uri_user_matches(aor, &user));
                    (ident_match || aor_match).then(|| map_key.clone())
                })
                .collect();
            for map_key in &keys_to_remove {
                if let Some(loc) = map.remove(map_key) {
                    debug!(aor = %loc.aor, %user, "removed location (publish-offline logout)");
                    removed.push(loc);
                }
            }
            !map.is_empty()
        });
        Ok(removed)
    }

    async fn unregister_with_address(&self, addr: &SipAddr) -> Result<Option<Vec<Location>>> {
        let now = Instant::now();
        let grace_cutoff = now - Duration::from_secs(UNREGISTER_GRACE_SECS as u64);
        let mut removed_locations = Vec::new();

        self.locations.retain(|_, map| {
            let keys_to_remove: Vec<String> = map
                .iter()
                .filter_map(|(key, loc)| {
                    if let Some(dest) = &loc.destination
                        && dest == addr
                    {
                        // Only remove bindings older than the grace window.
                        // This guards against the rapid-reconnect race: a WS
                        // client reconnects and reuses the same NAT ip:port,
                        // then the stale close event for the previous connection
                        // would otherwise delete the fresh binding.
                        let within_grace = loc
                            .last_modified
                            .map(|lm| lm >= grace_cutoff)
                            .unwrap_or(false);
                        if !within_grace {
                            Some(key.clone())
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                })
                .collect();

            for key in &keys_to_remove {
                if let Some(loc) = map.remove(key) {
                    debug!(
                        aor = %loc.aor,
                        %addr,
                        "removed location on transport close"
                    );
                    removed_locations.push(loc);
                }
            }
            !map.is_empty()
        });

        if removed_locations.is_empty() {
            Ok(None)
        } else {
            info!(
                count = removed_locations.len(),
                %addr,
                "unregistered locations by address"
            );
            Ok(Some(removed_locations))
        }
    }

    /// Grace-free removal: the caller has proven no live connection holds
    /// this address, so freshness cannot belong to a reconnect.
    async fn unregister_with_address_now(&self, addr: &SipAddr) -> Result<Option<Vec<Location>>> {
        let mut removed_locations = Vec::new();

        self.locations.retain(|_, map| {
            let keys_to_remove: Vec<String> = map
                .iter()
                .filter_map(|(key, loc)| {
                    loc.destination
                        .as_ref()
                        .filter(|dest| *dest == addr)
                        .map(|_| key.clone())
                })
                .collect();

            for key in &keys_to_remove {
                if let Some(loc) = map.remove(key) {
                    debug!(
                        aor = %loc.aor,
                        %addr,
                        "removed location on confirmed-dead connection"
                    );
                    removed_locations.push(loc);
                }
            }
            !map.is_empty()
        });

        if removed_locations.is_empty() {
            Ok(None)
        } else {
            info!(
                count = removed_locations.len(),
                %addr,
                "unregistered locations by address (connection confirmed dead)"
            );
            Ok(Some(removed_locations))
        }
    }

    async fn unregister_user_with_address_now(
        &self,
        username: &str,
        addr: &SipAddr,
    ) -> Result<Option<Vec<Location>>> {
        let user = username.trim().to_ascii_lowercase();
        let key_prefix = format!("{user}@");
        let mut removed_locations = Vec::new();

        self.locations.retain(|identifier, map| {
            let ident_match =
                identifier.as_str() == user || identifier.starts_with(key_prefix.as_str());
            let keys_to_remove: Vec<String> = map
                .iter()
                .filter_map(|(key, loc)| {
                    let dest_match =
                        loc.destination.as_ref().filter(|dest| *dest == addr).is_some();
                    let identity_match = ident_match
                        || uri_user_matches(&loc.aor, &user)
                        || loc
                            .registered_aor
                            .as_ref()
                            .is_some_and(|aor| uri_user_matches(aor, &user));
                    (dest_match && identity_match).then(|| key.clone())
                })
                .collect();

            for key in &keys_to_remove {
                if let Some(loc) = map.remove(key) {
                    debug!(
                        aor = %loc.aor,
                        %user,
                        %addr,
                        "removed the user's location on their confirmed-dead connection"
                    );
                    removed_locations.push(loc);
                }
            }
            !map.is_empty()
        });

        if removed_locations.is_empty() {
            Ok(None)
        } else {
            info!(
                count = removed_locations.len(),
                %user,
                %addr,
                "strict-unregistered the user's locations (connection confirmed dead)"
            );
            Ok(Some(removed_locations))
        }
    }

    async fn lookup(&self, uri: &rsipstack::sip::Uri) -> Result<Vec<Location>> {
        let uri_string = uri.to_string();
        let mut direct_hits = Vec::new();

        // NOTE: expired bindings are NOT pruned here.  GC is handled by the
        // background sweep_expired() task (every 15 s).  Removing the inline
        // prune avoids a race where a binding expires moments before a BYE
        // lookup, causing the in-dialog request to fail with DNS resolution
        // on a .invalid WebRTC contact.

        // Direct match by AOR or GRUU.
        for map_ref in self.locations.iter() {
            for loc in map_ref.value().values() {
                if &loc.aor == uri || uri_matches(&loc.aor, uri) {
                    direct_hits.push(loc.clone());
                    continue;
                }
                if let Some(registered) = &loc.registered_aor
                    && (registered == uri || uri_matches(registered, uri))
                {
                    direct_hits.push(loc.clone());
                    continue;
                }
                if let Some(gruu) = &loc.gruu
                    && (gruu == &uri_string || gruu.eq_ignore_ascii_case(&uri_string))
                {
                    direct_hits.push(loc.clone());
                    continue;
                }
            }
        }

        if !direct_hits.is_empty() {
            return Ok(sort_locations_by_recency(direct_hits));
        }

        // Fall back to classic AoR lookup by username/realm
        let username_raw = uri.user().unwrap_or("");
        let username = username_raw.trim();
        let realm_raw = uri.host().to_string();
        let realm_trimmed = realm_raw.trim();

        let mut identifiers = Vec::new();
        if !username.is_empty() {
            if !realm_trimmed.is_empty() {
                identifiers.push(self.get_identifier(username, Some(realm_trimmed)).await);
            }
            identifiers.push(self.get_identifier(username, Some("localhost")).await);
            identifiers.push(self.get_identifier(username, None).await);
        }

        for id in identifiers {
            if let Some(map) = self.locations.get(&id)
                && !map.is_empty()
            {
                let results: Vec<_> = map.values().cloned().collect();
                return Ok(sort_locations_by_recency(results));
            }
        }

        if !username.is_empty() {
            let username_lower = username.to_ascii_lowercase();
            let mut fallback_hits = Vec::new();

            for map_ref in self.locations.iter() {
                for loc in map_ref.value().values() {
                    let mut matched = false;

                    if let Some(registered) = &loc.registered_aor {
                        let user_match = registered
                            .user()
                            .map(|u| u.trim().eq_ignore_ascii_case(&username_lower))
                            .unwrap_or(false);
                        let realm_string = registered.host().to_string();
                        let realm_match = if realm_trimmed.ends_with(".invalid") {
                            true
                        } else {
                            realm_matches(self, realm_trimmed, realm_string.trim()).await
                        };

                        if user_match && realm_match {
                            matched = true;
                        }
                    }

                    if !matched {
                        let user_match = loc
                            .aor
                            .user()
                            .map(|u| u.trim().eq_ignore_ascii_case(&username_lower))
                            .unwrap_or(false);
                        let realm_string = loc.aor.host().to_string();
                        let realm_match = if realm_trimmed.ends_with(".invalid") {
                            true
                        } else {
                            realm_matches(self, realm_trimmed, realm_string.trim()).await
                        };

                        if user_match && realm_match {
                            matched = true;
                        }
                    }

                    if matched {
                        fallback_hits.push(loc.clone());
                    }
                }
            }

            if !fallback_hits.is_empty() {
                return Ok(sort_locations_by_recency(fallback_hits));
            }
        }

        Ok(vec![])
    }

    /// Periodically sweep expired registrations that would otherwise leak —                                                                                                                                                                       
    /// e.g. browsers that close without sending a REGISTER expires=0.                                                                                                                                                                              
    async fn sweep_expired(&self) -> Result<Vec<Location>> {
        let now = Instant::now();
        let mut removed = Vec::new();

        self.locations.retain(|_, map| {
            map.retain(|_, loc| {
                if loc.is_expired_at(now) {
                    info!(binding = %loc.binding_key(), "swept expired registration");
                    removed.push(loc.clone());
                    false
                } else {
                    true
                }
            });
            !map.is_empty()
        });

        Ok(removed)
    }

    async fn online_stats(&self) -> Result<LocatorStats> {
        let now = Instant::now();
        let mut stats = LocatorStats::default();
        for map_ref in self.locations.iter() {
            let mut user_online = false;
            for (_, loc) in map_ref.value().iter() {
                if loc.is_expired_at(now) {
                    continue;
                }
                stats.online_locations += 1;
                user_online = true;
                if let Some(transport) = &loc.transport {
                    *stats.by_transport.entry(transport.to_string()).or_insert(0) += 1;
                }
                if loc.supports_webrtc {
                    stats.webrtc_locations += 1;
                }
            }
            if user_online {
                stats.online_users += 1;
            }
        }
        stats.non_webrtc_locations = stats.online_locations - stats.webrtc_locations;
        Ok(stats)
    }
}

fn compare_location_recency(a: &Location, b: &Location) -> Ordering {
    match (a.last_modified, b.last_modified) {
        (Some(a_ts), Some(b_ts)) => b_ts.cmp(&a_ts),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn host_without_port(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.starts_with('[')
        && let Some(end) = trimmed.find(']')
    {
        return &trimmed[1..end];
    }

    // If it contains more than one colon, it's likely an IPv6 address without brackets
    if trimmed.matches(':').count() > 1 {
        return trimmed;
    }

    trimmed.split(':').next().unwrap_or(trimmed)
}

pub(crate) fn is_local_realm(realm: &str) -> bool {
    if realm.trim().is_empty() {
        return false;
    }
    let host = host_without_port(realm);
    let host_lower = host.to_ascii_lowercase();
    if matches!(
        host_lower.as_str(),
        "localhost" | "127.0.0.1" | "0.0.0.0" | "::1"
    ) {
        return true;
    }

    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if ip.is_loopback() || ip.is_unspecified() {
            return true;
        }
        if let std::net::IpAddr::V4(v4) = ip
            && v4.is_private()
        {
            return true;
        }
    }
    false
}

async fn realm_matches(
    locator: &dyn Locator,
    requested_realm: &str,
    candidate_realm: &str,
) -> bool {
    let requested = requested_realm.trim();
    if requested.is_empty() {
        return true;
    }

    let candidate = candidate_realm.trim();
    if locator.is_local_realm(requested).await && locator.is_local_realm(candidate).await {
        return true;
    }

    let requested_host = host_without_port(requested).to_ascii_lowercase();
    let candidate_host = host_without_port(candidate).to_ascii_lowercase();
    requested_host == candidate_host
}

pub fn uri_matches(a: &rsipstack::sip::Uri, b: &rsipstack::sip::Uri) -> bool {
    if a == b {
        return true;
    }

    if a.user() == b.user() {
        let a_host = a.host().to_string();
        let b_host = b.host().to_string();

        if is_local_realm(&a_host) && is_local_realm(&b_host) {
            return true;
        }

        // Special handling for .invalid domains often used in WebRTC
        if (a_host.ends_with(".invalid") || b_host.ends_with(".invalid"))
            && a_host.eq_ignore_ascii_case(&b_host)
        {
            return true;
        }
    }

    // Fallback to case-insensitive string comparison for the whole URI
    // This handles transport=ws vs transport=WS
    a.to_string().eq_ignore_ascii_case(&b.to_string())
}

pub(crate) fn sort_locations_by_recency(mut locations: Vec<Location>) -> Vec<Location> {
    locations.sort_by(compare_location_recency);
    let mut seen: HashSet<String> = HashSet::new();
    locations.retain(|loc| seen.insert(loc.binding_key()));
    locations
}

pub async fn create_locator_with_migrate(
    config: &LocatorConfig,
    migrate: bool,
) -> Result<Box<dyn Locator>> {
    match config {
        LocatorConfig::Memory | LocatorConfig::Http { .. } => {
            Ok(Box::new(MemoryLocator::new()) as Box<dyn Locator>)
        }
        LocatorConfig::Database { url } => {
            let db_locator = DbLocator::new_with_migrate(url.clone(), migrate).await?;
            Ok(Box::new(db_locator) as Box<dyn Locator>)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsipstack::sip::HostWithPort;
    use rsipstack::sip::transport::Transport;
    use rsipstack::transport::SipAddr;
    

    // ── shared helper unit tests ────────────────────────────────────────

    #[test]
    fn test_is_location_expired() {
        // expires == 0 means never expire
        assert!(!is_location_expired(0, 100, 999_999));
        // not yet expired
        assert!(!is_location_expired(3600, 1000, 2000));
        // exactly at expiry + grace boundary (LOCATOR_EXPIRE_GRACE_SECS=30)
        assert!(is_location_expired(3600, 1000, 4631));
        // long expired
        assert!(is_location_expired(60, 1000, 1091));
    }

    #[test]
    fn test_is_within_unregister_grace() {
        // freshly registered → within grace
        assert!(is_within_unregister_grace(1000, 1000));
        assert!(is_within_unregister_grace(1000, 1003));
        // at the boundary (exactly GRACE_SECS ago) → still within
        assert!(is_within_unregister_grace(
            1000,
            1000 + UNREGISTER_GRACE_SECS
        ));
        // older than grace → outside
        assert!(!is_within_unregister_grace(
            1000,
            1000 + UNREGISTER_GRACE_SECS + 1
        ));
    }

    #[test]
    fn test_is_webrtc_invalid_host() {
        assert!(is_webrtc_invalid_host("abc123.invalid"));
        assert!(is_webrtc_invalid_host("x.invalid"));
        assert!(!is_webrtc_invalid_host("rustpbx.com"));
        assert!(!is_webrtc_invalid_host("10.0.0.1"));
        assert!(!is_webrtc_invalid_host(""));
    }

    #[test]
    fn test_invalid_host_fallback_extracts_params() {
        let uri: rsipstack::sip::Uri = "sip:qn27nogk@2kbkhn3beiif.invalid;transport=ws;ob"
            .try_into()
            .unwrap();
        let fb = invalid_host_fallback(&uri).expect("should produce fallback");
        assert_eq!(fb.user, "qn27nogk");
        assert_eq!(fb.host, "2kbkhn3beiif.invalid");
    }

    #[test]
    fn test_invalid_host_fallback_returns_none_for_non_invalid() {
        let uri: rsipstack::sip::Uri = "sip:alice@pbx.example.com".try_into().unwrap();
        assert!(invalid_host_fallback(&uri).is_none());
    }

    #[test]
    fn test_invalid_host_fallback_returns_none_for_no_user() {
        let uri: rsipstack::sip::Uri = "sip:@2kbkhn3beiif.invalid".try_into().unwrap();
        assert!(invalid_host_fallback(&uri).is_none());
    }

    #[test]
    fn test_aor_like_pattern_format() {
        let fb = InvalidHostFallback {
            user: "qn27nogk".into(),
            host: "2kbkhn3beiif.invalid".into(),
        };
        assert_eq!(fb.aor_like_pattern(), "%qn27nogk@2kbkhn3beiif.invalid%");
    }

    #[test]
    fn test_invalid_host_fallback_matches_aor_ignores_params() {
        let fb = InvalidHostFallback {
            user: "qn27nogk".into(),
            host: "2kbkhn3beiif.invalid".into(),
        };
        // Same user+host, different params → match
        let aor: rsipstack::sip::Uri = "sip:qn27nogk@2kbkhn3beiif.invalid;transport=ws"
            .try_into()
            .unwrap();
        assert!(fb.matches_aor(&aor));

        // Different user → no match
        let aor2: rsipstack::sip::Uri = "sip:other@2kbkhn3beiif.invalid;transport=ws"
            .try_into()
            .unwrap();
        assert!(!fb.matches_aor(&aor2));

        // Different host → no match
        let aor3: rsipstack::sip::Uri = "sip:qn27nogk@other.invalid;transport=ws"
            .try_into()
            .unwrap();
        assert!(!fb.matches_aor(&aor3));
    }

    #[tokio::test]
    async fn memory_locator_orders_by_last_modified() {
        let locator = MemoryLocator::new();
        let uri: rsipstack::sip::Uri = "sip:alice@rustpbx.com".try_into().unwrap();

        let now = Instant::now();
        let older = now - Duration::from_secs(120);

        let destination_primary = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("127.0.0.1:5060").unwrap(),
        };

        let destination_secondary = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("127.0.0.1:5070").unwrap(),
        };

        locator
            .register(
                "alice",
                Some("rustpbx.com"),
                Location {
                    aor: uri.clone(),
                    expires: 3600,
                    destination: Some(destination_secondary),
                    last_modified: Some(older),
                    instance_id: Some("secondary".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        locator
            .register(
                "alice",
                Some("rustpbx.com"),
                Location {
                    aor: uri.clone(),
                    expires: 3600,
                    destination: Some(destination_primary),
                    last_modified: Some(now),
                    instance_id: Some("primary".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let locations = locator.lookup(&uri).await.unwrap();
        assert_eq!(locations.len(), 2);
        assert_eq!(locations[0].instance_id.as_deref(), Some("primary"));
        assert_eq!(locations[1].instance_id.as_deref(), Some("secondary"));
    }

    #[tokio::test]
    async fn unregister_user_with_address_now_keeps_sibling_identities() {
        let locator = MemoryLocator::new();

        let addr: SipAddr = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("127.0.0.1:5060").unwrap(),
        };
        // Two identities share ONE connection (a seat browser + a plain user
        // behind the same NAT address). The seat's 1001 binding is
        // distinguished by its instance_id (same AOR may register on several
        // devices; binding_key = aor|instance=<id>).
        locator
            .register(
                "1001",
                Some("rustpbx.com"),
                Location {
                    aor: "sip:1001@rustpbx.com".try_into().unwrap(),
                    expires: 3600,
                    destination: Some(addr.clone()),
                    instance_id: Some("seat".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        locator
            .register(
                "1002",
                Some("rustpbx.com"),
                Location {
                    aor: "sip:1002@rustpbx.com".try_into().unwrap(),
                    expires: 3600,
                    destination: Some(addr.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // The same user also has a binding on a DIFFERENT connection (mobile).
        let other_addr: SipAddr = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("127.0.0.1:6060").unwrap(),
        };
        locator
            .register(
                "1001",
                Some("rustpbx.com"),
                Location {
                    aor: "sip:1001@rustpbx.com".try_into().unwrap(),
                    expires: 3600,
                    destination: Some(other_addr),
                    instance_id: Some("mobile".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Strict goodbye for 1001 on the confirmed-dead connection: exactly
        // one binding goes — the seat's, not the sibling identity's, not the
        // same user's other connection.
        let removed = locator
            .unregister_user_with_address_now("1001", &addr)
            .await
            .unwrap()
            .expect("the seat binding should be removed");
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].aor.user().unwrap_or(""), "1001");

        // Sibling identity on the same connection survives.
        let sibling = locator
            .lookup(&"sip:1002@rustpbx.com".try_into().expect("invalid uri"))
            .await
            .unwrap();
        assert_eq!(sibling.len(), 1);
        // Same user on a different connection survives.
        let mobile = locator
            .lookup(&"sip:1001@rustpbx.com".try_into().expect("invalid uri"))
            .await
            .unwrap();
        assert_eq!(mobile.len(), 1);

        // Unknown user removes nothing.
        let none = locator
            .unregister_user_with_address_now("nobody", &addr)
            .await
            .unwrap();
        assert!(none.is_none());
    }

    #[tokio::test]
    async fn memory_locator_matches_localhost_alias() {
        let locator = MemoryLocator::new();
        let registered_uri: rsipstack::sip::Uri = "sip:alice@192.168.3.181".try_into().unwrap();
        let lookup_uri: rsipstack::sip::Uri = "sip:alice@localhost".try_into().unwrap();

        let destination = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("192.168.3.181:5060").unwrap(),
        };

        locator
            .register(
                "alice",
                Some("192.168.3.181"),
                Location {
                    aor: registered_uri.clone(),
                    registered_aor: Some(registered_uri.clone()),
                    expires: 3600,
                    destination: Some(destination),
                    last_modified: Some(Instant::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let locations = locator.lookup(&lookup_uri).await.unwrap();
        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].aor.to_string(), registered_uri.to_string());
    }

    #[test]
    fn test_is_local_realm_logic() {
        assert!(is_local_realm("localhost"));
        assert!(is_local_realm("127.0.0.1"));
        assert!(is_local_realm("0.0.0.0"));
        assert!(is_local_realm("::1"));
        assert!(is_local_realm("192.168.1.1"));
        assert!(is_local_realm("10.0.0.1"));
        assert!(is_local_realm("172.16.0.1"));
        assert!(is_local_realm("[::1]"));
        assert!(is_local_realm("127.0.0.1:5060"));

        assert!(!is_local_realm("rustpbx.com"));
        assert!(!is_local_realm("8.8.8.8"));
        assert!(!is_local_realm(""));
    }

    #[tokio::test]
    async fn test_realm_matches_logic() {
        let locator = MemoryLocator::new();
        // Both local
        assert!(realm_matches(&locator, "127.0.0.1", "localhost").await);
        assert!(realm_matches(&locator, "192.168.1.1", "10.0.0.1").await);

        // One local, one not
        assert!(!realm_matches(&locator, "127.0.0.1", "rustpbx.com").await);
        assert!(!realm_matches(&locator, "rustpbx.com", "127.0.0.1").await);

        // Both same non-local
        assert!(realm_matches(&locator, "rustpbx.com", "rustpbx.com").await);
        assert!(realm_matches(&locator, "rustpbx.com:5060", "rustpbx.com").await);

        // Different non-local
        assert!(!realm_matches(&locator, "rustpbx.com", "other.com").await);
    }

    #[tokio::test]
    async fn test_custom_realm_checker() {
        let locator = MemoryLocator::new();
        // Custom checker that treats "my-special-realm.com" as local
        locator.set_realm_checker(Arc::new(|realm| {
            let is_special = realm == "my-special-realm.com";
            let realm = realm.to_string();
            Box::pin(async move { is_special || is_local_realm(&realm) })
        }));

        let registered_uri: rsipstack::sip::Uri =
            "sip:alice@my-special-realm.com".try_into().unwrap();
        let lookup_uri: rsipstack::sip::Uri = "sip:alice@localhost".try_into().unwrap();

        locator
            .register(
                "alice",
                Some("my-special-realm.com"),
                Location {
                    aor: registered_uri.clone(),
                    expires: 3600,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let locations = locator.lookup(&lookup_uri).await.unwrap();
        assert_eq!(locations.len(), 1);
    }

    #[tokio::test]
    async fn test_uri_matches_relaxed() {
        let locator = MemoryLocator::new();
        let registered_uri: rsipstack::sip::Uri =
            "sip:3sf0hatf@eee3se8lru7o.invalid".try_into().unwrap();
        let lookup_uri: rsipstack::sip::Uri = "sip:3sf0hatf@eee3se8lru7o.invalid;transport=ws"
            .try_into()
            .unwrap();

        locator
            .register(
                "test_user",
                Some("localhost"),
                Location {
                    aor: registered_uri.clone(),
                    expires: 3600,
                    transport: Some(Transport::Ws),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let locations = locator.lookup(&lookup_uri).await.unwrap();
        assert_eq!(locations.len(), 1);

        let lookup_uri_no_transport: rsipstack::sip::Uri =
            "sip:3sf0hatf@eee3se8lru7o.invalid".try_into().unwrap();
        let locations = locator.lookup(&lookup_uri_no_transport).await.unwrap();
        assert_eq!(locations.len(), 1);
    }

    #[tokio::test]
    async fn test_lookup_with_invalid_host_but_registered_with_real_domain() {
        // JsSIP registers with Contact using random .invalid hostname
        // but the registration is stored with the real domain.
        // Lookup with .invalid should find the registration by username.
        let locator = MemoryLocator::new();
        let registered_uri: rsipstack::sip::Uri =
            "sip:test_user@real-domain.com".try_into().unwrap();
        let lookup_uri: rsipstack::sip::Uri = "sip:test_user@abcdef123456.invalid;transport=ws"
            .try_into()
            .unwrap();

        let destination = SipAddr {
            r#type: Some(Transport::Ws),
            addr: HostWithPort::try_from("192.168.1.100:5060").unwrap(),
        };

        locator
            .register(
                "test_user",
                Some("real-domain.com"),
                Location {
                    aor: registered_uri.clone(),
                    expires: 3600,
                    destination: Some(destination.clone()),
                    transport: Some(Transport::Ws),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let locations = locator.lookup(&lookup_uri).await.unwrap();
        assert_eq!(
            locations.len(),
            1,
            "should find registration via .invalid lookup"
        );
        assert_eq!(
            locations[0].destination,
            Some(destination),
            "destination should match the WebSocket connection"
        );
    }

    #[tokio::test]
    async fn dialog_target_locator_routes_registered_aor_via_home_proxy() {
        let locator = MemoryLocator::new();
        let registered_aor: rsipstack::sip::Uri =
            "sip:line@example.com;transport=ws".try_into().unwrap();
        let target_uri: rsipstack::sip::Uri =
            "sip:line@example.com:80;transport=ws".try_into().unwrap();

        let destination = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("192.168.1.10:5060").unwrap(),
        };

        let home_proxy = SipAddr {
            r#type: Some(Transport::Tcp),
            addr: HostWithPort::try_from("10.0.0.1:5060").unwrap(),
        };

        locator
            .register(
                "line",
                Some("example.com"),
                Location {
                    aor: "sip:browser@random.invalid;transport=ws"
                        .try_into()
                        .unwrap(),
                    expires: 3600,
                    destination: Some(destination.clone()),
                    home_proxy: Some(home_proxy.clone()),
                    registered_aor: Some(registered_aor),
                    last_modified: Some(Instant::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let target_locator = DialogTargetLocator::new(Arc::new(Box::new(locator)), vec![], true, None);
        let result = target_locator.locate(&target_uri).await.unwrap();
        assert_eq!(
            result, home_proxy,
            "DialogTargetLocator should route registered AOR via home_proxy"
        );
    }

    #[tokio::test]
    async fn dialog_target_locator_routes_gruu_to_registered_destination() {
        let locator = MemoryLocator::new();
        let gruu_uri: rsipstack::sip::Uri = format!("sip:gruu-user{}{}", "@", "example.test")
            .try_into()
            .unwrap();
        let destination = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("192.168.1.20:5060").unwrap(),
        };

        locator
            .register(
                "gruu-user",
                Some("example.test"),
                Location {
                    aor: format!("sip:contact{}{}", "@", "device.test")
                        .try_into()
                        .unwrap(),
                    registered_aor: Some(
                        format!("sip:gruu-user{}{}", "@", "canonical.test")
                            .try_into()
                            .unwrap(),
                    ),
                    destination: Some(destination.clone()),
                    gruu: Some(gruu_uri.to_string()),
                    expires: 3600,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let target_locator = DialogTargetLocator::new(Arc::new(Box::new(locator)), vec![], false, None);
        let result = target_locator.locate(&gruu_uri).await.unwrap();

        assert_eq!(result, destination);
    }

    #[tokio::test]
    async fn dialog_target_locator_routes_invalid_contact_via_remote_home_proxy() {
        // Cluster scenario: a WebRTC (JsSIP) client is registered on Node A
        // (remote) with a .invalid contact. Node B (local) must route the BYE
        // — whose Request-URI is the .invalid contact — to the remote
        // home_proxy (Node A), NOT to the WebSocket destination which is a
        // private socket only reachable from Node A.
        let locator = MemoryLocator::new();

        // Canonical AoR + the .invalid WebRTC contact
        let registered_aor: rsipstack::sip::Uri = "sip:bob@rustpbx.com".try_into().unwrap();
        let contact_uri: rsipstack::sip::Uri =
            "sip:bob@7s8f2k.invalid;transport=ws".try_into().unwrap();

        // WebSocket connection private to Node A (not reachable from Node B)
        let ws_destination = SipAddr {
            r#type: Some(Transport::Wss),
            addr: HostWithPort::try_from("198.51.100.10:51234").unwrap(),
        };

        // Node A's advertised SIP address (home_proxy, remote)
        let home_proxy = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("10.0.0.5:5060").unwrap(),
        };

        locator
            .register(
                "bob",
                Some("rustpbx.com"),
                Location {
                    aor: contact_uri.clone(),
                    expires: 3600,
                    destination: Some(ws_destination.clone()),
                    home_proxy: Some(home_proxy.clone()),
                    registered_aor: Some(registered_aor),
                    transport: Some(Transport::Wss),
                    supports_webrtc: true,
                    last_modified: Some(Instant::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // DialogTargetLocator running on Node B (local_addrs = Node B),
        // cluster enabled. Node A's home_proxy is NOT in local_addrs.
        let node_b = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("10.0.0.6:5060").unwrap(),
        };
        let target_locator =
            DialogTargetLocator::new(Arc::new(Box::new(locator)), vec![node_b], true, None);

        // The BYE Request-URI is the .invalid contact
        let result = target_locator.locate(&contact_uri).await.unwrap();
        assert_eq!(
            result, home_proxy,
            "DialogTargetLocator must route .invalid contact to remote home_proxy in cluster, \
             not to the remote node's private WS destination"
        );
    }

    #[tokio::test]
    async fn dialog_target_locator_local_home_proxy_with_wildcard_listener_returns_destination() {
        // 2026-11-06 PRD regression (consult_state relay self-loop): a
        // multi-homed host runs the node with a wildcard listener
        // (`0.0.0.0:35061`) while the cluster identity / home_proxy is the
        // interface form (`192.168.3.51:35061`). The weak local_addrs
        // comparison read the node's OWN registration as REMOTE and handed
        // back home_proxy — the node's own listener — so every relayed
        // in-dialog UPDATE looped to itself and died with `dialog not found`
        // on its own call layer; the consulted phone never received the
        // merge marker. With the deterministic cluster identity passed in,
        // the local decision wins and the registered destination is returned.
        let locator = MemoryLocator::new();
        let registered_aor: rsipstack::sip::Uri = "sip:1002@192.168.3.9".try_into().unwrap();
        let contact: rsipstack::sip::Uri = "sip:1002@192.168.3.51:42151".try_into().unwrap();

        let destination = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("192.168.3.51:42151").unwrap(),
        };
        let cluster_self_addr = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("192.168.3.51:35061").unwrap(),
        };

        locator
            .register(
                "1002",
                Some("192.168.3.9"),
                Location {
                    aor: contact.clone(),
                    expires: 300,
                    destination: Some(destination.clone()),
                    home_proxy: Some(cluster_self_addr.clone()),
                    registered_aor: Some(registered_aor.clone()),
                    last_modified: Some(Instant::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Wildcard listener — the interface IP (192.168.3.51) is NOT in the
        // list; the cluster identity must decide locality instead.
        let local_addrs = vec![SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("0.0.0.0:35061").unwrap(),
        }];
        let target_locator = DialogTargetLocator::new(
            Arc::new(Box::new(locator)),
            local_addrs,
            true,
            Some(cluster_self_addr.clone()),
        );

        // The relayed UPDATE's Request-URI is the registered contact form.
        let result = target_locator.locate(&contact).await.unwrap();
        assert_eq!(
            result, destination,
            "own registration must resolve to the endpoint destination, not loop via home_proxy"
        );
    }

    #[tokio::test]
    async fn dialog_target_locator_routes_canonical_aor_via_home_proxy() {
        // Regression guard: an exact canonical-AoR lookup (registered_aor == uri)
        // must route via home_proxy with NO host requirement. This is the original
        // cluster-forwarding path and must not be broken by the .invalid changes.
        let locator = MemoryLocator::new();
        let canonical_aor: rsipstack::sip::Uri = "sip:alice@rustpbx.com".try_into().unwrap();

        let destination = SipAddr {
            r#type: Some(Transport::Wss),
            addr: HostWithPort::try_from("198.51.100.10:51234").unwrap(),
        };
        let home_proxy = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("10.0.0.5:5060").unwrap(),
        };

        locator
            .register(
                "alice",
                Some("rustpbx.com"),
                Location {
                    aor: canonical_aor.clone(),
                    expires: 3600,
                    destination: Some(destination),
                    home_proxy: Some(home_proxy.clone()),
                    registered_aor: Some(canonical_aor.clone()),
                    last_modified: Some(Instant::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Node B (local); home_proxy 10.0.0.5 is remote.
        let node_b = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("10.0.0.6:5060").unwrap(),
        };
        let target_locator =
            DialogTargetLocator::new(Arc::new(Box::new(locator)), vec![node_b], true, None);

        // Lookup by canonical AoR — uri.host (rustpbx.com) != home_proxy.addr.
        let result = target_locator.locate(&canonical_aor).await.unwrap();
        assert_eq!(
            result, home_proxy,
            "canonical AoR exact match must route via home_proxy regardless of uri host"
        );
    }

    #[tokio::test]
    async fn dialog_target_locator_fallback_never_leaks_remote_destination() {
        // Fix 2 guard: even when the cluster-match predicate (Fix 1) does not
        // match — here because registered_aor is absent — the fallback must
        // still route to a remote home_proxy instead of returning the remote
        // node's private WS destination.
        let locator = MemoryLocator::new();
        let contact_uri: rsipstack::sip::Uri =
            "sip:bob@9x2k4j.invalid;transport=ws".try_into().unwrap();

        let ws_destination = SipAddr {
            r#type: Some(Transport::Wss),
            addr: HostWithPort::try_from("198.51.100.10:51234").unwrap(),
        };
        let home_proxy = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("10.0.0.5:5060").unwrap(),
        };

        locator
            .register(
                "bob",
                Some("rustpbx.com"),
                Location {
                    aor: contact_uri.clone(),
                    expires: 3600,
                    destination: Some(ws_destination),
                    home_proxy: Some(home_proxy.clone()),
                    transport: Some(Transport::Wss),
                    // registered_aor intentionally None so Fix 1 predicate
                    // cannot match, forcing the fallback (Fix 2) path.
                    last_modified: Some(Instant::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let node_b = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("10.0.0.6:5060").unwrap(),
        };
        let target_locator =
            DialogTargetLocator::new(Arc::new(Box::new(locator)), vec![node_b], true, None);

        let result = target_locator.locate(&contact_uri).await.unwrap();
        assert_eq!(
            result, home_proxy,
            "fallback must route to remote home_proxy, never leak the remote WS destination"
        );
    }

    #[tokio::test]
    async fn dialog_target_locator_routes_local_registered_aor_to_destination() {
        let locator = MemoryLocator::new();
        let uri: rsipstack::sip::Uri = "sip:alice@pbx.rustpbx.com".try_into().unwrap();

        let destination = SipAddr {
            r#type: Some(Transport::Ws),
            addr: HostWithPort::try_from("127.0.0.1:63255").unwrap(),
        };

        let home_proxy = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("10.0.0.1:5060").unwrap(),
        };

        locator
            .register(
                "alice",
                Some("pbx.rustpbx.com"),
                Location {
                    aor: "sip:abc@invalid.invalid;transport=ws".try_into().unwrap(),
                    expires: 3600,
                    destination: Some(destination.clone()),
                    home_proxy: Some(home_proxy.clone()),
                    registered_aor: Some(uri.clone()),
                    last_modified: Some(Instant::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let target_locator =
            DialogTargetLocator::new(Arc::new(Box::new(locator)), vec![home_proxy], false, None);
        let result = target_locator.locate(&uri).await.unwrap();
        assert_eq!(
            result, destination,
            "local registered AOR should be delivered to the stored device/WS destination"
        );
    }

    #[tokio::test]
    async fn dialog_target_locator_keeps_contact_destination_for_non_registered_aor() {
        let locator = MemoryLocator::new();
        let uri: rsipstack::sip::Uri = "sip:alice@rustpbx.com".try_into().unwrap();
        let registered_aor: rsipstack::sip::Uri = "sip:alice@pbx.rustpbx.com".try_into().unwrap();

        let destination = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("192.168.1.10:5060").unwrap(),
        };

        let home_proxy = SipAddr {
            r#type: Some(Transport::Tcp),
            addr: HostWithPort::try_from("10.0.0.1:5060").unwrap(),
        };

        locator
            .register(
                "alice",
                Some("rustpbx.com"),
                Location {
                    aor: uri.clone(),
                    expires: 3600,
                    destination: Some(destination.clone()),
                    home_proxy: Some(home_proxy),
                    registered_aor: Some(registered_aor),
                    last_modified: Some(Instant::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let target_locator = DialogTargetLocator::new(Arc::new(Box::new(locator)), vec![], false, None);
        let result = target_locator.locate(&uri).await.unwrap();
        assert_eq!(
            result, destination,
            "DialogTargetLocator should keep contact destination when URI is not registered AOR"
        );
    }

    #[tokio::test]
    async fn registered_wss_dialog_bye_reaches_reconnected_flow() {
        use crate::proxy::nat::NatInspector;
        use rsipstack::dialog::{
            dialog::Dialog, dialog_layer::DialogLayer, invitation::InviteOption,
        };
        use rsipstack::sip::{
            Header, Method, Response, SipMessage, StatusCode, Version, prelude::HeadersExt,
        };
        use rsipstack::transport::{SipConnection, TransportEvent, channel::ChannelConnection};
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;

        let contact: rsipstack::sip::Uri = "sip:alice@192.168.1.50:60558;transport=wss"
            .try_into()
            .unwrap();
        let old_flow = SipAddr {
            r#type: Some(Transport::Wss),
            addr: "198.51.100.10:21760".try_into().unwrap(),
        };
        let new_flow = SipAddr {
            r#type: Some(Transport::Wss),
            addr: "198.51.100.10:31760".try_into().unwrap(),
        };
        let locator: Arc<Box<dyn Locator>> = Arc::new(Box::new(MemoryLocator::new()));
        // Another terminal for this account must never receive this dialog's BYE.
        locator
            .register(
                "alice",
                Some("example.com"),
                Location {
                    aor: "sip:alice@192.168.1.50:60559;transport=wss"
                        .try_into()
                        .unwrap(),
                    registered_aor: Some("sip:alice@example.com".try_into().unwrap()),
                    destination: Some(SipAddr {
                        r#type: Some(Transport::Wss),
                        addr: "198.51.100.10:41760".try_into().unwrap(),
                    }),
                    expires: 3600,
                    last_modified: Some(Instant::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let endpoint = Arc::new(
            rsipstack::EndpointBuilder::new()
                .with_cancel_token(cancel.clone())
                .with_inspector(Box::new(NatInspector::new(true)))
                .with_target_locator(DialogTargetLocator::new(
                    locator.clone(),
                    vec![],
                    false,
                    None,
                ))
                .build(),
        );
        let serving = {
            let endpoint = endpoint.clone();
            tokio::spawn(async move { endpoint.serve().await })
        };
        let dialogs = DialogLayer::new(endpoint.inner.clone());
        let (state_tx, _state_rx) = mpsc::unbounded_channel();
        let mut dialog = None;
        let mut old_token: Option<CancellationToken> = None;
        let mut old_connection: Option<SipConnection> = None;
        let (bye_tx, mut bye_rx) = mpsc::unbounded_channel();
        let mut peers = Vec::new();

        for flow in [&old_flow, &new_flow] {
            if let (Some(token), Some(connection)) = (old_token.take(), old_connection.take()) {
                // Axum's WSS adapter cancels the old flow and removes its
                // cached connection before a replacement is registered.
                token.cancel();
                endpoint.inner.transport_layer.remove_connection(&connection);
            }
            let flow_token = cancel.child_token();
            let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
            let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded_channel();
            let connection = SipConnection::Channel(
                ChannelConnection::create_connection(
                    incoming_rx,
                    outgoing_tx,
                    flow.clone(),
                    Some(flow_token.clone()),
                )
                .await
                .unwrap(),
            );
            endpoint
                .inner
                .transport_layer
                .add_connection(connection.clone());
            old_connection = Some(connection.clone());
            let peer_connection = connection.clone();
            let peer_flow = flow.clone();
            let bye_tx = bye_tx.clone();
            peers.push(tokio::spawn(async move {
                while let Some(event) = outgoing_rx.recv().await {
                    let TransportEvent::Incoming(SipMessage::Request(request), _, _) = event else {
                        continue;
                    };
                    if request.method == Method::Ack {
                        continue;
                    }
                    if request.method == Method::Bye {
                        bye_tx.send((peer_flow.clone(), request.clone())).unwrap();
                    }
                    let mut headers: Vec<_> = request
                        .headers
                        .iter()
                        .filter(|header| {
                            matches!(
                                header,
                                Header::Via(_)
                                    | Header::From(_)
                                    | Header::CallId(_)
                                    | Header::CSeq(_)
                            )
                        })
                        .cloned()
                        .collect();
                    let to = request.to_header().unwrap().value();
                    headers.push(Header::To(if request.method == Method::Invite {
                        format!("{to};tag=phone").into()
                    } else {
                        to.to_owned().into()
                    }));
                    if request.method == Method::Invite {
                        headers.push(Header::Contact(
                            "<sip:alice@192.168.1.50:60558;transport=wss>".into(),
                        ));
                    }
                    headers.push(Header::ContentLength("0".into()));
                    incoming_tx
                        .send(TransportEvent::Incoming(
                            SipMessage::Response(Response {
                                version: Version::V2,
                                status_code: StatusCode::OK,
                                headers: headers.into(),
                                body: vec![],
                                wire_reason: None,
                            }),
                            peer_connection.clone(),
                            peer_flow.clone(),
                        ))
                        .unwrap();
                }
            }));
            locator
                .register(
                    "alice",
                    Some("example.com"),
                    Location {
                        aor: contact.clone(),
                        registered_aor: Some("sip:alice@example.com".try_into().unwrap()),
                        destination: Some(flow.clone()),
                        expires: 3600,
                        last_modified: Some(Instant::now()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            if flow == &old_flow {
                let established = tokio::time::timeout(
                    Duration::from_secs(2),
                    dialogs.do_invite(
                        InviteOption {
                            caller: "sip:pbx@127.0.0.1:5060".try_into().unwrap(),
                            callee: "sip:alice@example.com".try_into().unwrap(),
                            contact: "sip:pbx@127.0.0.1:5060".try_into().unwrap(),
                            destination: Some(old_flow.clone()),
                            call_id: Some("wss-reconnect-server-bye".into()),
                            ..Default::default()
                        },
                        state_tx.clone(),
                    ),
                )
                .await
                .expect("INVITE must finish on the original flow")
                .unwrap();
                assert_eq!(established.1.unwrap().status_code, StatusCode::OK);
                dialog = Some(Dialog::Invite(established.0));
                old_token = Some(flow_token);
            }
        }
        let result = tokio::time::timeout(Duration::from_secs(2), dialog.unwrap().hangup()).await;
        let received = bye_rx.try_recv();
        cancel.cancel();
        serving.abort();
        for peer in peers {
            peer.abort();
        }
        assert!(
            result.is_ok(),
            "BYE must finish over the replacement flow instead of dialing the stale peer address"
        );
        result.unwrap().unwrap();
        let (destination, bye) = received.expect("the reconnected phone must receive BYE");
        assert_eq!(destination, new_flow);
        assert_eq!(
            bye.uri, contact,
            "dialog target must retain the registered Contact identity"
        );
    }

    #[tokio::test]
    async fn dialog_target_locator_does_not_replace_an_unregistered_explicit_contact() {
        let locator = MemoryLocator::new();
        let registered_contact: rsipstack::sip::Uri =
            "sip:caller@192.168.2.3:62106".try_into().unwrap();
        let dialog_contact: rsipstack::sip::Uri = "sip:caller@127.0.0.1:5061".try_into().unwrap();

        let registered_destination = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("192.168.2.3:62106").unwrap(),
        };

        locator
            .register(
                "caller",
                Some("localhost"),
                Location {
                    aor: registered_contact,
                    registered_aor: Some("sip:caller@localhost".try_into().unwrap()),
                    expires: 3600,
                    destination: Some(registered_destination),
                    last_modified: Some(Instant::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let target_locator = DialogTargetLocator::new(Arc::new(Box::new(locator)), vec![], false, None);
        let result = target_locator.locate(&dialog_contact).await.unwrap();

        assert_eq!(
            result,
            SipAddr::try_from(&dialog_contact).unwrap(),
            "an explicit Contact must not be replaced by another registration for the same user"
        );
    }

    #[tokio::test]
    async fn dialog_target_locator_does_not_fold_contact_user_case() {
        let locator = MemoryLocator::new();
        let exact_contact: rsipstack::sip::Uri = "sip:Line@192.168.1.10:5060;transport=tcp"
            .try_into()
            .unwrap();
        let other_contact: rsipstack::sip::Uri = "sip:line@192.168.1.10:5060;transport=tcp"
            .try_into()
            .unwrap();
        let exact_destination = SipAddr {
            r#type: Some(Transport::Tcp),
            addr: HostWithPort::try_from("192.168.1.11:5060").unwrap(),
        };

        locator
            .register(
                "line",
                Some("localhost"),
                Location {
                    aor: exact_contact.clone(),
                    expires: 3600,
                    destination: Some(exact_destination.clone()),
                    last_modified: Some(Instant::now() - Duration::from_secs(1)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        locator
            .register(
                "line",
                Some("localhost"),
                Location {
                    aor: other_contact,
                    expires: 3600,
                    destination: Some(SipAddr {
                        r#type: Some(Transport::Tcp),
                        addr: HostWithPort::try_from("192.168.1.12:5060").unwrap(),
                    }),
                    last_modified: Some(Instant::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let target_locator = DialogTargetLocator::new(Arc::new(Box::new(locator)), vec![], false, None);
        let result = target_locator.locate(&exact_contact).await.unwrap();

        assert_eq!(
            result, exact_destination,
            "SIP Contact users are case-sensitive and must not be folded"
        );
    }

    #[test]
    fn sort_locations_prefers_home_proxy_binding() {
        let now = Instant::now();
        let aor: rsipstack::sip::Uri = "sip:alice@rustpbx.com".try_into().unwrap();

        let destination = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("192.168.1.10:5060").unwrap(),
        };

        let home_proxy = SipAddr {
            r#type: Some(Transport::Tcp),
            addr: HostWithPort::try_from("10.0.0.1:5060").unwrap(),
        };

        let with_home_proxy = Location {
            aor: aor.clone(),
            destination: Some(destination.clone()),
            home_proxy: Some(home_proxy),
            last_modified: Some(now),
            ..Default::default()
        };

        let without_home_proxy = Location {
            aor,
            destination: Some(destination),
            last_modified: Some(now - Duration::from_secs(1)),
            ..Default::default()
        };

        let sorted = sort_locations_by_recency(vec![without_home_proxy, with_home_proxy.clone()]);
        assert_eq!(sorted.len(), 1);
        assert!(
            sorted[0].home_proxy.is_some(),
            "location variant with home_proxy should be retained during dedupe"
        );
    }

    #[tokio::test]
    async fn dialog_target_locator_fallback_to_destination() {
        let locator = MemoryLocator::new();
        let uri: rsipstack::sip::Uri = "sip:bob@rustpbx.com".try_into().unwrap();

        let destination = SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort::try_from("192.168.1.20:5060").unwrap(),
        };

        locator
            .register(
                "bob",
                Some("rustpbx.com"),
                Location {
                    aor: uri.clone(),
                    expires: 3600,
                    destination: Some(destination.clone()),
                    home_proxy: None,
                    last_modified: Some(Instant::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let target_locator = DialogTargetLocator::new(Arc::new(Box::new(locator)), vec![], false, None);
        let result = target_locator.locate(&uri).await.unwrap();
        assert_eq!(
            result, destination,
            "DialogTargetLocator should fallback to destination when home_proxy is absent"
        );
    }

    #[tokio::test]
    async fn memory_locator_same_instance_id_updates_old_destination() {
        let locator = MemoryLocator::new();
        let instance_id = "urn:uuid:b8c9e0d0-1234-5678-9abc-def012345678".to_string();

        // First registration: old AoR + old destination
        let old_aor: rsipstack::sip::Uri = "sip:olduser@oldhost.invalid;transport=ws"
            .try_into()
            .unwrap();
        let old_dest = SipAddr {
            r#type: Some(Transport::Wss),
            addr: HostWithPort::try_from("192.168.1.100:443").unwrap(),
        };
        locator
            .register(
                "alice",
                Some("pbx.example.com"),
                Location {
                    aor: old_aor.clone(),
                    expires: 120,
                    destination: Some(old_dest.clone()),
                    transport: Some(Transport::Ws),
                    last_modified: Some(Instant::now()),
                    instance_id: Some(instance_id.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Second registration: new AoR (different user@host) but same instance_id
        let new_aor: rsipstack::sip::Uri = "sip:newuser@newhost.invalid;transport=ws"
            .try_into()
            .unwrap();
        let new_dest = SipAddr {
            r#type: Some(Transport::Wss),
            addr: HostWithPort::try_from("10.0.0.1:8443").unwrap(),
        };
        locator
            .register(
                "alice",
                Some("pbx.example.com"),
                Location {
                    aor: new_aor.clone(),
                    expires: 120,
                    destination: Some(new_dest),
                    transport: Some(Transport::Ws),
                    last_modified: Some(Instant::now()),
                    instance_id: Some(instance_id.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Lookup with old AoR must find the old location with updated destination
        let locations = locator.lookup(&old_aor).await.unwrap();
        assert_eq!(locations.len(), 1, "old AoR must still resolve");
        assert_eq!(
            locations[0]
                .destination
                .as_ref()
                .map(|d| d.addr.to_string()),
            Some("10.0.0.1:8443".to_string()),
            "old location's destination must be updated to new WS address"
        );

        // Lookup with new AoR must also succeed
        let locations_new = locator.lookup(&new_aor).await.unwrap();
        assert_eq!(locations_new.len(), 1, "new AoR must resolve");
        assert_eq!(
            locations_new[0]
                .destination
                .as_ref()
                .map(|d| d.addr.to_string()),
            Some("10.0.0.1:8443".to_string()),
            "new location has correct destination"
        );
    }

    /// Regression for issue #248: a multi-line ATA reusing one +sip.instance
    /// UUID across all lines must not overwrite another extension's
    /// destination. The instance-id refresh is scoped to the same
    /// username@realm identifier.
    #[tokio::test]
    async fn memory_locator_instance_id_does_not_cross_clobber_other_extension() {
        let locator = MemoryLocator::new();
        let instance_id = "urn:uuid:grandstream-shared".to_string();
        let realm = Some("pbx.example.com");

        let aor_103: rsipstack::sip::Uri = "sip:103@lan.invalid".try_into().unwrap();
        let aor_104: rsipstack::sip::Uri = "sip:104@lan.invalid".try_into().unwrap();

        locator
            .register(
                "103",
                realm,
                Location {
                    aor: aor_103.clone(),
                    expires: 120,
                    destination: Some(SipAddr {
                        r#type: Some(Transport::Udp),
                        addr: HostWithPort::try_from("192.168.10.50:6060").unwrap(),
                    }),
                    instance_id: Some(instance_id.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        locator
            .register(
                "104",
                realm,
                Location {
                    aor: aor_104.clone(),
                    expires: 120,
                    destination: Some(SipAddr {
                        r#type: Some(Transport::Udp),
                        addr: HostWithPort::try_from("192.168.10.50:6062").unwrap(),
                    }),
                    instance_id: Some(instance_id.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let loc_103 = locator.lookup(&aor_103).await.unwrap();
        assert_eq!(loc_103.len(), 1);
        assert_eq!(
            loc_103[0].destination.as_ref().map(|d| d.addr.to_string()),
            Some("192.168.10.50:6060".to_string()),
            "103 must keep its own destination (no cross-clobber)"
        );

        let loc_104 = locator.lookup(&aor_104).await.unwrap();
        assert_eq!(loc_104.len(), 1);
        assert_eq!(
            loc_104[0].destination.as_ref().map(|d| d.addr.to_string()),
            Some("192.168.10.50:6062".to_string()),
            "104 must keep its own destination"
        );
    }

    #[tokio::test]
    async fn memory_locator_same_instance_id_does_not_update_expired_location() {
        let locator = MemoryLocator::new();
        let instance_id = "urn:uuid:expired".to_string();

        let old_aor: rsipstack::sip::Uri = "sip:olduser@oldhost.invalid;transport=ws"
            .try_into()
            .unwrap();
        let old_dest = SipAddr {
            r#type: Some(Transport::Wss),
            addr: HostWithPort::try_from("192.168.1.100:443").unwrap(),
        };
        locator
            .register(
                "alice",
                Some("pbx.example.com"),
                Location {
                    aor: old_aor.clone(),
                    expires: 0, // immediately expired
                    destination: Some(old_dest.clone()),
                    transport: Some(Transport::Ws),
                    last_modified: Some(Instant::now()),
                    instance_id: Some(instance_id.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let new_aor: rsipstack::sip::Uri = "sip:newuser@newhost.invalid;transport=ws"
            .try_into()
            .unwrap();
        let new_dest = SipAddr {
            r#type: Some(Transport::Wss),
            addr: HostWithPort::try_from("10.0.0.1:8443").unwrap(),
        };
        locator
            .register(
                "alice",
                Some("pbx.example.com"),
                Location {
                    aor: new_aor.clone(),
                    expires: 120,
                    destination: Some(new_dest),
                    transport: Some(Transport::Ws),
                    last_modified: Some(Instant::now()),
                    instance_id: Some(instance_id.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Old entry should have been removed (expired or overwritten) — no match
        let locations = locator.lookup(&old_aor).await.unwrap();
        assert!(locations.is_empty(), "expired old AoR should not be found");
    }

    // ── reachability-refined remaining-binding judgment (2026-11-26) ────

    fn ws_dest(port: u16) -> SipAddr {
        SipAddr {
            r#type: Some(Transport::Ws),
            addr: HostWithPort {
                host: "192.0.2.10".try_into().unwrap(),
                port: Some(port.into()),
            },
        }
    }

    fn self_home_addr() -> SipAddr {
        SipAddr {
            r#type: Some(Transport::Udp),
            addr: HostWithPort {
                host: "198.51.100.1".try_into().unwrap(),
                port: Some(5060.into()),
            },
        }
    }

    fn alice_binding(dest_port: u16, home: Option<SipAddr>) -> Location {
        Location {
            aor: "sip:alice@pbx.example.com".parse().unwrap(),
            expires: 3600,
            destination: Some(ws_dest(dest_port)),
            transport: Some(Transport::Ws),
            last_modified: Some(Instant::now()),
            registered_username: Some("alice".to_string()),
            registered_realm: Some("pbx.example.com".to_string()),
            registered_aor: Some("sip:alice@pbx.example.com".parse().unwrap()),
            home_proxy: home,
            ..Default::default()
        }
    }

    fn oracle_all(value: bool) -> StreamBindingLiveness {
        StreamBindingLiveness::with_oracle(Arc::new(move |_addr: &SipAddr| Some(value)))
    }

    fn realm() -> Option<&'static str> {
        Some("pbx.example.com")
    }

    /// 陈娅 2026-11-26: after the explicit logout removed its own Contact,
    /// the only remaining binding rode a WebSocket whose connection was
    /// already gone (it was renewed seconds before dying, so the row lingers
    /// until its TTL). The remaining-bindings judgment must treat it as dead
    /// and let the `Unregistered` event fire instead of suppressing the
    /// logout — otherwise the CC business state and the login interval
    /// behind `agent_unregistered` stay open until the next login.
    #[tokio::test]
    async fn logout_fires_when_the_only_remaining_binding_rides_a_dead_connection() {
        let locator = MemoryLocator::new();
        let logged_out = alice_binding(50701, Some(self_home_addr()));
        let stale_sibling = alice_binding(50679, Some(self_home_addr()));
        locator
            .register("alice", realm(), logged_out.clone())
            .await
            .unwrap();
        locator
            .register("alice", realm(), stale_sibling.clone())
            .await
            .unwrap();

        let offline = locations_without_active_bindings_with_stream_liveness(
            &locator,
            vec![logged_out],
            &oracle_all(false),
            Some(&self_home_addr()),
        )
        .await;
        assert_eq!(
            offline.len(),
            1,
            "the dead sibling must not keep the user registered"
        );
        // The judgment never touches the store: the stale row is still there
        // (its removal belongs to the sweep / strict close handler).
        assert!(
            locator
                .has_active_bindings("alice", realm())
                .await
                .unwrap()
        );
    }

    /// The mirror image: a LIVE sibling (the replacement registered from a
    /// new socket, or a delayed unregister observation) keeps the user
    /// registered — the logout of one Contact must not end the login.
    #[tokio::test]
    async fn logout_is_suppressed_while_a_siblings_connection_is_live() {
        let locator = MemoryLocator::new();
        let logged_out = alice_binding(50701, Some(self_home_addr()));
        let live_sibling = alice_binding(50999, Some(self_home_addr()));
        locator
            .register("alice", realm(), logged_out.clone())
            .await
            .unwrap();
        locator
            .register("alice", realm(), live_sibling)
            .await
            .unwrap();

        let offline = locations_without_active_bindings_with_stream_liveness(
            &locator,
            vec![logged_out],
            &oracle_all(true),
            Some(&self_home_addr()),
        )
        .await;
        assert!(offline.is_empty(), "a live sibling keeps the login alive");
    }

    /// Peer-homed bindings are their node's to judge: this node's connection
    /// table knows nothing about them, so they always count as alive.
    #[tokio::test]
    async fn peer_homed_siblings_are_never_judged_dead_here() {
        let locator = MemoryLocator::new();
        let logged_out = alice_binding(50701, Some(self_home_addr()));
        let peer_homed = alice_binding(50888, Some(ws_dest(1)));
        locator
            .register("alice", realm(), logged_out.clone())
            .await
            .unwrap();
        locator
            .register("alice", realm(), peer_homed)
            .await
            .unwrap();

        let offline = locations_without_active_bindings_with_stream_liveness(
            &locator,
            vec![logged_out],
            &oracle_all(false),
            Some(&self_home_addr()),
        )
        .await;
        assert!(offline.is_empty(), "peer-homed bindings stay their node's to judge");
    }

    /// UDP has no per-client connection to judge reachability from — fail
    /// open to alive and let the TTL sweep handle it.
    #[tokio::test]
    async fn udp_siblings_fail_open_to_alive() {
        let locator = MemoryLocator::new();
        let logged_out = alice_binding(50701, Some(self_home_addr()));
        let mut udp_sibling = alice_binding(5060, Some(self_home_addr()));
        udp_sibling.transport = Some(Transport::Udp);
        udp_sibling.destination = Some(SipAddr {
            r#type: Some(Transport::Udp),
            addr: udp_sibling.destination.unwrap().addr,
        });
        locator
            .register("alice", realm(), logged_out.clone())
            .await
            .unwrap();
        locator
            .register("alice", realm(), udp_sibling)
            .await
            .unwrap();

        let offline = locations_without_active_bindings_with_stream_liveness(
            &locator,
            vec![logged_out],
            &oracle_all(false),
            Some(&self_home_addr()),
        )
        .await;
        assert!(offline.is_empty(), "UDP bindings cannot be judged here");
    }

    /// `lock_active_registrations` lists only the live bindings, newest
    /// first, and pins the node's locator-event lock for the snapshot's
    /// lifetime (the operation it authorizes must not race a close handler).
    #[tokio::test]
    async fn lock_active_registrations_pins_the_event_lock_and_lists_live_bindings() {
        let locator = MemoryLocator::new();
        let lock: LocatorEventLock = Arc::new(tokio::sync::Mutex::new(()));
        // Distinct devices: the memory locator keys a binding by AoR unless
        // the Contact carries an instance id.
        let mut older = alice_binding(50679, Some(self_home_addr()));
        older.instance_id = Some("urn:uuid:older".into());
        let mut newer = alice_binding(50701, Some(self_home_addr()));
        newer.instance_id = Some("urn:uuid:newer".into());
        newer.last_modified = Some(Instant::now());
        let mut expired = alice_binding(5060, Some(self_home_addr()));
        expired.instance_id = Some("urn:uuid:expired".into());
        expired.expires = 1;
        expired.last_modified = Some(Instant::now() - Duration::from_secs(3600));
        locator.register("alice", realm(), older).await.unwrap();
        locator.register("alice", realm(), newer).await.unwrap();
        locator.register("alice", realm(), expired).await.unwrap();

        let snapshot = locator
            .lock_active_registrations("alice", realm(), &lock)
            .await
            .unwrap();
        assert_eq!(snapshot.bindings.len(), 2, "only the live bindings");
        assert!(lock.try_lock().is_err(), "held while the snapshot lives");
        drop(snapshot);
        assert!(lock.try_lock().is_ok(), "released with the snapshot");
    }

    /// The strict removal: with the connection provably dead, even a binding
    /// renewed inside the grace window goes — that is what closes the gap a
    /// stale sibling leaves behind. The grace-protected removal keeps it.
    #[tokio::test]
    async fn strict_close_removes_a_fresh_binding_the_grace_keeps() {
        let locator = MemoryLocator::new();
        let fresh = alice_binding(50679, Some(self_home_addr()));
        locator.register("alice", realm(), fresh).await.unwrap();
        let dest = ws_dest(50679);

        // Grace-protected: the row was just touched, nothing removed.
        let kept = locator.unregister_with_address(&dest).await.unwrap();
        assert!(kept.is_none(), "the grace spares the fresh row");
        assert!(locator.lookup(&"sip:alice@pbx.example.com".parse().unwrap()).await.unwrap().len() == 1);

        // Strict: the address has no live connection — freshness cannot
        // belong to a reconnect.
        let removed = locator.unregister_with_address_now(&dest).await.unwrap();
        assert_eq!(removed.map(|r| r.len()), Some(1));
        assert!(
            locator
                .lookup(&"sip:alice@pbx.example.com".parse().unwrap())
                .await
                .unwrap()
                .is_empty()
        );
    }
}
