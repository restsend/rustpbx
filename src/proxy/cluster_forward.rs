//! Cluster command forwarding with session-registry routing.
//!
//! When a console/cc control request arrives on a node that does not host the
//! target session, the request must reach the owning node. The
//! [`SessionRegistry`](crate::call::runtime::SessionRegistry) answers
//! "which node owns call X"; this module turns that answer into a targeted
//! HTTP forward to the owner's AMI cluster endpoint, with a fan-out to all
//! peers as the fallback (e.g. when the registry record is missing because
//! the owning node crashed and the call was re-homed).

use crate::call::runtime::{RegistryError, SessionInfo, SessionRegistryRef};
use crate::config::ClusterPeer;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Timeout for a single peer HTTP forward.
const CLUSTER_FORWARD_TIMEOUT_SECS: u64 = 5;

/// Duration form of the historical forward budget (call commands, session
/// ops, cc owner forwards — consumers without their own caller-side clock).
pub const CLUSTER_FORWARD_TIMEOUT: Duration = Duration::from_secs(5);
/// The forwarded userdata budget: the production caller gives the whole
/// route three seconds (A060/A062), so single-cast plus a possible fan-out
/// must fit inside that neighborhood — a forward budget larger than the
/// caller's timeout produced "timed out, result unknown" writes.
pub(crate) const USERDATA_FORWARD_TIMEOUT: Duration = Duration::from_millis(1500);

/// TTL of the forwarding path's session-registry read cache: bounds the
/// staleness window of a cached owner (calls never migrate, so the window
/// only matters for a row removed and an id re-created within it).
pub(crate) const REGISTRY_CACHE_TTL: Duration = Duration::from_secs(5);
/// LRU capacity of the same cache (H4.2: bounded; 8192 rows × a few hundred
/// bytes is a rounding error next to the call meta store).
pub(crate) const REGISTRY_CACHE_CAPACITY: usize = 8192;

/// The AMI cluster base path for a peer (scheme://host:port/path-prefix).
pub fn peer_ami_base(peer: &ClusterPeer, ami_path: &str) -> String {
    format!("http://{}:{}{}", peer.addr, peer.ami_port, ami_path)
}

/// Find the peer matching a registry `node_id` (`"addr:sip_port"`).
fn peer_for_node_id<'a>(peers: &'a [ClusterPeer], node_id: &str) -> Option<&'a ClusterPeer> {
    peers
        .iter()
        .find(|p| node_id == format!("{}:{}", p.addr, p.sip_port) || node_id == p.addr)
}

/// Issue a JSON request to one peer's AMI cluster endpoint.
///
/// ANY HTTP status is an answer — a 404 from the registry-named owner is the
/// final "not found", and the single-cast must see it (the shared
/// `execute_request` turns every non-2xx into an error, which would read as
/// "no answer" and send the lookup into the peer-probing fan-out exactly
/// when a call is ending). Only transport failures, timeouts and
/// unparseable bodies count as "no answer".
pub async fn forward_json(
    client: &reqwest::Client,
    url: &str,
    method: reqwest::Method,
    body: Option<&serde_json::Value>,
) -> Option<(reqwest::StatusCode, serde_json::Value)> {
    forward_json_with_timeout(
        client,
        url,
        method,
        body,
        Duration::from_secs(CLUSTER_FORWARD_TIMEOUT_SECS),
    )
    .await
}

/// [`forward_json`] with an explicit budget. The owner-routed path passes a
/// budget that fits inside ITS caller's timeout (userdata: the production
/// caller gives up at three seconds — a forward budget larger than that
/// produced "timed out, result unknown" writes, review A062); every other
/// consumer keeps the historical five seconds.
pub(crate) async fn forward_json_with_timeout(
    client: &reqwest::Client,
    url: &str,
    method: reqwest::Method,
    body: Option<&serde_json::Value>,
    timeout: Duration,
) -> Option<(reqwest::StatusCode, serde_json::Value)> {
    let req = match method {
        reqwest::Method::GET => client.get(url),
        _ => {
            let mut r = client.request(method.clone(), url);
            if let Some(b) = body {
                r = r.json(b);
            }
            r
        }
    };
    let answer = async {
        let resp = req.send().await.ok()?;
        let status = resp.status();
        let parsed = crate::http_util::read_body_with_timeout(timeout, resp.json())
            .await
            .ok()?;
        Some((status, parsed))
    };
    tokio::time::timeout(timeout, answer)
        .await
        .ok()
        .flatten()
}

/// Cross-node REFER-Replaces takeover: ask every peer for the transfer
/// TARGET's real dialog (the dialog the target UA actually holds).
///
/// When the replaced session's target leg is a cluster hop
/// (`TransferTargetDialog::remote_registered`), the hop dialog this node
/// sees is NOT what the target UA holds — the peer node's cluster child
/// owns the true target-facing dialog and must stamp the RFC 3891 Replaces
/// with it. Each peer scans its own sessions (`QueryTransferTargetDialog`
/// filtered to the same root session id and to non-hop legs) and either
/// answers 200 with the dialog or 404. First winning answer wins; all
/// peers failing (or no peers) returns `None` and the caller falls back to
/// the local hop-dialog stamp (the cascade room fallback still completes
/// the transfer).
/// Peer-side acceptance rule for a scanned dialog answer (shared by the
/// terminal `cluster/query_transfer_target_dialog` handler and the asking
/// side): a HOP dialog would loop the stamp back to its own node, and a
/// different logical call must never answer for this one.
pub fn accepts_peer_transfer_target_dialog(
    info: &crate::call::domain::TransferTargetDialog,
    root_session_id: &str,
) -> bool {
    // endpoint_matched: a callee-fallback answer names whichever leg the
    // reporting session happens to have (production 2026-11-15: the queue
    // call on the same logical root answered with the TRANSFEROR's dialog
    // for a query about the transfer target).
    info.endpoint_matched
        && !info.remote_registered
        && (root_session_id.is_empty() || info.root_session_id == root_session_id)
}

/// Choose the Replaces stamp source for the REFER-Replaces takeover.
///
/// - Same-node target (`remote_registered == false`): the local answer is
///   the dialog the target UA holds — use it verbatim.
/// - Cluster hop (`remote_registered == true`): the local answer is the
///   call↔peer HOP dialog, which can never match at the target UA — only a
///   cross-node peer answer (the real target-facing dialog) qualifies; with
///   no peer answer, fall back to the local hop stamp (the relayed REFER
///   watchdog / room cascade still completes the transfer).
/// - No local resolution at all: `None` (the caller stamps the REFER's
///   original Replaces verbatim).
pub fn resolve_transfer_target_stamp(
    local: Option<crate::call::domain::TransferTargetDialog>,
    peer: Option<crate::call::domain::TransferTargetDialog>,
) -> Option<crate::call::domain::TransferTargetDialog> {
    match &local {
        Some(info) if info.remote_registered => peer.or(local),
        _ => local,
    }
}

pub async fn query_transfer_target_dialog_on_peers(
    client: &reqwest::Client,
    peers: &[ClusterPeer],
    ami_path: &str,
    root_session_id: &str,
    target_user: &str,
    self_ident: Option<&str>,
) -> Option<crate::call::domain::TransferTargetDialog> {
    // `self_ident` is this node's registry id (`addr:sip_port`); a peer entry
    // pointing back at THIS node would answer from the local terminal
    // handler — whose session pool includes the replaced call's OWN sessions
    // (poison: the queue call answers with the transferor's dialog).
    let peers: Vec<&ClusterPeer> = peers
        .iter()
        .filter(|p| {
            let node_id = format!("{}:{}", p.addr, p.sip_port);
            self_ident.map(|s| s != node_id).unwrap_or(true)
        })
        .collect();
    if peers.is_empty() {
        return None;
    }
    let body = serde_json::json!({
        "root_session_id": root_session_id,
        "target_user": target_user,
    });
    for peer in peers {
        let url = format!(
            "{}/cluster/query_transfer_target_dialog",
            peer_ami_base(peer, ami_path)
        );
        let Some((status, value)) = forward_json(
            client,
            &url,
            reqwest::Method::POST,
            Some(&body),
        )
        .await
        else {
            continue;
        };
        if !status.is_success() {
            continue;
        }
        let dialog = serde_json::from_value::<crate::call::domain::TransferTargetDialog>(
            value.get("dialog").cloned().unwrap_or(serde_json::Value::Null),
        )
        .ok();
        if let Some(dialog) = dialog {
            // A peer must never answer with a hop dialog of its own (that
            // would loop the stamp), nor with another call's dialog.
            if accepts_peer_transfer_target_dialog(&dialog, root_session_id) {
                return Some(dialog);
            }
        }
    }
    None
}

/// Dispatch a call command cluster-wide.
///
/// Forward raw in-dialog SIP (BYE/INFO/…) to the dialog owner when this node
/// has no matching dialog. Body is the serialized SIP request bytes / text.
pub async fn dispatch_indialog_sip(
    registry: &SessionRegistryRef,
    peers: &[ClusterPeer],
    ami_path: &str,
    client: &reqwest::Client,
    dialog_call_id: &str,
    sip_message: &str,
) -> Option<(reqwest::StatusCode, serde_json::Value)> {
    if peers.is_empty() {
        return None;
    }
    let owner = registry.lookup_owner(dialog_call_id).await?;
    let peer = peer_for_node_id(peers, &owner)?;
    let url = format!("{}/cluster/forward_sip", peer_ami_base(peer, ami_path));
    let body = serde_json::json!({
        "dialog_call_id": dialog_call_id,
        "message": sip_message,
    });
    forward_json(client, &url, reqwest::Method::POST, Some(&body)).await
}

/// Result of asking the session registry where a call lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerLocation {
    /// The registry has no record of the call — it does not exist anywhere.
    Unknown,
    /// The registry backend could not be queried (DB outage).  Callers must
    /// NOT degrade this into "call not found": the call may be alive on a
    /// peer whose record cannot be read right now.
    Unavailable(String),
    /// `node_id` of the node hosting the call.
    Found(String),
}

/// Ask the registry which node hosts `call_id`.
pub async fn locate_owner(registry: &SessionRegistryRef, call_id: &str) -> OwnerLocation {
    match registry.lookup_owner_checked(call_id).await {
        Ok(Some(node)) => OwnerLocation::Found(node),
        Ok(None) => OwnerLocation::Unknown,
        Err(e) => OwnerLocation::Unavailable(e.to_string()),
    }
}

/// Server-scoped read cache in front of the session registry, consulted by
/// [`routed_op_on_owner`] — every owner-routed forward used to pay one (on a
/// clean miss historically two) shared-MySQL point queries, and the forwarded
/// userdata path sits behind a caller budget of three seconds (production
/// review A060/A062: successful forwarded reads measured at 1.1-1.3s).
///
/// Correctness rests on two invariants of this codebase:
/// - **calls never migrate between nodes** — a cached owner is the owner for
///   the row's whole lifetime, so a stale hit routes to a node that either
///   hosts the call (fine) or answers 404, which the single-cast passes
///   through as the final answer (see the owner-404 contract below).
/// - **positive entries only** — a miss is never cached, so a row created
///   after an earlier miss is visible on the next lookup without waiting
///   out the TTL; a row removed by `unregister` on the owning node is
///   dropped from THAT node's cache by write-through, and other nodes'
///   stale entries are bounded by the TTL (their next forward gets the
///   owner's own 404).
///
/// Bounded per H4.2: LRU capacity 8192, lazy TTL expiry, no global static —
/// the cache lives on the server instance (`SipServerInner.forward_registry`)
/// and wraps whatever backend was configured.
pub struct CachingSessionRegistry {
    inner: SessionRegistryRef,
    ttl: Duration,
    capacity: usize,
    entries: parking_lot::Mutex<HashMap<String, CachedRow>>,
}

#[derive(Clone)]
struct CachedRow {
    cached_at: Instant,
    last_access: Instant,
    /// Full row from `lookup_checked` — absent until that method ran (an
    /// owner-only lookup fills `owner` alone).
    info: Option<crate::call::runtime::SessionInfo>,
    /// Owner node id, valid whenever the row is known to exist.
    owner: Option<String>,
}

impl CachingSessionRegistry {
    pub fn new(inner: SessionRegistryRef, ttl: Duration, capacity: usize) -> SessionRegistryRef {
        Arc::new(Self {
            inner,
            ttl,
            capacity,
            entries: parking_lot::Mutex::new(HashMap::new()),
        })
    }

    /// Fresh entry for `call_id`, if any — refreshing its last-access stamp
    /// (the LRU order) under the lock.
    fn fresh(&self, call_id: &str) -> Option<CachedRow> {
        let mut entries = self.entries.lock();
        let now = Instant::now();
        let entry = entries.get_mut(call_id)?;
        if now.duration_since(entry.cached_at) >= self.ttl {
            entries.remove(call_id);
            return None;
        }
        entry.last_access = now;
        Some(entry.clone())
    }

    fn store(&self, call_id: &str, info: Option<SessionInfo>, owner: Option<String>) {
        let mut entries = self.entries.lock();
        let now = Instant::now();
        // A live entry merges the just-confirmed half and keeps its stamp
        // (a second half arriving does not extend the row's proven
        // liveness); anything else is a fresh insert.
        let merged = match entries.get_mut(call_id) {
            Some(slot) if now.duration_since(slot.cached_at) < self.ttl => {
                slot.last_access = now;
                if info.is_some() {
                    slot.info = info.clone();
                }
                if owner.is_some() {
                    slot.owner = owner.clone();
                }
                true
            }
            _ => false,
        };
        if !merged {
            entries.insert(
                call_id.to_string(),
                CachedRow {
                    cached_at: now,
                    last_access: now,
                    info,
                    owner,
                },
            );
        }
        while entries.len() > self.capacity {
            // Over capacity: drop the least recently used entry. The scan is
            // O(n) over 8192 entries worst case and only runs on the insert
            // that crossed the bound.
            let oldest = entries
                .iter()
                .min_by_key(|(_, row)| row.last_access)
                .map(|(key, _)| key.clone());
            match oldest {
                Some(key) => {
                    entries.remove(&key);
                }
                None => break,
            }
        }
    }

    fn invalidate(&self, call_id: &str) {
        self.entries.lock().remove(call_id);
    }
}

#[async_trait::async_trait]
impl crate::call::runtime::SessionRegistry for CachingSessionRegistry {
    async fn register(&self, info: &SessionInfo) -> Result<(), RegistryError> {
        self.inner.register(info).await?;
        // Write-through: this node just wrote the row — its own cache may as
        // well hold the truth it produced.
        self.store(&info.call_id, Some(info.clone()), Some(info.node_id.clone()));
        Ok(())
    }

    async fn claim(&self, info: &SessionInfo) -> Result<bool, RegistryError> {
        let claimed = self.inner.claim(info).await?;
        if claimed {
            self.store(&info.call_id, Some(info.clone()), Some(info.node_id.clone()));
        } else {
            // The row exists owned by someone else — our cache must not
            // shadow the winner's row.
            self.invalidate(&info.call_id);
        }
        Ok(claimed)
    }

    async fn unregister(&self, info: &SessionInfo) -> Result<(), RegistryError> {
        self.inner.unregister(info).await?;
        self.invalidate(&info.call_id);
        Ok(())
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

    async fn lookup_owner_checked(
        &self,
        call_id: &str,
    ) -> Result<Option<String>, RegistryError> {
        if let Some(row) = self.fresh(call_id)
            && let Some(owner) = row.owner
        {
            metrics::counter!("session_registry_cache_hits_total").increment(1);
            return Ok(Some(owner));
        }
        metrics::counter!("session_registry_cache_misses_total").increment(1);
        let started = Instant::now();
        let owner = self.inner.lookup_owner_checked(call_id).await;
        if let Ok(Some(owner)) = &owner {
            metrics::histogram!("session_registry_db_lookup_latency_secs")
                .record(started.elapsed().as_secs_f64());
            self.store(call_id, None, Some(owner.clone()));
        }
        owner
    }

    async fn lookup(&self, call_id: &str) -> Option<SessionInfo> {
        self.inner.lookup(call_id).await
    }

    async fn lookup_checked(&self, call_id: &str) -> Result<Option<SessionInfo>, RegistryError> {
        if let Some(row) = self.fresh(call_id)
            && let Some(info) = row.info
        {
            metrics::counter!("session_registry_cache_hits_total").increment(1);
            return Ok(Some(info));
        }
        metrics::counter!("session_registry_cache_misses_total").increment(1);
        let started = Instant::now();
        let info = self.inner.lookup_checked(call_id).await;
        if let Ok(Some(found)) = &info {
            metrics::histogram!("session_registry_db_lookup_latency_secs")
                .record(started.elapsed().as_secs_f64());
            self.store(
                call_id,
                Some(found.clone()),
                Some(found.node_id.clone()),
            );
        }
        info
    }
}

/// Outcome of an operation routed to the session's owner node.
#[derive(Debug)]
pub enum OwnerOpOutcome {
    /// The registry says THIS node hosts the session — apply locally (the
    /// local apply is the loop terminator; if the record is stale the local
    /// apply simply answers 404).
    ApplyLocally,
    /// The owner node answered — pass the (status, body) through.
    Applied(reqwest::StatusCode, serde_json::Value),
    /// The registry has no record of the call AND one bounded fan-out round
    /// over the peers found no node hosting it — the call does not exist
    /// anywhere.
    UnknownCall,
    /// The registry backend failed: the owner's location is unknowable right
    /// now.  Retryable — the call may well be alive on a peer.
    RegistryUnavailable(String),
    /// The owner was resolved but could not be reached (no answer within the
    /// forward timeout, or no peer matched its node id). A 404 from the owner
    /// is NOT this outcome: it passes through as the final answer.
    OwnerUnreachable,
}

// ── Owner-routed operation contract ────────────────────────────────────────
//
// CONTRACT: every operation that touches session-scoped state (user_data,
// call vars, per-session commands, …) MUST execute on the node that hosts the
// session.  Entry points either apply locally (session hosted here), or
// locate the owner via the session registry and single-cast to that node's
// TERMINAL `cluster/*` endpoint — which applies locally and never
// re-resolves (invariant: a forwarded request cannot loop).  A locate
// failure must surface as a retryable error (503), never as a misleading
// local "call not found".
//
// Routed entry points: userdata set/get, call-var set/get, console call
// commands.  Known NOT routed (by design, fail loud on the wrong node):
// attach, list_calls, session/call resume (node-local event cache).

/// An operation that can be routed to the node hosting its session.
pub trait OwnerRoutedOp {
    /// Terminal AMI-cluster relative path on the owner node (may embed the
    /// session id).
    fn relative_path(&self, session_id: &str) -> String;
    /// HTTP method for the terminal endpoint.
    fn method(&self) -> reqwest::Method {
        reqwest::Method::POST
    }
    /// Whether this operation is read-only and safe to probe remaining peers
    /// after a single-cast transport failure.
    fn is_read_only(&self) -> bool {
        self.method() == reqwest::Method::GET
    }
    /// Wire body for the terminal endpoint.
    fn body(&self, session_id: &str) -> serde_json::Value;
}

/// The userdata operation to execute on the owner node.
#[derive(Debug, Clone)]
pub enum UserdataOp {
    Set(serde_json::Value),
    Get,
}

impl OwnerRoutedOp for UserdataOp {
    fn relative_path(&self, _session_id: &str) -> String {
        match self {
            UserdataOp::Set(_) => "cluster/set_userdata".to_string(),
            UserdataOp::Get => "cluster/get_userdata".to_string(),
        }
    }

    fn is_read_only(&self) -> bool {
        matches!(self, UserdataOp::Get)
    }

    fn body(&self, session_id: &str) -> serde_json::Value {
        match self {
            UserdataOp::Set(data) => serde_json::json!({ "session_id": session_id, "data": data }),
            UserdataOp::Get => serde_json::json!({ "session_id": session_id }),
        }
    }
}

/// Console "show call" — fetches the session snapshot from the owner node.
#[derive(Debug, Clone)]
pub struct ShowSessionOp;

impl OwnerRoutedOp for ShowSessionOp {
    fn relative_path(&self, session_id: &str) -> String {
        format!("cluster/show_session/{session_id}")
    }

    fn method(&self) -> reqwest::Method {
        reqwest::Method::GET
    }

    fn body(&self, _session_id: &str) -> serde_json::Value {
        serde_json::json!({})
    }
}

/// An RWI command routed to the node hosting its session — THE generic
/// envelope for the command plane.  The wire body matches the terminal
/// `/cluster/session_op` endpoint (`ami.rs`): `{session_id, command, hops}`;
/// `hops: 1` is stamped by the router and is a forwarding-loop canary (the
/// terminal rejects anything above 1).
#[derive(Debug, Clone)]
pub struct RwiCommandOp {
    /// The command, serialized in the `RwiCommandPayload` wire format
    /// (`{"action": …, "params": …}`).
    pub command: serde_json::Value,
}

/// Wire envelope of `/cluster/session_op` (terminal side).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionOpEnvelope {
    pub session_id: String,
    /// `RwiCommandPayload` JSON (`{"action": …, "params": …}`).
    pub command: serde_json::Value,
    /// Forwarding-loop canary: stamped to 1 by the router; the terminal
    /// rejects anything above 1 with a 500.
    #[serde(default)]
    pub hops: u8,
}

impl OwnerRoutedOp for RwiCommandOp {
    fn relative_path(&self, _session_id: &str) -> String {
        "cluster/session_op".to_string()
    }

    fn body(&self, session_id: &str) -> serde_json::Value {
        serde_json::json!({
            "session_id": session_id,
            "command": self.command,
            "hops": 1,
        })
    }
}

/// A console call command to execute on the owner node (wire shape consumed
/// by the owner's terminal `/cluster/dispatch_command`).
#[derive(Debug, Clone)]
pub struct ConsoleCommandOp {
    pub payload: serde_json::Value,
}

impl OwnerRoutedOp for ConsoleCommandOp {
    fn relative_path(&self, _session_id: &str) -> String {
        "cluster/dispatch_command".to_string()
    }

    fn body(&self, session_id: &str) -> serde_json::Value {
        serde_json::json!({ "session_id": session_id, "payload": self.payload })
    }
}

/// Locate the session's owner and execute `op` there (see the contract above).
///
/// Loop-safety invariants (keep all four):
/// 1. **Single hop** — only entry points (REST handler, RWI command
///    processor) call this.  The terminal `cluster/*` endpoints apply
///    locally and never re-resolve, so a forwarded request always
///    terminates.
/// 2. **No self-forward** — when the registry resolves the owner to this
///    node (`self_node_id`), returns [`OwnerOpOutcome::ApplyLocally`] instead
///    of HTTP-calling ourselves.  The local apply terminates: success, or a
///    plain 404 when the registry record was stale.
/// 3. **Replication never loops** — the owner's `user_data_sync` hook
///    broadcasts to peers, and peers apply via `apply_remote_user_data`
///    which neither re-broadcasts nor emits events.
/// 4. **Bounded fallback** — every fan-out below is a fixed single round over
///    the configured peer list, never recursive.  This applies both when the
///    registry resolved a stale/unmatched owner AND when the registry has no
///    record at all (see `OwnerLocation::Unknown`): a recordless registry
///    (per-node sqlite backend, noop, or an expired row) must never stop an
///    operation that a peer could still apply — historically this is how
///    cluster command routing worked before the registry existed
///    (`forward_command_to_peers`).
pub async fn routed_op_on_owner(
    registry: &SessionRegistryRef,
    peers: &[ClusterPeer],
    self_node_id: Option<&str>,
    ami_path: &str,
    client: &reqwest::Client,
    session_id: &str,
    op: &impl OwnerRoutedOp,
    forward_timeout: Duration,
) -> OwnerOpOutcome {
    if peers.is_empty() {
        // No peers → nothing to locate; the caller applies locally.
        return OwnerOpOutcome::UnknownCall;
    }

    // The route shares ONE deadline (review §4.1): the registry lookup, the
    // request, the full response body, the retry and the probing round are
    // all bounded by it — a per-request budget let the fan-out chain a
    // second full wait behind the first, landing outside the caller's own
    // timeout (perf review A060/A062).
    let deadline = tokio::time::Instant::now() + forward_timeout;
    let remaining = move || {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            Duration::from_millis(0)
        } else {
            deadline - now
        }
    };

    // Prefer the canonical session id when handed a dialog Call-ID alias, and
    // take the owner from the same registry row: one read on the hit path.
    // A clean miss is FINAL (`call_id` is the primary key; alias rows live
    // in the same key space). A backend ERROR retries the SAME full-row
    // read — the retry must land on the canonical id when the row is an
    // alias (forwarding the caller's alias id would 404 on the owner).
    let (forward_id, location) = match tokio::time::timeout(remaining(), async {
        registry.lookup_checked(session_id).await
    })
    .await
    {
        Ok(Ok(Some(info))) => (
            info.canonical_session_id().to_string(),
            OwnerLocation::Found(info.node_id.clone()),
        ),
        // A clean miss is FINAL: `call_id` is the table's primary key and
        // dialog-alias rows live in the same key space, so a repeated read
        // could only repeat the miss. It used to run on every request for
        // an ended call — the exact profile of the production read
        // timeouts (perf review A060/A062). Only a backend ERROR retries
        // the full-row read (one immediate retry; the retry must surface
        // the canonical id when the row is an alias).
        Ok(Ok(None)) => (session_id.to_string(), OwnerLocation::Unknown),
        Ok(Err(_)) => {
            // The retry repeats the FULL-ROW read: when it lands on an
            // alias row the caller needs the CANONICAL session id as the
            // forwarded id (the owner resolves rows by canonical key —
            // forwarding the caller's alias id would 404 there).
            let retried = tokio::time::timeout(remaining(), async {
                registry.lookup_checked(session_id).await
            })
            .await;
            match retried {
                Ok(Ok(Some(info))) => (
                    info.canonical_session_id().to_string(),
                    OwnerLocation::Found(info.node_id.clone()),
                ),
                Ok(Ok(None)) => (session_id.to_string(), OwnerLocation::Unknown),
                Ok(Err(e)) => (
                    session_id.to_string(),
                    OwnerLocation::Unavailable(e.to_string()),
                ),
                Err(_) => (
                    session_id.to_string(),
                    OwnerLocation::Unavailable(
                        "session registry lookup exceeded the forward deadline".to_string(),
                    ),
                ),
            }
        }
        Err(_) => (
            session_id.to_string(),
            OwnerLocation::Unavailable(
                "session registry lookup exceeded the forward deadline".to_string(),
            ),
        ),
    };
    match location {
        OwnerLocation::Unknown => OwnerOpOutcome::UnknownCall,
        OwnerLocation::Unavailable(e) => OwnerOpOutcome::RegistryUnavailable(e),
        OwnerLocation::Found(owner) => {
            // Invariant 2: never HTTP ourselves — apply locally instead.
            if self_node_id.is_some_and(|self_id| self_id == owner) {
                return OwnerOpOutcome::ApplyLocally;
            }

            let method = op.method();
            let has_body = method != reqwest::Method::GET;

            // 1. Targeted single-cast to the owning node — under the route's
            //    remaining budget. ANY answer — a 404 included — is final:
            //    the registry named this node as the owner, and in a cluster
            //    where calls never migrate its "not found" means the call
            //    does not exist. The old behavior let a 404 fall through to
            //    the fan-out below, so exactly the requests callers make
            //    while a call is ending paid a full peer-probing round
            //    behind the caller's own timeout.
            let cast_peer = peer_for_node_id(peers, &owner);
            if let Some(peer) = &cast_peer {
                let url = format!(
                    "{}/{}",
                    peer_ami_base(peer, ami_path),
                    op.relative_path(&forward_id)
                );
                let body = op.body(&forward_id);
                let started = std::time::Instant::now();
                if let Some((status, resp)) = forward_json_with_timeout(
                    client,
                    &url,
                    method.clone(),
                    has_body.then_some(&body),
                    remaining(),
                )
                .await
                {
                    metrics::histogram!(
                        "cluster_forward_single_cast_latency_secs",
                        "op" => op.relative_path(""),
                    )
                    .record(started.elapsed().as_secs_f64());
                    if status == reqwest::StatusCode::NOT_FOUND {
                        metrics::counter!("cluster_forward_owner_404_final_total").increment(1);
                    }
                    return OwnerOpOutcome::Applied(status, resp);
                }
                metrics::histogram!(
                    "cluster_forward_single_cast_latency_secs",
                    "op" => op.relative_path(""),
                )
                .record(started.elapsed().as_secs_f64());
            }

            // 2. Fan-out fallback. Two shapes:
            //    - the owner never matched a configured peer (stale/foreign
            //      node_id): this round IS the first delivery — every peer
            //      is probed, reads and writes alike (the historical
            //      contract these tests pin);
            //    - the owner WAS asked and stayed silent: reads may probe
            //      the remaining peers (first non-404 wins, completion
            //      order), but a WRITE never repeats its delivery — the
            //      first one may still be in flight on the owner, and a
            //      duplicate can land after a newer value (v1 late over
            //      v2 — review §4.2). Writes answer "result unknown" and
            //      the caller re-reads.
            //    Bounded: one round over the budget the single-cast left;
            //    when the deadline is spent the route answers
            //    OwnerUnreachable without probing (the caller already timed
            //    out; a probe cannot help them anymore).
            let cast_happened = cast_peer.is_some();
            let probing = if cast_happened {
                op.is_read_only()
            } else {
                true
            };
            if !probing || remaining() <= Duration::from_millis(50) {
                return OwnerOpOutcome::OwnerUnreachable;
            }
            let mut in_flight = tokio::task::JoinSet::new();
            for peer in peers {
                // The silent owner was already asked once — a repeat would
                // be the v1-late rewrite the review forbids.
                if cast_happened
                    && let Some(cast) = &cast_peer
                    && cast.addr == peer.addr
                    && cast.sip_port == peer.sip_port
                {
                    continue;
                }
                let url = format!(
                    "{}/{}",
                    peer_ami_base(peer, ami_path),
                    op.relative_path(&forward_id)
                );
                let client = client.clone();
                let body = op.body(&forward_id);
                let method = method.clone();
                in_flight.spawn(async move {
                    forward_json_with_timeout(
                        &client,
                        &url,
                        method,
                        has_body.then_some(&body),
                        remaining(),
                    )
                    .await
                });
            }
            while let Some(joined) = in_flight.join_next().await {
                if let Ok(Some((status, resp))) = joined
                    && status != reqwest::StatusCode::NOT_FOUND
                {
                    return OwnerOpOutcome::Applied(status, resp);
                }
            }
            OwnerOpOutcome::OwnerUnreachable
        }
    }
}

/// Outcome of a streaming (SSE) owner-routed forward.
#[derive(Debug)]
pub enum OwnerStreamOutcome {
    /// This node hosts the session (or no peers are configured) — the caller
    /// applies its local handler.
    ApplyLocally,
    /// The owner node answered — pipe the response (status + byte stream)
    /// through to the client unchanged.
    Streaming(reqwest::Response),
    /// The registry has no record of the call. Callers fall through to their
    /// local handler (which answers 404 with its own semantics).
    UnknownCall,
    /// The registry backend failed — retryable, never a misleading 404.
    RegistryUnavailable(String),
    /// The owner was resolved but no peer matched its node id.
    OwnerUnreachable,
}

/// Locate the session's owner and proxy a long-lived GET stream (SSE) from
/// there — the transcript event tap lives on the node hosting the session.
///
/// Same owner-resolution contract as [`routed_op_on_owner`], with two stream
/// specific differences: the response is piped through as a byte stream (no
/// buffering, no forward timeout), and there is deliberately NO fan-out
/// fallback — a stream must come from THE owner; probing every peer would
/// open empty streams on non-owner nodes. Loop safety: the forwarded request
/// carries `forwarded_header`, and the peer's handler MUST treat its
/// presence as "apply locally" (terminal, never re-resolves) — single hop by
/// construction.
pub async fn proxy_stream_on_owner(
    registry: &SessionRegistryRef,
    peers: &[ClusterPeer],
    self_node_id: Option<&str>,
    base_path: &str,
    client: &reqwest::Client,
    call_id: &str,
    relative_path: &str,
    forwarded_header: (&str, String),
    authorization: Option<String>,
) -> OwnerStreamOutcome {
    if peers.is_empty() {
        return OwnerStreamOutcome::UnknownCall;
    }
    // The client's call_id is passed through verbatim — the owner's handler
    // applies the same resolution/filter semantics as the local one.

    match locate_owner(registry, call_id).await {
        OwnerLocation::Unavailable(e) => OwnerStreamOutcome::RegistryUnavailable(e),
        OwnerLocation::Unknown => OwnerStreamOutcome::UnknownCall,
        OwnerLocation::Found(owner) => {
            // Invariant: never HTTP ourselves — apply locally instead.
            if self_node_id.is_some_and(|self_id| self_id == owner) {
                return OwnerStreamOutcome::ApplyLocally;
            }
            let Some(peer) = peer_for_node_id(peers, &owner) else {
                return OwnerStreamOutcome::OwnerUnreachable;
            };
            let url = format!(
                "{}/{}",
                peer_ami_base(peer, base_path),
                relative_path
            );
            let mut req = client.get(&url);
            if let Some(auth) = authorization {
                req = req.header(reqwest::header::AUTHORIZATION, auth);
            }
            req = req.header(forwarded_header.0, forwarded_header.1);
            match req.send().await {
                Ok(resp) => OwnerStreamOutcome::Streaming(resp),
                Err(error) => {
                    tracing::warn!(
                        %call_id,
                        owner = %owner,
                        %error,
                        "streaming forward to owner failed"
                    );
                    OwnerStreamOutcome::OwnerUnreachable
                }
            }
        }
    }
}

/// ONE bounded fan-out round: every peer receives exactly one request
/// (concurrently); the first non-404 response wins.  Loop-safe by
/// construction — the terminal `cluster/*` endpoints apply locally and never
/// re-resolve (invariant 1), so a forwarded request always terminates.

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(addr: &str, sip_port: u16, ami_port: u16) -> ClusterPeer {
        ClusterPeer {
            addr: addr.to_string(),
            sip_port,
            ami_port,
        }
    }

    // ── routed_op_on_owner: locate → single-cast → loop safety ───────────

    /// Registry double that can simulate an outage.
    struct MockRegistry {
        plan: MockPlan,
        /// Reads issued through this double (row lookups + owner lookups).
        reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[derive(Clone)]
    enum MockPlan {
        /// Registry row pointing at this node id (owner lookups only; the
        /// full-row lookup still reports "no row").
        Row(String),
        /// A full row: the row lookup answers too, so a caller needing the
        /// owner AND the canonical id can be served by a single read.
        RowInfo(crate::call::runtime::SessionInfo),
        /// First full-row lookup FAILS (transient backend hiccup), the
        /// retry finds an alias row — the caller's id is the alias, and the
        /// forwarded id must come out as the canonical one.
        ErrThenAlias(crate::call::runtime::SessionInfo),
        /// No record — the call does not exist per the registry.
        NoRow,
        /// Backend outage.
        Down,
    }

    impl MockRegistry {
        fn new(plan: MockPlan) -> SessionRegistryRef {
            Self::counted(plan).0
        }

        /// Same as [`Self::new`], plus a handle on the read counter.
        fn counted(
            plan: MockPlan,
        ) -> (
            SessionRegistryRef,
            std::sync::Arc<std::sync::atomic::AtomicUsize>,
        ) {
            let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            (
                std::sync::Arc::new(Self {
                    plan,
                    reads: reads.clone(),
                }),
                reads,
            )
        }

        fn count_read(&self) {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl crate::call::runtime::SessionRegistry for MockRegistry {
        async fn register(
            &self,
            _info: &crate::call::runtime::SessionInfo,
        ) -> Result<(), crate::call::runtime::RegistryError> {
            Ok(())
        }
        async fn unregister(
            &self,
            _info: &crate::call::runtime::SessionInfo,
        ) -> Result<(), crate::call::runtime::RegistryError> {
            Ok(())
        }
        async fn heartbeat_node(
            &self,
            _node_id: &str,
            _live_call_ids: &[String],
        ) -> Result<(), crate::call::runtime::RegistryError> {
            Ok(())
        }
        async fn lookup_owner(&self, call_id: &str) -> Option<String> {
            self.lookup_owner_checked(call_id).await.ok().flatten()
        }
        async fn lookup_owner_checked(
            &self,
            _call_id: &str,
        ) -> Result<Option<String>, crate::call::runtime::RegistryError> {
            self.count_read();
            match &self.plan {
                MockPlan::Row(node) => Ok(Some(node.clone())),
                MockPlan::RowInfo(info) => Ok(Some(info.node_id.clone())),
                MockPlan::ErrThenAlias(info) => Ok(Some(info.node_id.clone())),
                MockPlan::NoRow => Ok(None),
                MockPlan::Down => Err(crate::call::runtime::RegistryError::Unavailable(
                    "db down".to_string(),
                )),
            }
        }
        async fn lookup(
            &self,
            _call_id: &str,
        ) -> Option<crate::call::runtime::SessionInfo> {
            self.count_read();
            match &self.plan {
                MockPlan::RowInfo(info) => Some(info.clone()),
                _ => None,
            }
        }
        /// Mirrors the REAL registry read: one primary-key point query that
        /// finds canonical AND dialog-alias rows alike (the table's key is
        /// `call_id`). The trait default composing `lookup` + a separate
        /// owner read modeled a query shape that no longer exists — keeping
        /// it made the double read on a miss look necessary (fossil
        /// fixture; the real backend was always one read per lookup).
        async fn lookup_checked(
            &self,
            call_id: &str,
        ) -> Result<Option<crate::call::runtime::SessionInfo>, crate::call::runtime::RegistryError>
        {
            self.count_read();
            match &self.plan {
                MockPlan::RowInfo(info) => Ok(Some(info.clone())),
                MockPlan::Row(node) => Ok(Some(
                    crate::call::runtime::SessionInfo::new(call_id.to_string(), node.clone()),
                )),
                // First read ERRORS; the retry (second read) finds the alias.
                MockPlan::ErrThenAlias(info) => {
                    if self.reads.load(std::sync::atomic::Ordering::SeqCst) >= 2 {
                        Ok(Some(info.clone()))
                    } else {
                        Err(crate::call::runtime::RegistryError::Unavailable(
                            "transient db hiccup".to_string(),
                        ))
                    }
                }
                MockPlan::NoRow => Ok(None),
                MockPlan::Down => Err(crate::call::runtime::RegistryError::Unavailable(
                    "db down".to_string(),
                )),
            }
        }
    }

    /// Spin a peer AMI server that captures `cluster/{set,get}_userdata`
    /// requests and answers `status`. Returns (peer, rx counter, hit count).
    async fn spawn_peer(
        status: axum::http::StatusCode,
    ) -> (
        ClusterPeer,
        tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use axum::{Json, Router, extract::State, routing::post};

        type Shared = (
            tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
            std::sync::Arc<std::sync::atomic::AtomicUsize>,
            axum::http::StatusCode,
        );

        async fn capture(
            State(state): State<Shared>,
            Json(body): Json<serde_json::Value>,
        ) -> (axum::http::StatusCode, Json<serde_json::Value>) {
            let (tx, hits, status) = state;
            hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = tx.send(body);
            (
                status,
                Json(serde_json::json!({"message": "User data updated", "data": {}})),
            )
        }

        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
        let app: Router = Router::new()
            .route("/cluster/set_userdata", post(capture))
            .route("/cluster/get_userdata", post(capture))
            .route("/cluster/set_var", post(capture))
            .route("/cluster/get_var", post(capture))
            .route("/cluster/dispatch_command", post(capture))
            .route("/cluster/session_op", post(capture))
            .with_state((tx, hits.clone(), status));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (peer("127.0.0.1", port, port), rx, hits)
    }


    // ── REFER-Replaces cross-node stamp resolution (方案 B) ───────────────

    fn target_dialog(
        call_id: &str,
        local_tag: &str,
        remote_tag: &str,
        remote_registered: bool,
        root: &str,
    ) -> crate::call::domain::TransferTargetDialog {
        crate::call::domain::TransferTargetDialog {
            call_id: call_id.to_string(),
            local_tag: local_tag.to_string(),
            remote_tag: remote_tag.to_string(),
            remote_registered,
            root_session_id: root.to_string(),
            endpoint_matched: true,
        }
    }

    /// The poison answer shape: a callee-fallback reply from an unrelated
    /// session on the same logical root (production 2026-11-15: the queue
    /// call answered with the TRANSFEROR's dialog for a query about the
    /// transfer target).
    fn fallback_dialog(root: &str) -> crate::call::domain::TransferTargetDialog {
        let mut d = target_dialog("transferor-leg@h", "QL", "QR", false, root);
        d.endpoint_matched = false;
        d
    }

    /// Same-node targets keep the local dialog; cluster hops only accept a
    /// cross-node answer; every failure falls back to the local (degraded)
    /// stamp so the cascade room fallback still completes the transfer.
    #[test]
    fn transfer_target_stamp_resolution_matrix() {
        let local_same_node = Some(target_dialog("aa@h", "L", "R", false, "root-1"));
        let local_hop = Some(target_dialog("hop@h", "HL", "HR", true, "root-1"));
        let peer_real = Some(target_dialog("real@h", "PL", "PR", false, "root-1"));

        // Same-node: local dialog used verbatim, peer (if any) ignored.
        assert_eq!(
            resolve_transfer_target_stamp(local_same_node.clone(), peer_real.clone()),
            local_same_node
        );
        assert_eq!(
            resolve_transfer_target_stamp(local_same_node.clone(), None),
            local_same_node
        );

        // Cross-node hop + peer answer: the REAL target-facing dialog wins.
        assert_eq!(
            resolve_transfer_target_stamp(local_hop.clone(), peer_real.clone()),
            peer_real
        );

        // Cross-node hop + query failure: degraded local stamp (cascade
        // fallback), never silently dropped.
        assert_eq!(
            resolve_transfer_target_stamp(local_hop.clone(), None),
            local_hop
        );

        // No local resolution: None → caller stamps the REFER's Replaces
        // verbatim.
        assert_eq!(resolve_transfer_target_stamp(None, peer_real), None);
        assert_eq!(resolve_transfer_target_stamp(None, None), None);
    }

    /// Peer answers with hop dialogs or other calls' dialogs are rejected —
    /// both at the asking side and at the terminal handler.
    #[test]
    fn peer_transfer_target_acceptance_filters_hops_and_foreign_roots() {
        let real = target_dialog("real@h", "PL", "PR", false, "root-1");
        assert!(accepts_peer_transfer_target_dialog(&real, "root-1"));
        // Root configured: foreign logical calls never answer.
        assert!(!accepts_peer_transfer_target_dialog(&real, "root-2"));
        // Root unknown (empty): accept the real dialog (single-call peer or
        // legacy peer without root bookkeeping).
        assert!(accepts_peer_transfer_target_dialog(&real, ""));

        // A hop dialog would loop the stamp — never accepted.
        let hop = target_dialog("hop@h", "HL", "HR", true, "root-1");
        assert!(!accepts_peer_transfer_target_dialog(&hop, "root-1"));
        assert!(!accepts_peer_transfer_target_dialog(&hop, ""));

        // A callee-fallback answer from an unrelated session is poison —
        // never accepted, whatever the root says.
        let poison = fallback_dialog("root-1");
        assert!(!accepts_peer_transfer_target_dialog(&poison, "root-1"));
        assert!(!accepts_peer_transfer_target_dialog(&poison, ""));
    }

    #[derive(Clone)]
    enum PeerAnswer {
        Dialog(crate::call::domain::TransferTargetDialog),
        NotFound,
    }

    /// Spin a peer AMI server answering the terminal
    /// `cluster/query_transfer_target_dialog` endpoint. Captures the request
    /// body for assertions.
    async fn spawn_target_query_peer(answer: PeerAnswer) -> ClusterPeer {
        use axum::{Json, Router, extract::State, routing::post};
        type Shared = (
            tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
            PeerAnswer,
        );
        async fn answer_fn(
            State(state): State<Shared>,
            Json(body): Json<serde_json::Value>,
        ) -> (axum::http::StatusCode, Json<serde_json::Value>) {
            let (tx, answer) = state;
            let _ = tx.send(body);
            match answer {
                PeerAnswer::Dialog(ref d) => (
                    axum::http::StatusCode::OK,
                    Json(serde_json::json!({ "dialog": d })),
                ),
                PeerAnswer::NotFound => (
                    axum::http::StatusCode::NOT_FOUND,
                    Json(serde_json::json!({ "message": "no dialog" })),
                ),
            }
        }
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
        let app: Router = Router::new()
            .route(
                "/cluster/query_transfer_target_dialog",
                post(answer_fn),
            )
            .with_state((tx, answer));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        peer("127.0.0.1", port, port)
    }

    #[tokio::test]
    async fn peer_query_returns_the_real_target_dialog() {
        let real = target_dialog("real-call@h", "PL", "PR", false, "root-1");
        let p = spawn_target_query_peer(PeerAnswer::Dialog(real.clone())).await;
        let client = reqwest::Client::new();
        let got = query_transfer_target_dialog_on_peers(
            &client,
            &[p],
            "",
            "root-1",
            "1004",
            None
        )
        .await;
        assert_eq!(got, Some(real));

        // Self-ident filtering: a peer entry pointing back at THIS node is
        // skipped — self-answers from the local terminal handler are poison
        // (no HTTP: no mock server needed for the self peer).
        let got = query_transfer_target_dialog_on_peers(
            &client,
            &[peer("10.0.0.7", 5060, 18081)],
            "",
            "root-1",
            "1004",
            Some("10.0.0.7:5060"),
        )
        .await;
        assert_eq!(got, None, "self peer must be skipped without any HTTP");
    }

    #[tokio::test]
    async fn peer_query_rejects_hop_and_foreign_and_404_answers() {
        let client = reqwest::Client::new();
        // Hop answer: rejected → None (stamp falls back to the local hop).
        let hop = spawn_target_query_peer(PeerAnswer::Dialog(target_dialog(
            "hop@h", "HL", "HR", true, "root-1",
        )))
        .await;
        assert_eq!(
            query_transfer_target_dialog_on_peers(
                &client,
                &[hop],
                "/ami",
                "root-1",
                "1004",
                None
            )
            .await,
            None
        );
        // Callee-fallback (non endpoint-matched) answer: poison — None.
        let fallback = spawn_target_query_peer(PeerAnswer::Dialog(fallback_dialog("root-1"))).await;
        assert_eq!(
            query_transfer_target_dialog_on_peers(
                &client,
                &[fallback],
                "",
                "root-1",
                "1004",
                None
            )
            .await,
            None
        );
        // 404 (no local dialog): None.
        let missing = spawn_target_query_peer(PeerAnswer::NotFound).await;
        assert_eq!(
            query_transfer_target_dialog_on_peers(
                &client,
                &[missing],
                "/ami",
                "root-1",
                "1004",
                None
            )
            .await,
            None
        );
        // No peers: None without any HTTP.
        assert_eq!(
            query_transfer_target_dialog_on_peers(
                &client,
                &[],
                "/ami",
                "root-1",
                "1004",
                None
            )
            .await,
            None
        );
    }

    /// The wire shape the terminal handler speaks: TransferTargetDialog
    /// round-trips through the JSON envelope `{"dialog": …}`.
    #[test]
    fn transfer_target_dialog_json_roundtrip() {
        let d = target_dialog("real-call@h", "PL", "PR", false, "root-1");
        let v = serde_json::json!({ "dialog": d });
        let back: crate::call::domain::TransferTargetDialog =
            serde_json::from_value(v.get("dialog").cloned().unwrap()).unwrap();
        assert_eq!(back, d);
        // Legacy-tolerant: a peer without root bookkeeping (missing field)
        // still parses.
        let minimal = serde_json::json!({
            "call_id": "x@h", "local_tag": "L", "remote_tag": "R",
            "remote_registered": false,
        });
        let back: crate::call::domain::TransferTargetDialog =
            serde_json::from_value(minimal).unwrap();
        assert_eq!(back.root_session_id, "");
        assert!(!back.remote_registered);
        assert!(!back.endpoint_matched, "missing flag defaults to fallback shape");
    }

    #[test]
    fn peer_for_node_id_matches_addr_port_form() {
        let peers = vec![peer("10.0.0.2", 5060, 8081), peer("10.0.0.3", 5060, 8082)];
        assert_eq!(
            peer_for_node_id(&peers, "10.0.0.3:5060").map(|p| p.ami_port),
            Some(8082)
        );
        assert_eq!(
            peer_for_node_id(&peers, "10.0.0.2:5060").map(|p| p.addr.clone()),
            Some("10.0.0.2".to_string())
        );
        assert!(peer_for_node_id(&peers, "10.9.9.9:5060").is_none());
    }

    /// `proxy_stream_on_owner` pipes the owner's SSE-like response through:
    /// single-cast to the owning peer with the forwarded-marker and
    /// Authorization headers preserved, body streamed (not buffered).
    /// Self-owned applies locally; an unknown call and a registry outage
    /// surface as their own outcomes.
    #[tokio::test]
    async fn proxy_stream_forwards_from_owning_peer() {
        use crate::call::runtime::{MemorySessionRegistry, SessionInfo};
        use axum::{Router, extract::State, routing::get};

        let (tx, mut rx) =
            tokio::sync::mpsc::unbounded_channel::<(Option<String>, Option<String>)>();
        type HeaderCapture = tokio::sync::mpsc::UnboundedSender<(Option<String>, Option<String>)>;
        async fn stream_handler(
            State(tx): State<HeaderCapture>,
            headers: axum::http::HeaderMap,
        ) -> axum::response::Response {
            let _ = tx.send((
                headers
                    .get("x-rwi-transcript-forwarded")
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.to_string()),
                headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.to_string()),
            ));
            axum::response::Response::builder()
                .status(200)
                .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
                .body(axum::body::Body::from("event: segment\ndata: {}\n\n"))
                .unwrap()
        }
        let app: Router = Router::new()
            .route("/api/cc/calls/c-1/transcript", get(stream_handler))
            .with_state(tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let peers = vec![peer("127.0.0.1", 5060, port)];
        let registry: crate::call::runtime::SessionRegistryRef = MemorySessionRegistry::new(
            "127.0.0.1:5060",
            std::time::Duration::from_secs(60),
            std::time::Duration::from_secs(3600),
        );
        registry
            .register(&SessionInfo::new("c-1", "127.0.0.1:5060"))
            .await
            .unwrap();
        let client = reqwest::Client::new();

        // 1. Owner is the peer → Streaming: headers captured, body piped.
        match proxy_stream_on_owner(
            &registry,
            &peers,
            Some("10.9.9.9:5060"),
            "/api",
            &client,
            "c-1",
            "cc/calls/c-1/transcript",
            ("x-rwi-transcript-forwarded", "self-node".to_string()),
            Some("Bearer tok".to_string()),
        )
        .await
        {
            OwnerStreamOutcome::Streaming(resp) => {
                assert_eq!(resp.status(), 200);
                assert_eq!(
                    resp.headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok()),
                    Some("text/event-stream")
                );
                let body = resp.text().await.unwrap();
                assert!(body.contains("event: segment"), "stream body piped: {body}");
            }
            other => panic!("expected Streaming, got {other:?}"),
        }
        let (marker, auth) = rx.recv().await.unwrap();
        assert_eq!(marker.as_deref(), Some("self-node"), "forwarded marker sent");
        assert_eq!(auth.as_deref(), Some("Bearer tok"), "authorization forwarded");

        // 2. This node owns the session → ApplyLocally, no HTTP round trip.
        match proxy_stream_on_owner(
            &registry,
            &peers,
            Some("127.0.0.1:5060"),
            "/api",
            &client,
            "c-1",
            "cc/calls/c-1/transcript",
            ("x-rwi-transcript-forwarded", "self-node".to_string()),
            None,
        )
        .await
        {
            OwnerStreamOutcome::ApplyLocally => {}
            other => panic!("expected ApplyLocally, got {other:?}"),
        }

        // 3. Unknown call (no registry row) → UnknownCall, no HTTP.
        match proxy_stream_on_owner(
            &registry,
            &peers,
            Some("127.0.0.1:5060"),
            "/api",
            &client,
            "missing-call",
            "cc/calls/missing-call/transcript",
            ("x-rwi-transcript-forwarded", "self-node".to_string()),
            None,
        )
        .await
        {
            OwnerStreamOutcome::UnknownCall => {}
            other => panic!("expected UnknownCall, got {other:?}"),
        }

        // 4. Registry outage → RegistryUnavailable (retryable, never 404).
        let down = MockRegistry::new(MockPlan::Down);
        match proxy_stream_on_owner(
            &down,
            &peers,
            Some("127.0.0.1:5060"),
            "/api",
            &client,
            "c-1",
            "cc/calls/c-1/transcript",
            ("x-rwi-transcript-forwarded", "self-node".to_string()),
            None,
        )
        .await
        {
            OwnerStreamOutcome::RegistryUnavailable(_) => {}
            other => panic!("expected RegistryUnavailable, got {other:?}"),
        }
        assert!(rx.try_recv().is_err(), "outage path must not hit the peer");
    }

    /// `routed_op_on_owner` must POST the op body to the peer owning the
    /// canonical session even when a dialog alias uses the same ID. Exercise
    /// both registration orders and ensure alias cleanup preserves the owner.
    /// Optional database URLs must point to isolated registry-test databases.
    #[tokio::test]
    async fn routed_op_posts_to_owning_peer() {
        use crate::call::runtime::{
            DbSessionRegistry, MemorySessionRegistry, SessionGuard, SessionInfo, SessionRegistryRef,
        };
        use axum::{Json, Router, extract::State, routing::post};
        use sea_orm::ConnectionTrait;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
        async fn capture(
            State(tx): State<tokio::sync::mpsc::UnboundedSender<serde_json::Value>>,
            Json(body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            let _ = tx.send(body);
            // Must return a JSON body: `forward_json` parses the response.
            Json(serde_json::json!({"ok": true}))
        }
        let app: Router = Router::new()
            .route("/cluster/dispatch_command", post(capture))
            .with_state(tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let peers = vec![peer("127.0.0.1", 5060, port)];
        let mut failures = Vec::new();
        let mysql_url = std::env::var("RUSTPBX_TEST_MYSQL_URL").ok();
        let postgres_url = std::env::var("RUSTPBX_TEST_POSTGRES_URL").ok();
        let mut backends = vec!["memory", "sqlite"];
        for (backend, url) in [
            ("mysql", mysql_url.as_deref()),
            ("postgres", postgres_url.as_deref()),
        ] {
            if let Some(url) = url {
                let url = url::Url::parse(url)
                    .unwrap_or_else(|_| panic!("invalid {backend} test URL"));
                assert!(
                    url.path().starts_with("/rustpbx_registrytest_"),
                    "{backend} regression requires an isolated rustpbx_registrytest_ database"
                );
                backends.push(backend);
            }
        }
        for backend in backends {
            for alias_first in [false, true] {
                let registry: SessionRegistryRef = if backend != "memory" {
                    let url = match backend {
                        "mysql" => mysql_url.as_deref().unwrap(),
                        "postgres" => postgres_url.as_deref().unwrap(),
                        _ => "sqlite::memory:",
                    };
                    let db = sea_orm::Database::connect(url)
                        .await
                        .unwrap_or_else(|_| panic!("failed to connect isolated registry database"));
                    let mut table = sea_orm::Schema::new(db.get_database_backend())
                        .create_table_from_entity(crate::models::cluster_session::Entity);
                    table.if_not_exists();
                    db.execute_raw(db.get_database_backend().build(&table))
                        .await
                        .unwrap();
                    DbSessionRegistry::new(
                        db,
                        std::time::Duration::from_secs(60),
                        std::time::Duration::from_secs(3600),
                    )
                } else {
                    MemorySessionRegistry::new(
                        "127.0.0.1:5060",
                        std::time::Duration::from_secs(60),
                        std::time::Duration::from_secs(3600),
                    )
                };
                let alias = SessionInfo::dialog_alias("sess-1", "forwarded-session", "other-node");
                let mut alias_guard = if alias_first {
                    Some(
                        SessionGuard::register(registry.clone(), alias.clone())
                            .await
                            .unwrap(),
                    )
                } else {
                    None
                };
                let owner = SessionGuard::register(
                    registry.clone(),
                    SessionInfo::new("sess-1", "127.0.0.1:5060"),
                )
                .await
                .unwrap();
                if !alias_first {
                    alias_guard = Some(
                        SessionGuard::register(registry.clone(), alias)
                            .await
                            .unwrap(),
                    );
                }
                let op = ConsoleCommandOp {
                    payload: serde_json::json!({"action": "hangup"}),
                };
                let routed = routed_op_on_owner(
                    &registry,
                    &peers,
                    Some("other-node"),
                    "",
                    &reqwest::Client::new(),
                    "sess-1",
                    &op,
                CLUSTER_FORWARD_TIMEOUT,
                )
                .await;
                if !matches!(routed, OwnerOpOutcome::Applied(status, _) if status.as_u16() == 200) {
                    failures.push(format!(
                        "backend={backend} alias_first={alias_first}: {routed:?}"
                    ));
                } else {
                    let got = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(got["session_id"], "sess-1");
                    assert_eq!(got["payload"]["action"], "hangup");
                }
                alias_guard.unwrap().release().await.unwrap();
                if registry.lookup_owner("sess-1").await.as_deref() != Some("127.0.0.1:5060") {
                    failures.push(format!(
                        "backend={backend} alias_first={alias_first}: alias removed canonical owner"
                    ));
                }
                owner.release().await.unwrap();
                assert!(registry.lookup_owner("sess-1").await.is_none());
            }
        }
        assert!(
            failures.is_empty(),
            "canonical command routing/cleanup failed: {failures:?}"
        );
    }

    fn count(hits: &std::sync::Arc<std::sync::atomic::AtomicUsize>) -> usize {
        hits.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Owner resolved → EXACTLY ONE targeted POST to the owner peer; the
    /// bystander peer is never touched.
    #[tokio::test]
    async fn userdata_op_single_casts_to_owner_only() {
        let (owner_peer, mut owner_rx, owner_hits) =
            spawn_peer(axum::http::StatusCode::OK).await;
        let (bystander_peer, _rx, bystander_hits) =
            spawn_peer(axum::http::StatusCode::OK).await;

        let node_id = format!("{}:{}", owner_peer.addr, owner_peer.sip_port);
        let registry = MockRegistry::new(MockPlan::Row(node_id.clone()));
        let peers = vec![owner_peer.clone(), bystander_peer];

        let outcome = routed_op_on_owner(
            &registry,
            &peers,
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "call-9",
            &UserdataOp::Set(serde_json::json!({"crm_id": "C-9"})),
        CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        match outcome {
            OwnerOpOutcome::Applied(status, _) => {
                assert_eq!(status, reqwest::StatusCode::OK)
            }
            other => panic!("expected Applied, got {other:?}"),
        }
        assert_eq!(count(&owner_hits), 1, "owner must receive exactly one request");
        assert_eq!(count(&bystander_hits), 0, "bystander must never be contacted");
        let body = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            owner_rx.recv(),
        )
        .await
        .expect("owner must capture the body")
        .expect("body");
        assert_eq!(body["session_id"], "call-9");
        assert_eq!(body["data"]["crm_id"], "C-9");
    }

    /// §4.1 slow-body: the owner accepts the request and answers 200 with a
    /// 3.2s-delayed body — beyond the production caller's three-second
    /// budget. The route must give up inside the userdata budget and answer
    /// structured-unavailable: the budget is SHARED by the registry lookup,
    /// the request, the full response body and the probing round — not per
    /// request (a per-request budget lets the fan-out chain a second full
    /// wait, landing at ~3s — inside neither the caller's budget nor this
    /// assertion).
    #[tokio::test]
    async fn userdata_op_slow_body_fits_the_caller_budget() {
        let (owner_peer, _rx, owner_hits) =
            spawn_delayed_peer(Duration::from_millis(3200), "slow-owner").await;
        let node_id = format!("{}:{}", owner_peer.addr, owner_peer.sip_port);
        let registry = MockRegistry::new(MockPlan::Row(node_id));

        let started = std::time::Instant::now();
        let outcome = routed_op_on_owner(
            &registry,
            &[owner_peer.clone()],
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "call-9",
            &UserdataOp::Get,
            USERDATA_FORWARD_TIMEOUT,
        )
        .await;
        let elapsed = started.elapsed();

        match outcome {
            OwnerOpOutcome::OwnerUnreachable => {}
            other => panic!("expected structured unavailability, got {other:?}"),
        }
        assert!(
            elapsed < Duration::from_millis(2500),
            "the shared deadline must hold, took {elapsed:?}"
        );
        assert_eq!(count(&owner_hits), 1, "exactly one request to the owner");
    }

    /// §4.2: a WRITE op with a silent owner must NOT probe peers — the first
    /// delivery may still be in flight on the owner, and a duplicate write
    /// can land after a newer value (v1 late over v2). One request to the
    /// named owner, a structured "result unknown", nothing else.
    #[tokio::test]
    async fn userdata_put_with_a_silent_owner_never_fans_out() {
        // The owner peer answers with connection-refused (a FAST failure, so
        // budget remains after the single-cast) and a bystander stands by to
        // answer 200 — the old write fan-out would have applied the write
        // there and returned its 200.
        let owner_peer = peer("127.0.0.1", 1, 1);
        let (bystander_peer, _rx2, bystander_hits) = spawn_peer(axum::http::StatusCode::OK).await;
        let node_id = format!("{}:{}", owner_peer.addr, owner_peer.sip_port);
        let registry = MockRegistry::new(MockPlan::Row(node_id));

        let outcome = routed_op_on_owner(
            &registry,
            &[owner_peer.clone(), bystander_peer.clone()],
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "call-9",
            &UserdataOp::Set(serde_json::json!({"k": "v"})),
            USERDATA_FORWARD_TIMEOUT,
        )
        .await;

        match outcome {
            OwnerOpOutcome::OwnerUnreachable => {}
            other => panic!("expected result-unknown unavailability, got {other:?}"),
        }
        assert_eq!(
            count(&bystander_hits),
            0,
            "a write must never fan out to peers"
        );
    }

    /// The registry-named owner answering 404 is the FINAL answer: the call
    /// does not exist on its owner (it has ended, or the row is stale — in a
    /// cluster where calls never migrate there is no third option). The old
    /// behavior treated that 404 as "no answer" and probed every peer, so
    /// exactly the requests callers make while a call is ending paid a full
    /// fan-out round behind the caller's own timeout (perf review A060/A062).
    #[tokio::test]
    async fn userdata_op_owner_404_is_final_and_never_fans_out() {
        let (owner_peer, _owner_rx, owner_hits) =
            spawn_peer(axum::http::StatusCode::NOT_FOUND).await;
        let (bystander_peer, _rx, bystander_hits) =
            spawn_peer(axum::http::StatusCode::OK).await;

        let node_id = format!("{}:{}", owner_peer.addr, owner_peer.sip_port);
        let registry = MockRegistry::new(MockPlan::Row(node_id));
        let peers = vec![owner_peer.clone(), bystander_peer];

        let outcome = routed_op_on_owner(
            &registry,
            &peers,
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "call-9",
            &UserdataOp::Get,
        CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        match outcome {
            OwnerOpOutcome::Applied(status, _) => {
                assert_eq!(status, reqwest::StatusCode::NOT_FOUND)
            }
            other => panic!("expected the owner's 404 to pass through, got {other:?}"),
        }
        assert_eq!(count(&owner_hits), 1, "owner must receive exactly one request");
        assert_eq!(
            count(&bystander_hits),
            0,
            "the owner's 404 must not trigger a fan-out"
        );
    }

    // ── CachingSessionRegistry: the forwarding path's read cache ──────────

    /// Two owner-routed ops for the same id read the registry ONCE: the
    /// second consults the cache. Every forwarded op used to pay 1-2
    /// shared-DB point queries behind the caller's 3s budget (A060/A062).
    #[tokio::test]
    async fn forward_registry_caches_the_owner_between_ops() {
        let (owner_peer, _rx, owner_hits) = spawn_peer(axum::http::StatusCode::OK).await;
        let node_id = format!("{}:{}", owner_peer.addr, owner_peer.sip_port);
        let (mock, reads) = MockRegistry::counted(MockPlan::Row(node_id));
        let registry = CachingSessionRegistry::new(mock, Duration::from_secs(5), 8);

        for _ in 0..2 {
            let outcome = routed_op_on_owner(
                &registry,
                &[owner_peer.clone()],
                Some("this-node:5060"),
                "",
                &reqwest::Client::new(),
                "call-9",
                &UserdataOp::Get,
            CLUSTER_FORWARD_TIMEOUT,
            )
            .await;
            assert!(
                matches!(outcome, OwnerOpOutcome::Applied(_, _)),
                "{outcome:?}"
            );
        }
        assert_eq!(count(&owner_hits), 2, "both ops must reach the owner");
        assert_eq!(
            count(&reads),
            1,
            "the second op must consult the cache, not the registry"
        );
    }

    /// The cache expires at the TTL: after it lapses the next op reads the
    /// registry again (bounded staleness, never indefinite).
    #[tokio::test]
    async fn forward_registry_cache_expires_after_the_ttl() {
        let (mock, reads) = MockRegistry::counted(MockPlan::Row("node-1".to_string()));
        let registry = CachingSessionRegistry::new(mock, Duration::from_millis(80), 8);

        assert!(registry.lookup_checked("call-1").await.unwrap().is_some());
        assert_eq!(count(&reads), 1);
        tokio::time::sleep(Duration::from_millis(140)).await;
        assert!(registry.lookup_checked("call-1").await.unwrap().is_some());
        assert_eq!(count(&reads), 2, "the expired entry must be re-read");
    }

    /// Write-through lifecycle: `register` publishes the row into the cache
    /// (zero reads), `unregister` drops it — the next lookup re-reads and
    /// confirms absence. A removed call must never be served from a stale
    /// entry.
    #[tokio::test]
    async fn forward_registry_write_through_on_lifecycle() {
        let (mock, reads) = MockRegistry::counted(MockPlan::NoRow);
        let registry = CachingSessionRegistry::new(mock, Duration::from_secs(5), 8);
        let info = crate::call::runtime::SessionInfo::new("call-1", "node-1");

        registry.register(&info).await.unwrap();
        assert!(registry.lookup_checked("call-1").await.unwrap().is_some());
        assert_eq!(
            count(&reads),
            0,
            "the registration must be visible without a registry read"
        );

        registry.unregister(&info).await.unwrap();
        assert!(registry.lookup_checked("call-1").await.unwrap().is_none());
        assert_eq!(
            count(&reads),
            1,
            "after unregister the entry must be gone (one read confirming absence)"
        );
    }

    /// The cache is bounded (LRU capacity): the least recently used id is
    /// evicted and re-read; the still-resident ids are not.
    #[tokio::test]
    async fn forward_registry_cache_is_bounded() {
        let (mock, reads) = MockRegistry::counted(MockPlan::Row("node-1".to_string()));
        let registry = CachingSessionRegistry::new(mock, Duration::from_secs(5), 2);

        for id in ["a", "b", "c"] {
            assert!(registry.lookup_checked(id).await.unwrap().is_some());
        }
        assert_eq!(count(&reads), 3);
        // "a" was the least recently used — evicted when "c" arrived.
        assert!(registry.lookup_checked("a").await.unwrap().is_some());
        assert_eq!(count(&reads), 4, "the evicted entry must be re-read");
        // Re-reading "a" inserted it again and evicted "b" (least recently
        // used among b/c/a). "a" itself is now resident.
        assert!(registry.lookup_checked("b").await.unwrap().is_some());
        assert_eq!(count(&reads), 5, "the newly evicted entry must re-read");
        assert!(registry.lookup_checked("a").await.unwrap().is_some());
        assert_eq!(count(&reads), 5, "the resident entry must not re-read");
    }

    /// A miss is never cached (a row created between lookups must be seen),
    /// and a registration becomes visible immediately through write-through.
    #[tokio::test]
    async fn forward_registry_never_caches_a_miss() {
        let (mock, reads) = MockRegistry::counted(MockPlan::NoRow);
        let registry = CachingSessionRegistry::new(mock, Duration::from_secs(5), 8);

        assert!(registry.lookup_checked("gone").await.unwrap().is_none());
        assert!(registry.lookup_checked("gone").await.unwrap().is_none());
        assert_eq!(
            count(&reads),
            2,
            "a miss must not be cached — each lookup re-reads"
        );

        registry
            .register(&crate::call::runtime::SessionInfo::new(
                "gone",
                "node-1",
            ))
            .await
            .unwrap();
        assert!(
            registry.lookup_checked("gone").await.unwrap().is_some(),
            "a registration must be visible immediately (write-through)"
        );
    }

    /// A cached entry whose owner has since ended the call meets the
    /// owner-404-is-final contract: the forward returns 404 fast — no
    /// fan-out, no registry re-read needed for correctness.
    #[tokio::test]
    async fn forward_registry_stale_entry_meets_the_owner_404_final() {
        let (owner_peer, _rx, owner_hits) = spawn_peer(axum::http::StatusCode::NOT_FOUND).await;
        let (bystander_peer, _rx2, bystander_hits) = spawn_peer(axum::http::StatusCode::OK).await;
        let node_id = format!("{}:{}", owner_peer.addr, owner_peer.sip_port);
        let (mock, reads) = MockRegistry::counted(MockPlan::Row(node_id));
        let registry = CachingSessionRegistry::new(mock, Duration::from_secs(5), 8);

        for _ in 0..2 {
            let outcome = routed_op_on_owner(
                &registry,
                &[owner_peer.clone(), bystander_peer.clone()],
                Some("this-node:5060"),
                "",
                &reqwest::Client::new(),
                "call-9",
                &UserdataOp::Get,
            CLUSTER_FORWARD_TIMEOUT,
            )
            .await;
            match outcome {
                OwnerOpOutcome::Applied(status, _) => {
                    assert_eq!(status, axum::http::StatusCode::NOT_FOUND)
                }
                other => panic!("expected the owner's 404, got {other:?}"),
            }
        }
        assert_eq!(count(&owner_hits), 2);
        assert_eq!(count(&bystander_hits), 0);
        assert_eq!(count(&reads), 1, "the second op rides the cache");
    }

    /// Invariant 2: registry resolves the owner to THIS node → ApplyLocally,
    /// zero HTTP (a self-HTTP would risk a loop).
    #[tokio::test]
    async fn userdata_op_self_owner_never_self_forwards() {
        let (peer, _rx, hits) = spawn_peer(axum::http::StatusCode::OK).await;
        let self_node_id = format!("{}:{}", peer.addr, peer.sip_port);
        let registry = MockRegistry::new(MockPlan::Row(self_node_id.clone()));

        let outcome = routed_op_on_owner(
            &registry,
            &[peer.clone()],
            Some(&self_node_id),
            "",
            &reqwest::Client::new(),
            "call-9",
            &UserdataOp::Get,
        CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        assert!(matches!(outcome, OwnerOpOutcome::ApplyLocally), "{outcome:?}");
        assert_eq!(count(&hits), 0, "must not HTTP to itself");
    }

    /// The hit path reads the registry ONCE: the owner and the canonical
    /// session id come from the same row. The userdata path used to read the
    /// row, keep only the id, and then read the node id again — two round
    /// trips per request on the hottest cross-node lookup.
    #[tokio::test]
    async fn routed_op_reads_the_registry_once_when_the_row_is_found() {
        let (owner_peer, mut owner_rx, owner_hits) =
            spawn_peer(axum::http::StatusCode::OK).await;
        let node_id = format!("{}:{}", owner_peer.addr, owner_peer.sip_port);
        let (registry, reads) = MockRegistry::counted(MockPlan::RowInfo(
            crate::call::runtime::SessionInfo::dialog_alias(
                "dialog-cid",
                "sess-canonical",
                node_id.clone(),
            ),
        ));

        let outcome = routed_op_on_owner(
            &registry,
            &[owner_peer.clone()],
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "dialog-cid",
            &UserdataOp::Set(serde_json::json!({"crm_id": "C-9"})),
        CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        assert!(
            matches!(outcome, OwnerOpOutcome::Applied(status, _) if status == reqwest::StatusCode::OK),
            "{outcome:?}"
        );
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one registry read must serve both the owner and the canonical id"
        );
        assert_eq!(count(&owner_hits), 1, "owner must receive exactly one request");
        let body = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            owner_rx.recv(),
        )
        .await
        .expect("owner must capture the body")
        .expect("body");
        assert_eq!(
            body["session_id"], "sess-canonical",
            "the dialog alias is unwrapped from the same single row"
        );
    }

    /// Fan-out answers in COMPLETION order: a peer that is still thinking
    /// must not hold back a result another peer already delivered. The old
    /// loop awaited the lookups in creation order.
    #[tokio::test]
    async fn userdata_op_fanout_returns_the_first_completed_peer() {
        let (slow_peer, _rx, _slow_hits) =
            spawn_delayed_peer(std::time::Duration::from_millis(1500), "slow").await;
        let (fast_peer, _rx, fast_hits) =
            spawn_delayed_peer(std::time::Duration::ZERO, "fast").await;
        // The owner is not one of the configured peers, so the targeted
        // single-cast is skipped and the fan-out runs.
        let registry = MockRegistry::new(MockPlan::Row("retired-node:5060".to_string()));

        let started = std::time::Instant::now();
        let outcome = routed_op_on_owner(
            &registry,
            &[slow_peer, fast_peer],
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "call-9",
            &UserdataOp::Set(serde_json::json!({})),
        CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "must not wait for the slow peer"
        );
        match outcome {
            OwnerOpOutcome::Applied(status, body) => {
                assert_eq!(status, reqwest::StatusCode::OK);
                assert_eq!(body["peer"], "fast");
            }
            other => panic!("expected Applied, got {other:?}"),
        }
        assert_eq!(count(&fast_hits), 1);
    }

    /// Registry has no record → UnknownCall, zero HTTP (the caller answers a
    /// plain 404; the call does not exist anywhere). The miss is final after
    /// ONE read: `call_id` is the table's primary key and dialog-alias rows
    /// share that key space, so the historical owner re-query could only
    /// repeat the miss — it ran on every request for an ended call, the
    /// exact profile of the production read timeouts (A060/A062).
    #[tokio::test]
    async fn userdata_op_unknown_call_short_circuits() {
        let (peer, _rx, hits) = spawn_peer(axum::http::StatusCode::OK).await;
        let (registry, reads) = MockRegistry::counted(MockPlan::NoRow);

        let outcome = routed_op_on_owner(
            &registry,
            &[peer],
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "gone",
            &UserdataOp::Set(serde_json::json!({})),
        CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        assert!(matches!(outcome, OwnerOpOutcome::UnknownCall), "{outcome:?}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a clean miss must be final after one registry read"
        );
    }

    /// §4.3/M4: a backend ERROR on the first lookup retries — and when the
    /// retry finds an ALIAS row, the forwarded id must be the CANONICAL
    /// session id (the owner resolves rows by canonical key; forwarding the
    /// caller's alias id would 404 there). The forwarded body carries
    /// `session_id` — assert it is the canonical id, not the alias.
    #[tokio::test]
    async fn routed_op_retry_forwards_the_canonical_session_id() {
        let (owner_peer, mut owner_rx, owner_hits) = spawn_peer(axum::http::StatusCode::OK).await;
        let node_id = format!("{}:{}", owner_peer.addr, owner_peer.sip_port);
        let alias_info = crate::call::runtime::SessionInfo::dialog_alias(
            "alias-dialog-id",
            "sess-canonical",
            node_id.clone(),
        );
        let (registry, _reads) = MockRegistry::counted(MockPlan::ErrThenAlias(alias_info));

        let outcome = routed_op_on_owner(
            &registry,
            &[owner_peer.clone()],
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "alias-dialog-id",
            &UserdataOp::Get,
            USERDATA_FORWARD_TIMEOUT,
        )
        .await;

        match outcome {
            OwnerOpOutcome::Applied(status, _) => {
                assert_eq!(status, axum::http::StatusCode::OK)
            }
            other => panic!("expected the owner to answer, got {other:?}"),
        }
        let body = tokio::time::timeout(Duration::from_secs(2), owner_rx.recv())
            .await
            .expect("the owner must capture the forward")
            .expect("body");
        assert_eq!(
            body["session_id"], "sess-canonical",
            "the forwarded id must be the canonical session id, not the caller's alias id"
        );
    }

    /// Registry outage → RegistryUnavailable (retryable 503 upstream), never
    /// a silent "not found": the call may be alive on a peer.
    #[tokio::test]
    async fn userdata_op_registry_outage_is_reported() {
        let (peer, _rx, hits) = spawn_peer(axum::http::StatusCode::OK).await;
        let registry = MockRegistry::new(MockPlan::Down);

        let outcome = routed_op_on_owner(
            &registry,
            &[peer],
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "call-9",
            &UserdataOp::Get,
        CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        assert!(
            matches!(outcome, OwnerOpOutcome::RegistryUnavailable(ref e) if e.contains("db down")),
            "{outcome:?}"
        );
        assert_eq!(count(&hits), 0);
    }

    /// Owner node id unknown to the peer list → bounded single fan-out round;
    /// the first non-404 answer wins.
    #[tokio::test]
    async fn userdata_op_fanout_fallback_when_owner_peer_unknown() {
        let (peer_a, mut rx_a, hits_a) = spawn_peer(axum::http::StatusCode::OK).await;
        let (peer_b, _rx_b, hits_b) = spawn_peer(axum::http::StatusCode::OK).await;
        let registry = MockRegistry::new(MockPlan::Row("203.0.113.9:5060".to_string()));

        let outcome = routed_op_on_owner(
            &registry,
            &[peer_a, peer_b],
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "call-9",
            &UserdataOp::Set(serde_json::json!({"k": "v"})),
        CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        assert!(matches!(outcome, OwnerOpOutcome::Applied(_, _)), "{outcome:?}");
        // Bounded: at most ONE request per peer (a single fan-out round,
        // never a retry loop). Under full-suite concurrency a peer connect
        // can transiently fail, so assert the per-peer cap, not the total.
        assert!(
            count(&hits_a) <= 1,
            "fan-out must be bounded to one round, got {} for peer A",
            count(&hits_a)
        );
        assert!(
            count(&hits_b) <= 1,
            "fan-out must be bounded to one round, got {} for peer B",
            count(&hits_b)
        );
        let body = tokio::time::timeout(std::time::Duration::from_secs(2), rx_a.recv())
            .await
            .expect("one peer must have been hit")
            .expect("body");
        assert_eq!(body["session_id"], "call-9");
    }

    /// Every peer answering 404 → OwnerUnreachable, and the fan-out is
    /// bounded (exactly one request per peer — never a loop).
    #[tokio::test]
    async fn userdata_op_all_peers_404_is_bounded() {
        let (peer_a, _rx_a, hits_a) = spawn_peer(axum::http::StatusCode::NOT_FOUND).await;
        let (peer_b, _rx_b, hits_b) = spawn_peer(axum::http::StatusCode::NOT_FOUND).await;
        let registry = MockRegistry::new(MockPlan::Row("203.0.113.9:5060".to_string()));

        let outcome = routed_op_on_owner(
            &registry,
            &[peer_a, peer_b],
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "call-9",
            &UserdataOp::Get,
        CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        assert!(matches!(outcome, OwnerOpOutcome::OwnerUnreachable), "{outcome:?}");
        // Bounded: at most one request per peer — never a loop.
        assert!(count(&hits_a) <= 1, "peer A hit {} times", count(&hits_a));
        assert!(count(&hits_b) <= 1, "peer B hit {} times", count(&hits_b));
    }

    /// `locate_owner` maps registry outcomes 1:1.
    /// A node that does not host the session must not win a fan-out against
    /// the node that does (vendor review of c2e93d18, item 1). The non-owner
    /// answers through the REAL read terminal, on a gateway that has never
    /// seen the session, and answers first; the owner answers 300 ms later.
    /// With a terminal that answered an empty object for a session it does
    /// not host, the first answer won and the caller read `{}` for a call
    /// that has data.
    /// Like [`spawn_peer`], but answers after `delay` and tags the body with
    /// `tag`, so a test can tell peers apart.
    async fn spawn_delayed_peer(
        delay: std::time::Duration,
        tag: &'static str,
    ) -> (
        ClusterPeer,
        tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use axum::{Json, Router, extract::State, routing::post};

        type Shared = (
            tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
            std::sync::Arc<std::sync::atomic::AtomicUsize>,
            std::time::Duration,
            &'static str,
        );

        async fn capture(
            State((tx, hits, delay, tag)): State<Shared>,
            Json(body): Json<serde_json::Value>,
        ) -> (axum::http::StatusCode, Json<serde_json::Value>) {
            hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(delay).await;
            let _ = tx.send(body);
            (
                axum::http::StatusCode::OK,
                Json(serde_json::json!({"peer": tag, "data": {}})),
            )
        }

        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
        let app: Router = Router::new()
            .route("/cluster/set_userdata", post(capture))
            .route("/cluster/get_userdata", post(capture))
            .route("/cluster/set_var", post(capture))
            .route("/cluster/get_var", post(capture))
            .route("/cluster/dispatch_command", post(capture))
            .route("/cluster/session_op", post(capture))
            .with_state((tx, hits.clone(), delay, tag));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (peer("127.0.0.1", port, port), rx, hits)
    }

    #[tokio::test]
    async fn userdata_op_fanout_is_not_won_by_a_node_not_hosting_the_session() {
        use axum::{Json, Router, extract::State, routing::post};

        let bare: crate::rwi::RwiGatewayRef = std::sync::Arc::new(parking_lot::RwLock::new(
            crate::rwi::RwiGateway::new(),
        ));
        let app = Router::new()
            .route(
                "/cluster/get_userdata",
                post(
                    |State(gateway): State<crate::rwi::RwiGatewayRef>,
                     Json(body): Json<serde_json::Value>| async move {
                        let session_id =
                            body["session_id"].as_str().unwrap_or_default().to_string();
                        let (status, reply) = crate::handler::ami::apply_userdata_get_local(
                            &gateway,
                            &session_id,
                        );
                        (status, Json(reply))
                    },
                ),
            )
            .with_state(bare);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let non_owner = peer("127.0.0.1", port, port);
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let (owner, _rx, _hits) =
            spawn_delayed_peer(std::time::Duration::from_millis(300), "owner").await;
        // The owner is not one of the configured peers, so the targeted
        // single-cast is skipped and the fan-out runs.
        let registry = MockRegistry::new(MockPlan::Row("203.0.113.9:5060".to_string()));

        let outcome = routed_op_on_owner(
            &registry,
            &[non_owner, owner],
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "call-9",
            &UserdataOp::Get,
        CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        match outcome {
            OwnerOpOutcome::Applied(status, body) => {
                assert_eq!(status, reqwest::StatusCode::OK);
                assert_eq!(body["peer"], "owner", "the node hosting the session must win");
            }
            other => panic!("expected Applied, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn locate_owner_maps_registry_outcomes() {
        assert_eq!(
            locate_owner(&MockRegistry::new(MockPlan::Row("n1:5060".to_string())), "c").await,
            OwnerLocation::Found("n1:5060".to_string())
        );
        assert_eq!(
            locate_owner(&MockRegistry::new(MockPlan::NoRow), "c").await,
            OwnerLocation::Unknown
        );
        assert!(
            matches!(
                locate_owner(&MockRegistry::new(MockPlan::Down), "c").await,
                OwnerLocation::Unavailable(_)
            ),
            "outage must surface as Unavailable"
        );
    }

    // ── The same matrix for CallVarOp / ConsoleCommandOp — the generalized
    //    primitive must hold the invariants for EVERY routed op. ────────────

    /// call vars (via the generic command envelope): owner resolved →
    /// single-cast with the `{session_id, command, hops}` wire shape, and the
    /// router stamps the hop canary.
    #[tokio::test]
    async fn session_op_single_casts_to_owner_only() {
        let (owner_peer, mut owner_rx, owner_hits) =
            spawn_peer(axum::http::StatusCode::OK).await;

        let node_id = format!("{}:{}", owner_peer.addr, owner_peer.sip_port);
        let registry = MockRegistry::new(MockPlan::Row(node_id.clone()));

        let outcome = routed_op_on_owner(
            &registry,
            &[owner_peer.clone()],
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "call-9",
            &RwiCommandOp {
                command: serde_json::json!({
                    "action": "call.set_var",
                    "params": { "call_id": "call-9", "key": "menu", "value": "3" }
                }),
            },
        CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        assert!(matches!(outcome, OwnerOpOutcome::Applied(_, _)), "{outcome:?}");
        assert_eq!(count(&owner_hits), 1);
        let body = tokio::time::timeout(std::time::Duration::from_secs(2), owner_rx.recv())
            .await
            .expect("owner must capture the body")
            .expect("body");
        assert_eq!(body["session_id"], "call-9");
        assert_eq!(body["command"]["action"], "call.set_var");
        assert_eq!(body["command"]["params"]["key"], "menu");
        assert_eq!(body["hops"], 1, "router must stamp the hop canary");
    }

    /// call vars (via the generic command envelope): owner == self →
    /// ApplyLocally, zero HTTP (no self-loop).
    #[tokio::test]
    async fn session_op_self_owner_never_self_forwards() {
        let (peer, _rx, hits) = spawn_peer(axum::http::StatusCode::OK).await;
        let self_node_id = format!("{}:{}", peer.addr, peer.sip_port);
        let registry = MockRegistry::new(MockPlan::Row(self_node_id.clone()));

        let outcome = routed_op_on_owner(
            &registry,
            &[peer],
            Some(&self_node_id),
            "",
            &reqwest::Client::new(),
            "call-9",
            &RwiCommandOp {
                command: serde_json::json!({
                    "action": "call.get_var",
                    "params": { "call_id": "call-9", "key": "menu" }
                }),
            },
        CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        assert!(matches!(outcome, OwnerOpOutcome::ApplyLocally), "{outcome:?}");
        assert_eq!(count(&hits), 0);
    }

    /// console commands: owner resolved → single-cast with the
    /// `{session_id, payload}` wire shape the terminal handler consumes.
    #[tokio::test]
    async fn command_op_single_casts_to_owner_only() {
        let (owner_peer, mut owner_rx, owner_hits) =
            spawn_peer(axum::http::StatusCode::OK).await;

        let node_id = format!("{}:{}", owner_peer.addr, owner_peer.sip_port);
        let registry = MockRegistry::new(MockPlan::Row(node_id.clone()));

        let outcome = routed_op_on_owner(
            &registry,
            &[owner_peer.clone()],
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "call-9",
            &ConsoleCommandOp {
                payload: serde_json::json!({ "action": "hangup", "reason": "busy" }),
            },
        CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        assert!(matches!(outcome, OwnerOpOutcome::Applied(_, _)), "{outcome:?}");
        assert_eq!(count(&owner_hits), 1);
        let body = tokio::time::timeout(std::time::Duration::from_secs(2), owner_rx.recv())
            .await
            .expect("owner must capture the body")
            .expect("body");
        assert_eq!(body["session_id"], "call-9");
        assert_eq!(body["payload"]["action"], "hangup");
    }

    /// console commands: registry outage → RegistryUnavailable (retryable),
    /// zero HTTP.
    #[tokio::test]
    async fn command_op_registry_outage_is_reported() {
        let (peer, _rx, hits) = spawn_peer(axum::http::StatusCode::OK).await;
        let registry = MockRegistry::new(MockPlan::Down);

        let outcome = routed_op_on_owner(
            &registry,
            &[peer],
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "call-9",
            &ConsoleCommandOp {
                payload: serde_json::json!({ "action": "hangup" }),
            },
        CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        assert!(
            matches!(outcome, OwnerOpOutcome::RegistryUnavailable(_)),
            "{outcome:?}"
        );
        assert_eq!(count(&hits), 0);
    }

    /// `UserdataOp::Get` uses POST on the wire, but is a read-only op —
    /// when the named owner is unreachable, it must probe remaining peers.
    #[tokio::test]
    async fn userdata_get_probes_remaining_peer_after_owner_transport_failure() {
        let dead_owner = ClusterPeer {
            addr: "127.0.0.1".to_string(),
            sip_port: 1,
            ami_port: 1,
        };
        let (backup_peer, _rx, backup_hits) = spawn_peer(axum::http::StatusCode::OK).await;
        let registry = MockRegistry::new(MockPlan::RowInfo(
            crate::call::runtime::SessionInfo::new("call-get-probe", "127.0.0.1:1"),
        ));

        let outcome = routed_op_on_owner(
            &registry,
            &[dead_owner, backup_peer],
            Some("this-node:5060"),
            "",
            &reqwest::Client::new(),
            "call-get-probe",
            &UserdataOp::Get,
            CLUSTER_FORWARD_TIMEOUT,
        )
        .await;

        assert!(
            matches!(outcome, OwnerOpOutcome::Applied(axum::http::StatusCode::OK, _)),
            "UserdataOp::Get must probe remaining peers after owner failure, got {outcome:?}"
        );
        assert_eq!(count(&backup_hits), 1);
    }
}
