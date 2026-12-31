//! Cluster event hub — dispatches local + remote cluster events to addon
//! handlers.  Cluster sync is handled by AMI HTTP POST (ClusterSync),
//! not by SIP MESSAGE.

use crate::call::Location;
use crate::proxy::locator::{LocatorEvent, LocatorOfflineReason};
use crate::proxy::presence::{PresenceManager, PresenceState, PresenceStatus};
use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use rsipstack::dialog::DialogId;
use rsipstack::dialog::dialog_layer::DialogLayer;
use rsipstack::sip::Uri;
use rsipstack::transport::SipAddr;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::{debug, warn};

// ── Broadcast etags / AMI route segments ────────────────────────────────────
//
// Single source of truth for the cluster event URL segment: the broadcast
// side (`ClusterSync::broadcast` etag) and the receiver side (AMI route
// registered in `handler::ami`) MUST derive from the same constant.
//
// Mismatched names once 404'd every POST and silently dropped all
// queue-event sync (ACD double-assign protection + console call linkage).
pub mod event_etags {
    pub const PRESENCE: &str = "presence";
    pub const LOCATOR: &str = "locator";
    pub const AGENT_STATUS: &str = "agent_status";
    pub const QUEUE: &str = "queue";
    /// Session user-data replication (business context rides every node so a
    /// call that migrates still enriches its events).
    pub const USER_DATA: &str = "user_data";
}

// ── Event source ────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub enum EventSource {
    Local,
    Remote(SocketAddr),
}

impl EventSource {
    pub fn is_local(&self) -> bool {
        matches!(self, EventSource::Local)
    }
}

// ── Addon handler trait ─────────────────────────────────────────────────────

/// Server-observed flow for a SIP WebSocket presence publication.
pub struct WebSocketPublishFlow {
    pub realm: Option<String>,
    pub remote: SipAddr,
    pub home_proxy: Option<SipAddr>,
}

#[async_trait]
pub trait ClusterEventHandler: Send + Sync {
    /// Admit a client PUBLISH before persistence, cluster broadcast and NOTIFY.
    /// Addons may reserve automatic states for their call-bound state machine.
    async fn accepts_presence_publish(
        &self,
        _identity: &str,
        _state: &PresenceState,
        _flow: Option<&WebSocketPublishFlow>,
    ) -> bool {
        true
    }

    /// Admit a peer mirror before it can replace state or notify SIP subscribers.
    async fn accepts_remote_presence(&self, _identity: &str, _state: &PresenceState) -> bool {
        true
    }

    async fn on_locator_event(&self, _event: &LocatorEvent, _source: &EventSource) {}
    async fn on_presence_event(
        &self,
        _identity: &str,
        _old_state: Option<&PresenceState>,
        _state: &PresenceState,
        _source: &EventSource,
    ) {
    }

    /// Agent status change forwarded from a cluster peer.
    ///
    /// Carries the full snapshot needed for ACD scheduling: status, skills,
    /// concurrency, priority, and the originating `instance_id`.
    async fn on_agent_status_event(&self, _msg: &ClusterAgentStatusMessage, _source: &EventSource) {
    }

    /// Queue event forwarded from a cluster peer (enqueue / dequeue / assign).
    async fn on_queue_event(&self, _msg: &ClusterQueueEventMessage, _source: &EventSource) {}

    /// Session user-data change replicated from a cluster peer. `data == None`
    /// means the peer removed the entry (call ended / explicit clear).
    async fn on_user_data_event(&self, _msg: &ClusterUserDataMessage, _source: &EventSource) {}
}

// ── Cluster message types ───────────────────────────────────────────────────

#[cfg(test)]
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "type")]
enum ClusterMessageBody {
    #[serde(rename = "locator")]
    Locator(ClusterLocatorMessage),
    #[serde(rename = "presence")]
    Presence(ClusterPresenceMessage),
    #[serde(rename = "agent_status")]
    AgentStatus(ClusterAgentStatusMessage),
    #[serde(rename = "queue_event")]
    QueueEvent(ClusterQueueEventMessage),
    #[serde(rename = "user_data")]
    UserData(ClusterUserDataMessage),
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ClusterLocatorMessage {
    event: String,
    aor: String,
    registered_aor: Option<String>,
    contact_raw: Option<String>,
    expires: u32,
    destination: Option<String>,
    /// Why the binding disappeared — `"offline"` (transport closed) or
    /// `"expired"` (REGISTER TTL lapsed). Only meaningful for
    /// unregistered/offline events; absent on older peers and on explicit
    /// REGISTER expires=0 relays (deserialized as a plain `Unregistered`),
    /// and never set for registered/refreshed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

impl ClusterLocatorMessage {
    pub fn aor(&self) -> &str {
        &self.aor
    }

    pub fn to_event(&self) -> Option<LocatorEvent> {
        let aor: Uri = self.aor.parse().ok()?;
        let registered_aor = self
            .registered_aor
            .as_deref()
            .and_then(|value| value.parse().ok());
        // Preserve the registration socket across the relay: the CC
        // registrar bridge derives the agent's `client_ip` from
        // `Location.destination` (stamped on cc_*/queue_* events). Dropping
        // it here used to clear the peer's registry entry on every relayed
        // register/refresh, so non-home nodes emitted agent events without
        // `client_ip`.
        //
        // Wire format = `SipAddr`'s Display: `"TRANSPORT host:port"`
        // (registration sockets ALWAYS carry one — UDP/TCP/WSS…) or a bare
        // `"host:port"` on older peers. Parsing with a bare HostWithPort
        // silently failed on the transport prefix, losing the IP again.
        let destination = self.destination.as_deref().and_then(|value| {
            let (transport, hostport) = match value.split_once(' ') {
                Some((token, rest)) => match token.parse::<rsipstack::sip::Transport>() {
                    Ok(transport) => (Some(transport), rest),
                    Err(_) => (None, value),
                },
                None => (None, value),
            };
            rsipstack::sip::HostWithPort::try_from(hostport)
                .ok()
                .map(|addr| rsipstack::transport::SipAddr {
                    r#type: transport,
                    addr,
                })
        });
        let loc = Location {
            aor,
            expires: self.expires,
            registered_aor,
            contact_raw: self.contact_raw.clone(),
            destination,
            ..Default::default()
        };
        match self.event.as_str() {
            "registered" => Some(LocatorEvent::Registered(loc)),
            "refreshed" => Some(LocatorEvent::Refreshed(loc)),
            "unregistered" => match LocatorOfflineReason::parse_wire(self.reason.as_deref()) {
                // A peer relayed a transport-close / TTL-expiry batch —
                // reconstruct it with the original reason so downstream
                // agent events carry the same reason_code as the origin node.
                Some(reason) => Some(LocatorEvent::Offline(vec![loc], reason)),
                // A plain explicit unregistration (REGISTER expires=0).
                None => Some(LocatorEvent::Unregistered(loc)),
            },
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ClusterPresenceMessage {
    identity: String,
    status: String,
    note: Option<String>,
    /// Standard RPID reason, carried across peers. Older peers omit it and
    /// deserialize to `None`; newer peers ignore it for status derivation.
    #[serde(default)]
    reason: Option<String>,
    activity: Option<String>,
    last_updated: i64,
    /// Why the state went offline (`"offline"` / `"expired"` /
    /// `"unregistered"`), stamped by the origin node. `#[default]` keeps
    /// older peers without the field deserializable; they simply report a
    /// reason-free offline.
    #[serde(default)]
    offline_reason: Option<String>,
}

impl ClusterPresenceMessage {
    pub fn identity(&self) -> &str {
        &self.identity
    }

    pub fn to_state(&self) -> Option<PresenceState> {
        let status = PresenceStatus::normalize(&self.status);
        Some(PresenceState {
            status,
            note: self.note.clone(),
            reason: self.reason.clone(),
            activity: self.activity.clone(),
            last_updated: self.last_updated,
            // Peer-mirrored states carry no local PUBLISH TTL; the origin
            // node owns the expiry decision.
            expires_at: None,
            offline_reason: self.offline_reason.clone(),
        })
    }
}

impl From<&LocatorEvent> for ClusterLocatorMessage {
    fn from(ev: &LocatorEvent) -> Self {
        match ev {
            LocatorEvent::Registered(loc) | LocatorEvent::Refreshed(loc) | LocatorEvent::Unregistered(loc) => {
                let event = match ev {
                    LocatorEvent::Registered(_) => "registered",
                    LocatorEvent::Refreshed(_) => "refreshed",
                    _ => "unregistered",
                };
                ClusterLocatorMessage {
                    event: event.to_string(),
                    aor: loc.aor.to_string(),
                    registered_aor: loc.registered_aor.as_ref().map(|aor| aor.to_string()),
                    contact_raw: loc.contact_raw.clone(),
                    expires: loc.expires,
                    destination: loc.destination.as_ref().map(|d| d.to_string()),
                    reason: None,
                }
            }
            LocatorEvent::Offline(locs, reason) => {
                let loc = &locs[0];
                ClusterLocatorMessage {
                    // Wire name stays "unregistered" for backward compatibility
                    // with peers that predate the reason field; the reason
                    // carries the offline/expired distinction.
                    event: "unregistered".to_string(),
                    aor: loc.aor.to_string(),
                    registered_aor: loc.registered_aor.as_ref().map(|aor| aor.to_string()),
                    contact_raw: loc.contact_raw.clone(),
                    expires: loc.expires,
                    destination: loc.destination.as_ref().map(|d| d.to_string()),
                    reason: Some(reason.as_str().to_string()),
                }
            }
        }
    }
}

impl From<(&str, &PresenceState)> for ClusterPresenceMessage {
    fn from((identity, state): (&str, &PresenceState)) -> Self {
        ClusterPresenceMessage {
            identity: identity.to_string(),
            status: state.status.to_string(),
            note: state.note.clone(),
            reason: state.reason.clone(),
            activity: state.activity.clone(),
            last_updated: state.last_updated,
            offline_reason: state.offline_reason.clone(),
        }
    }
}

// ── Agent status message (CC ACD cluster sync) ──────────────────────────────

/// Wire format for agent status changes forwarded between cluster peers.
///
/// Sent on every `AgentRegistry::update_status` so that every node's ACD
/// tick has a cluster-wide view of agent availability.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ClusterAgentStatusMessage {
    pub agent_id: String,
    /// One of: idle / busy / ringing / wrapup / offline / away / dnd, or
    /// `away:<detail>` for a typed break.
    pub status: String,
    /// JSON array of skill names.
    pub skills: serde_json::Value,
    /// JSON map of skill → level.
    pub skill_levels: serde_json::Value,
    pub max_concurrency: i32,
    pub current_calls: i32,
    pub priority: i32,
    /// Which node owns this agent (RUSTPBX_INSTANCE_ID / hostname).
    pub instance_id: String,
    /// Monotonic snapshot revision for stale-write rejection.
    #[serde(default)]
    pub revision: i64,
    /// The owner's shared_status_since (epoch millis). Lets a peer stamp
    /// its memory copy so the next presence reconcile sees the alignment
    /// and skips a writer-pin re-read (P0-2). `0` = unknown — the peer
    /// keeps its current value; the next reconcile pass adopts the row's.
    #[serde(default)]
    pub status_since_ms: i64,
    /// Definition generation (cc_agents.id) at the sender. Peers reject
    /// snapshots from a superseded generation (recreated definitions) —
    /// `0` = a legacy sender without the field; the revision guard alone
    /// applies for those.
    #[serde(default)]
    pub database_id: i64,
}

/// Wire format for ACD queue events forwarded between cluster peers.
///
/// Enables every node's ACD tick to see calls queued on other nodes.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ClusterQueueEventMessage {
    pub action: String,
    pub call_id: String,
    pub queue_id: String,
    pub trace_id: String,
    /// For `assign` actions: the agent_id that claimed the call.
    pub agent_id: Option<String>,
    /// For `enqueue`: the skill group the call is waiting for.
    pub required_skills: Vec<String>,
    pub priority: i32,
}

/// Wire format for session user-data replication between cluster peers.
///
/// The session user data set via REST/`call.set_userdata` is a node-local
/// `DashMap`; without replication a call that migrates to another node emits
/// its `queue_joined` / `call_ringing` / `call_answered` / `call_hangup`
/// without the business context. `data == None` means removal.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ClusterUserDataMessage {
    pub session_id: String,
    /// The full JSON object (replace-all semantics), or `None` to remove.
    #[serde(default)]
    pub data: Option<serde_json::Value>,
}

// ── ClusterEventHub ─────────────────────────────────────────────────────────

pub struct ClusterEventHub {
    locator_events: tokio::sync::broadcast::Sender<LocatorEvent>,
    presence_manager: Arc<PresenceManager>,
    handlers: RwLock<Vec<Arc<dyn ClusterEventHandler>>>,
    /// Cluster AMI sync for non-presence events (locator, agent_status, queue).
    cluster_sync: parking_lot::RwLock<Option<crate::proxy::cluster_sync::ClusterSync>>,
    /// `[cluster].relay_locator_presence_events` wiring (see `config.rs`).
    /// Defaults to true so a hub built without the explicit wiring keeps the
    /// legacy relay; production sets it from the config in `app.rs`.
    relay_locator_presence_events: std::sync::atomic::AtomicBool,
    /// Optional dialog layer used to free subscription dialogs when a remote
    /// Offline/Unregistered event prunes presence/MWI watchers on this node.
    dialog_layer: parking_lot::RwLock<Option<Arc<DialogLayer>>>,
    /// Child of the SIP server's cancel token; used to stop the dispatcher.
    cancel: tokio_util::sync::CancellationToken,
    /// Handle to the background dispatcher task (aborted on drop).
    task_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ClusterEventHub {
    pub fn new(
        locator_events: tokio::sync::broadcast::Sender<LocatorEvent>,
        presence_manager: Arc<PresenceManager>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Self {
        Self {
            locator_events,
            presence_manager,
            handlers: RwLock::new(Vec::new()),
            cluster_sync: parking_lot::RwLock::new(None),
            relay_locator_presence_events: std::sync::atomic::AtomicBool::new(true),
            dialog_layer: parking_lot::RwLock::new(None),
            cancel,
            task_handle: Mutex::new(None),
        }
    }

    pub fn set_cluster_sync(&self, sync: crate::proxy::cluster_sync::ClusterSync) {
        *self.cluster_sync.write() = Some(sync);
    }

    /// Wire the `[cluster].relay_locator_presence_events` decision. When
    /// false, locator events stay local — no fan-out to peers. The
    /// AGENT_STATUS / USER_DATA / QUEUE relays are untouched.
    pub fn set_relay_locator_presence_events(&self, relay: bool) {
        self.relay_locator_presence_events
            .store(relay, std::sync::atomic::Ordering::Relaxed);
    }

    /// Attach the SIP dialog layer so remote unregister/offline can free
    /// subscription dialogs that were pruned from PresenceManager.
    pub fn set_dialog_layer(&self, dialog_layer: Arc<DialogLayer>) {
        *self.dialog_layer.write() = Some(dialog_layer);
    }

    fn remove_subscription_dialogs(&self, dialog_ids: Vec<DialogId>) {
        if dialog_ids.is_empty() {
            return;
        }
        let Some(layer) = self.dialog_layer.read().clone() else {
            debug!(
                count = dialog_ids.len(),
                "Pruned presence subscriptions without dialog_layer; dialogs may linger until expiry"
            );
            return;
        };
        for id in dialog_ids {
            layer.remove_dialog(&id);
        }
    }

    pub fn register_handler(&self, handler: Arc<dyn ClusterEventHandler>) {
        self.handlers.write().push(handler);
    }

    /// Subscribe to local locator events and forward to peers.
    ///
    /// The dispatcher loop listens on `self.cancel` so it stops
    /// deterministically when the server shuts down instead of waiting for
    /// the underlying broadcast channel to close.
    pub async fn start(self: Arc<Self>) {
        let mut rx = self.locator_events.subscribe();
        let cancel = self.cancel.clone();
        let this = self.clone();
        let handle = crate::utils::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    res = rx.recv() => {
                        match res {
                            Ok(event) => {
                                this.dispatch_local_locator_event(event).await;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                warn!("cluster event hub: lagged, missed {} locator events", n);
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                break;
                            }
                        }
                    }
                }
            }
        });
        *self.task_handle.lock() = Some(handle);
    }

    async fn dispatch_local_locator_event(&self, event: LocatorEvent) {
        let source = EventSource::Local;

        // Forward to peers and notify addon handlers.
        //
        // For Offline events (batch of locations), split into individual
        // single-location Offline events (same reason) so that handlers and
        // peers each process every location exactly once.  Previously the
        // full Offline batch was sent to handlers *and* then each location
        // again as Unregistered, causing double-processing. The batch keeps
        // its LocatorOfflineReason so agent events can tell a transport
        // close apart from a TTL expiry.
        if let LocatorEvent::Offline(locs, reason) = &event {
            if !locs.is_empty() {
                for loc in locs.iter() {
                    let single = LocatorEvent::Offline(vec![loc.clone()], *reason);
                    self.notify_locator_handlers(&single, &source).await;
                    self.send_locator_to_peers(&single).await;
                }
                return;
            }
        }

        // For Registered / Unregistered (and empty Offline) events.
        self.notify_locator_handlers(&event, &source).await;
        self.send_locator_to_peers(&event).await;
    }

    /// Remote locator event (from peer MESSAGE).
    pub async fn on_remote_locator_event(&self, event: LocatorEvent, source: EventSource) {
        let pruned = self
            .presence_manager
            .handle_locator_event(event.clone(), &source)
            .await;
        self.remove_subscription_dialogs(pruned);
        self.notify_locator_handlers(&event, &source).await;
    }

    /// Remote presence event (from peer AMI / cluster event).
    pub async fn on_remote_presence_change(
        &self,
        identity: &str,
        state: &PresenceState,
        source: &EventSource,
    ) {
        let handlers: Vec<Arc<dyn ClusterEventHandler>> =
            self.handlers.read().iter().cloned().collect();
        for handler in handlers {
            if !handler.accepts_remote_presence(identity, state).await {
                return;
            }
        }
        let old_state = self
            .presence_manager
            .update_state(identity, state.clone(), source)
            .await;
        self.notify_presence_handlers(identity, old_state.as_ref(), state, source)
            .await;
    }

    /// Notify local handlers of a presence change (from PUBLISH etc).
    /// AMI cluster sync is handled internally by PresenceManager::update_state.
    pub async fn emit_presence_change(
        &self,
        identity: &str,
        old_state: Option<&PresenceState>,
        new_state: &PresenceState,
    ) {
        self.emit_presence_change_from_flow(identity, old_state, new_state, None)
            .await;
    }

    pub(crate) async fn emit_presence_change_from_flow(
        &self,
        identity: &str,
        old_state: Option<&PresenceState>,
        new_state: &PresenceState,
        flow: Option<&WebSocketPublishFlow>,
    ) {
        let publication_lock = self.presence_manager.publication_lock(identity);
        let _publication = publication_lock.lock().await;
        self.emit_presence_change_locked(identity, old_state, new_state, flow)
            .await;
    }

    // The expiry sweeper holds the same identity lock while checking its lease.
    pub(crate) async fn emit_presence_change_locked(
        &self,
        identity: &str,
        old_state: Option<&PresenceState>,
        new_state: &PresenceState,
        flow: Option<&WebSocketPublishFlow>,
    ) {
        let handlers: Vec<Arc<dyn ClusterEventHandler>> =
            self.handlers.read().iter().cloned().collect();
        for handler in handlers {
            if !handler
                .accepts_presence_publish(identity, new_state, flow)
                .await
            {
                return;
            }
        }
        let source = EventSource::Local;
        self.presence_manager
            .update_state(identity, new_state.clone(), &source)
            .await;
        self.notify_presence_handlers(identity, old_state, new_state, &source)
            .await;
    }

    // ── handlers ─────────────────────────────────────────────────────────

    async fn notify_locator_handlers(&self, event: &LocatorEvent, source: &EventSource) {
        let handlers: Vec<Arc<dyn ClusterEventHandler>> =
            self.handlers.read().iter().cloned().collect();
        for h in &handlers {
            h.on_locator_event(event, source).await;
        }
    }

    pub async fn notify_presence_handlers(
        &self,
        identity: &str,
        old_state: Option<&PresenceState>,
        state: &PresenceState,
        source: &EventSource,
    ) {
        let handlers: Vec<Arc<dyn ClusterEventHandler>> =
            self.handlers.read().iter().cloned().collect();
        for h in &handlers {
            h.on_presence_event(identity, old_state, state, source)
                .await;
        }
    }

    // ── send to peers ────────────────────────────────────────────────────

    async fn send_locator_to_peers(&self, event: &LocatorEvent) {
        if !self
            .relay_locator_presence_events
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        self.broadcast_locator(event);
    }

    /// An addon may select a binding change needed by peers even when
    /// routine locator fan-out is disabled. Full relay already covers it.
    pub fn relay_selected_locator_event(&self, event: &LocatorEvent) {
        if !self
            .relay_locator_presence_events
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.broadcast_locator(event);
        }
    }

    fn broadcast_locator(&self, event: &LocatorEvent) {
        let msg = ClusterLocatorMessage::from(event);
        if let Some(ref sync) = *self.cluster_sync.read() {
            sync.broadcast(event_etags::LOCATOR, msg.aor(), &msg);
        }
    }

    /// Broadcast an agent status change to all cluster peers.
    pub async fn send_agent_status_to_peers(&self, msg: &ClusterAgentStatusMessage) {
        if let Some(ref sync) = *self.cluster_sync.read() {
            sync.broadcast(event_etags::AGENT_STATUS, &msg.agent_id, msg);
        }
    }

    /// Broadcast a queue event (enqueue / dequeue / assign / ringing) to all peers.
    pub async fn send_queue_event_to_peers(&self, msg: &ClusterQueueEventMessage) {
        if let Some(ref sync) = *self.cluster_sync.read() {
            sync.broadcast(event_etags::QUEUE, &msg.call_id, msg);
        }
    }

    /// Broadcast a session user-data change (upsert or removal) to all peers.
    ///
    /// Synchronous (fire-and-forget): called from the RWI gateway under its
    /// write lock, so it must not await peer I/O. `ClusterSync::broadcast`
    /// already spawns the delivery task.
    pub fn send_user_data_to_peers(&self, session_id: &str, data: Option<serde_json::Value>) {
        if let Some(ref sync) = *self.cluster_sync.read() {
            let msg = ClusterUserDataMessage {
                session_id: session_id.to_string(),
                data,
            };
            sync.broadcast(event_etags::USER_DATA, session_id, &msg);
        }
    }

    /// Remote agent status event (from peer MESSAGE).
    pub async fn on_remote_agent_status(
        &self,
        msg: ClusterAgentStatusMessage,
        source: EventSource,
    ) {
        let handlers: Vec<Arc<dyn ClusterEventHandler>> =
            self.handlers.read().iter().cloned().collect();
        for h in &handlers {
            h.on_agent_status_event(&msg, &source).await;
        }
    }

    /// Remote queue event (from peer MESSAGE).
    pub async fn on_remote_queue_event(&self, msg: ClusterQueueEventMessage, source: EventSource) {
        let handlers: Vec<Arc<dyn ClusterEventHandler>> =
            self.handlers.read().iter().cloned().collect();
        for h in &handlers {
            h.on_queue_event(&msg, &source).await;
        }
    }

    /// Remote user-data change (from peer AMI).
    pub async fn on_remote_user_data(&self, msg: ClusterUserDataMessage, source: EventSource) {
        let handlers: Vec<Arc<dyn ClusterEventHandler>> =
            self.handlers.read().iter().cloned().collect();
        for h in &handlers {
            h.on_user_data_event(&msg, &source).await;
        }
    }
}

impl Drop for ClusterEventHub {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.task_handle.lock().take() {
            handle.abort();
        }
    }
}

// ── Unit tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::presence::{PresenceManager, PresenceStatus};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::Arc;

    // ── EventSource ─────────────────────────────────────────────────────────

    #[test]
    fn test_event_source_local() {
        let source = EventSource::Local;
        assert!(source.is_local());
    }

    #[test]
    fn test_event_source_remote() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 5060);
        let source = EventSource::Remote(addr);
        assert!(!source.is_local());
    }

    #[test]
    fn test_event_source_local_clone() {
        let source = EventSource::Local;
        assert_eq!(matches!(source.clone(), EventSource::Local), true);
    }

    // ── ClusterLocatorMessage JSON round-trip ───────────────────────────────

    #[test]
    fn test_locator_message_round_trip_registered() {
        let msg = ClusterLocatorMessage {
            event: "registered".to_string(),
            aor: "sip:1001@pbx.local".to_string(),
            registered_aor: Some("sip:1001@pbx.local".to_string()),
            contact_raw: Some("sip:1001@10.0.0.1:5060".to_string()),
            expires: 3600,
            destination: Some("10.0.0.1:5060".to_string()),
            reason: None,
        };


        let body = ClusterMessageBody::Locator(msg);
        let json = serde_json::to_string(&body).unwrap();

        // Parse back
        let parsed: ClusterMessageBody = serde_json::from_str(&json).unwrap();
        match parsed {
            ClusterMessageBody::Locator(m) => {
                assert_eq!(m.event, "registered");
                assert_eq!(m.aor, "sip:1001@pbx.local");
                assert_eq!(m.registered_aor.as_deref(), Some("sip:1001@pbx.local"));
                assert_eq!(m.contact_raw.as_deref(), Some("sip:1001@10.0.0.1:5060"));
                assert_eq!(m.expires, 3600);
                assert_eq!(m.destination.as_deref(), Some("10.0.0.1:5060"));
            }
            _ => panic!("expected Locator variant"),
        }
    }

    /// The relayed `LocatorEvent` must KEEP the registration socket: the CC
    /// registrar bridge derives the agent's `client_ip` from
    /// `Location.destination` on the peer, so `to_event()` dropping it
    /// cleared the peer's registry entry on every relayed register/refresh
    /// and non-home nodes emitted agent events without `client_ip`.
    ///
    /// The wire value is `SipAddr`'s Display — `"TRANSPORT host:port"` —
    /// because registration sockets ALWAYS carry a transport (UDP/TCP/WSS).
    /// Hand-written bare `ip:port` in tests bypassed that and let a
    /// HostWithPort-only parser pass while the real relay stayed broken.
    #[test]
    fn test_locator_message_to_event_preserves_destination() {
        for transport in ["UDP", "WSS"] {
            let wire_value = format!("{transport} 192.0.2.1:51200");
            let msg = ClusterLocatorMessage {
                event: "registered".to_string(),
                aor: "sip:1001@pbx.local".to_string(),
                registered_aor: Some("sip:1001@pbx.local".to_string()),
                contact_raw: Some("sip:1001@10.0.0.1:5060".to_string()),
                expires: 3600,
                destination: Some(wire_value),
                reason: None,
            };

            match msg.to_event() {
                Some(LocatorEvent::Registered(loc)) => {
                    let dest = loc
                        .destination
                        .as_ref()
                        .expect("destination must survive the relay");
                    assert_eq!(dest.addr.to_string(), "192.0.2.1:51200", "{transport}");
                    // The bridge's source-IP extraction sees the client IP
                    // regardless of the transport prefix.
                    assert_eq!(
                        crate::proxy::routing::source_addr_ip(dest).map(|ip| ip.to_string()),
                        Some("192.0.2.1".to_string()),
                        "{transport}: source_addr_ip must see through the prefix"
                    );
                }
                other => panic!("{transport}: expected Registered, got {other:?}"),
            }
        }

        // Full roundtrip from a real SipAddr (Display serialization).
        let mut loc = Location::default();
        loc.aor = "sip:1002@cluster.local".parse().unwrap();
        loc.destination = Some(rsipstack::transport::SipAddr {
            r#type: Some(rsipstack::sip::Transport::Wss),
            addr: rsipstack::sip::HostWithPort::try_from("192.0.2.9:51200").unwrap(),
        });
        let wire =
            ClusterLocatorMessage::from(&LocatorEvent::Registered(loc));
        assert_eq!(
            wire.destination.as_deref(),
            Some("WSS 192.0.2.9:51200"),
            "wire format is SipAddr Display (transport-prefixed)"
        );
        match wire.to_event() {
            Some(LocatorEvent::Registered(loc)) => {
                let dest = loc.destination.as_ref().expect("roundtrip destination");
                assert_eq!(dest.r#type, Some(rsipstack::sip::Transport::Wss));
                assert_eq!(
                    crate::proxy::routing::source_addr_ip(dest).map(|ip| ip.to_string()),
                    Some("192.0.2.9".to_string())
                );
            }
            other => panic!("expected Registered, got {other:?}"),
        }

        // Absent destination (older peer / no socket) stays `None`.
        let bare = ClusterLocatorMessage {
            event: "registered".to_string(),
            aor: "sip:1001@pbx.local".to_string(),
            registered_aor: None,
            contact_raw: None,
            expires: 3600,
            destination: None,
            reason: None,
        };
        match bare.to_event() {
            Some(LocatorEvent::Registered(loc)) => {
                assert!(loc.destination.is_none());
            }
            other => panic!("expected Registered, got {other:?}"),
        }
    }

    #[test]
    fn test_locator_message_round_trip_unregistered() {
        let msg = ClusterLocatorMessage {
            event: "unregistered".to_string(),
            aor: "sip:2001@pbx.local".to_string(),
            registered_aor: None,
            contact_raw: None,
            expires: 0,
            destination: None,
            reason: None,
        };


        let body = ClusterMessageBody::Locator(msg);
        let json = serde_json::to_string(&body).unwrap();

        let parsed: ClusterMessageBody = serde_json::from_str(&json).unwrap();
        match parsed {
            ClusterMessageBody::Locator(m) => {
                assert_eq!(m.event, "unregistered");
                assert_eq!(m.aor, "sip:2001@pbx.local");
                assert_eq!(m.registered_aor, None);
                assert_eq!(m.contact_raw, None);
                assert_eq!(m.expires, 0);
                assert_eq!(m.destination, None);
            }
            _ => panic!("expected Locator variant"),
        }
    }

    #[test]
    fn test_locator_message_json_has_type_field() {
        let msg = ClusterLocatorMessage {
            event: "registered".to_string(),
            aor: "sip:test@x".to_string(),
            registered_aor: None,
            contact_raw: None,
            expires: 60,
            destination: None,
            reason: None,
        };

        let json = serde_json::to_string(&ClusterMessageBody::Locator(msg)).unwrap();
        assert!(json.contains("\"type\":\"locator\""));
    }

    // ── ClusterLocatorMessage → LocatorEvent conversion ─────────────────────

    #[test]
    fn test_locator_message_to_event_registered() {
        let msg = ClusterLocatorMessage {
            event: "registered".to_string(),
            aor: "sip:1001@pbx.local".to_string(),
            registered_aor: Some("sip:1001@pbx.local".to_string()),
            contact_raw: Some("sip:1001@10.0.0.1:5060".to_string()),
            expires: 3600,
            destination: None,
            reason: None,
        };

        let event = msg.to_event().unwrap();
        match event {
            LocatorEvent::Registered(loc) => {
                assert_eq!(loc.aor.to_string(), "sip:1001@pbx.local");
                assert_eq!(
                    loc.registered_aor
                        .as_ref()
                        .map(|uri| uri.to_string())
                        .as_deref(),
                    Some("sip:1001@pbx.local")
                );
                assert_eq!(loc.expires, 3600);
                assert_eq!(loc.contact_raw.unwrap(), "sip:1001@10.0.0.1:5060");
            }
            _ => panic!("expected Registered"),
        }
    }

    #[test]
    fn test_locator_message_to_event_unregistered() {
        let msg = ClusterLocatorMessage {
            event: "unregistered".to_string(),
            aor: "sip:2001@pbx.local".to_string(),
            registered_aor: None,
            contact_raw: None,
            expires: 0,
            destination: None,
            reason: None,
        };

        let event = msg.to_event().unwrap();
        assert!(matches!(event, LocatorEvent::Unregistered(_)));
    }

    #[test]
    fn test_locator_message_to_event_invalid_event_type() {
        let msg = ClusterLocatorMessage {
            event: "unknown_event".to_string(),
            aor: "sip:test@x".to_string(),
            registered_aor: None,
            contact_raw: None,
            expires: 0,
            destination: None,
            reason: None,
        };

        assert!(msg.to_event().is_none());
    }

    // ── ClusterPresenceMessage JSON round-trip ──────────────────────────────

    #[test]
    fn test_presence_message_round_trip_available() {
        let msg = ClusterPresenceMessage {
            identity: "1001".to_string(),
            status: "available".to_string(),
            note: Some("On line".to_string()),
            reason: None,
            activity: None,
            last_updated: 1714000000,
            offline_reason: None,
        };

        let body = ClusterMessageBody::Presence(msg);
        let json = serde_json::to_string(&body).unwrap();

        let parsed: ClusterMessageBody = serde_json::from_str(&json).unwrap();
        match parsed {
            ClusterMessageBody::Presence(m) => {
                assert_eq!(m.identity, "1001");
                assert_eq!(m.status, "available");
                assert_eq!(m.note.as_deref(), Some("On line"));
                assert_eq!(m.activity, None);
                assert_eq!(m.last_updated, 1714000000);
            }
            _ => panic!("expected Presence variant"),
        }
    }

    #[test]
    fn test_presence_message_round_trip_busy() {
        let msg = ClusterPresenceMessage {
            identity: "2001".to_string(),
            status: "busy".to_string(),
            note: Some("In a meeting".to_string()),
            reason: None,
            activity: Some("on-the-phone".to_string()),
            last_updated: 1714000100,
            offline_reason: None,
        };

        let body = ClusterMessageBody::Presence(msg);
        let json = serde_json::to_string(&body).unwrap();

        let parsed: ClusterMessageBody = serde_json::from_str(&json).unwrap();
        match parsed {
            ClusterMessageBody::Presence(m) => {
                assert_eq!(m.identity, "2001");
                assert_eq!(m.status, "busy");
                assert_eq!(m.note.as_deref(), Some("In a meeting"));
                assert_eq!(m.activity.as_deref(), Some("on-the-phone"));
                assert_eq!(m.last_updated, 1714000100);
            }
            _ => panic!("expected Presence variant"),
        }
    }

    #[test]
    fn test_presence_message_json_has_type_field() {
        let msg = ClusterPresenceMessage {
            identity: "x".to_string(),
            status: "offline".to_string(),
            note: None,
            reason: None,
            activity: None,
            last_updated: 0,
            offline_reason: None,
        };
        let json = serde_json::to_string(&ClusterMessageBody::Presence(msg)).unwrap();
        assert!(json.contains("\"type\":\"presence\""));
    }

    // ── ClusterPresenceMessage → PresenceState conversion ───────────────────

    #[test]
    fn test_presence_message_to_state_idle() {
        let msg = ClusterPresenceMessage {
            identity: "1001".to_string(),
            status: "idle".to_string(),
            note: Some("hello".to_string()),
            reason: None,
            activity: None,
            last_updated: 100,
            offline_reason: None,
        };
        let state = msg.to_state().unwrap();
        assert_eq!(state.status, PresenceStatus::Idle);
        assert_eq!(state.note.as_deref(), Some("hello"));
        assert_eq!(state.last_updated, 100);
    }

    #[test]
    fn test_presence_message_to_state_available_backcompat() {
        // Legacy "available" string must still map to Idle.
        let msg = ClusterPresenceMessage {
            identity: "1001".to_string(),
            status: "available".to_string(),
            note: None,
            reason: None,
            activity: None,
            last_updated: 0,
            offline_reason: None,
        };
        let state = msg.to_state().unwrap();
        assert_eq!(state.status, PresenceStatus::Idle);
    }

    #[test]
    fn test_presence_message_to_state_ringing_wrapup() {
        let ringing = ClusterPresenceMessage {
            identity: "1001".to_string(),
            status: "ringing".to_string(),
            note: None,
            reason: None,
            activity: None,
            last_updated: 0,
            offline_reason: None,
        };
        assert_eq!(ringing.to_state().unwrap().status, PresenceStatus::Ringing);

        let wrapup = ClusterPresenceMessage {
            identity: "1001".to_string(),
            status: "wrapup".to_string(),
            note: None,
            reason: None,
            activity: None,
            last_updated: 0,
            offline_reason: None,
        };
        assert_eq!(wrapup.to_state().unwrap().status, PresenceStatus::Wrapup);
    }

    #[test]
    fn test_presence_message_to_state_busy() {
        let msg = ClusterPresenceMessage {
            identity: "1001".to_string(),
            status: "busy".to_string(),
            note: None,
            reason: None,
            activity: None,
            last_updated: 0,
            offline_reason: None,
        };
        let state = msg.to_state().unwrap();
        assert_eq!(state.status, PresenceStatus::Busy);
    }

    #[test]
    fn test_presence_message_to_state_away() {
        let msg = ClusterPresenceMessage {
            identity: "1001".to_string(),
            status: "away".to_string(),
            note: None,
            reason: None,
            activity: None,
            last_updated: 0,
            offline_reason: None,
        };
        let state = msg.to_state().unwrap();
        assert_eq!(state.status, PresenceStatus::Away(String::new()));
    }

    #[test]
    fn test_presence_message_to_state_offline() {
        let msg = ClusterPresenceMessage {
            identity: "1001".to_string(),
            status: "offline".to_string(),
            note: None,
            reason: None,
            activity: None,
            last_updated: 0,
            offline_reason: None,
        };
        let state = msg.to_state().unwrap();
        assert_eq!(state.status, PresenceStatus::Offline);
    }

    #[test]
    fn test_presence_message_to_state_custom_falls_to_away() {
        let msg = ClusterPresenceMessage {
            identity: "test".to_string(),
            status: "lunch".to_string(),
            note: None,
            reason: None,
            activity: None,
            last_updated: 0,
            offline_reason: None,
        };
        let state = msg.to_state().unwrap();
        assert_eq!(state.status, PresenceStatus::Away("lunch".to_string()));
    }

    #[test]
    fn test_presence_message_to_state_away_canonical_detail() {
        let msg = ClusterPresenceMessage {
            identity: "test".to_string(),
            status: "away:lunch".to_string(),
            note: None,
            reason: None,
            activity: None,
            last_updated: 0,
            offline_reason: None,
        };
        let state = msg.to_state().unwrap();
        assert_eq!(state.status, PresenceStatus::Away("lunch".to_string()));
    }

    // ── LocatorEvent → ClusterLocatorMessage conversion ─────────────────────

    #[test]
    fn test_locator_event_to_message_registered() {
        let aor: Uri = "sip:1001@pbx.local".parse().unwrap();
        let registered_aor: Uri = "sip:1001@example.com".parse().unwrap();
        let loc = Location {
            aor: aor.clone(),
            expires: 3600,
            registered_aor: Some(registered_aor),
            contact_raw: Some("sip:1001@10.0.0.1".to_string()),
            destination: None,
            ..Default::default()
        };
        let event = LocatorEvent::Registered(loc);
        let msg = ClusterLocatorMessage::from(&event);
        assert_eq!(msg.event, "registered");
        assert_eq!(msg.aor, "sip:1001@pbx.local");
        assert_eq!(msg.registered_aor.as_deref(), Some("sip:1001@example.com"));
        assert_eq!(msg.expires, 3600);
        assert_eq!(msg.contact_raw.as_deref(), Some("sip:1001@10.0.0.1"));
    }

    #[test]
    fn test_locator_event_to_message_unregistered() {
        let aor: Uri = "sip:2001@pbx.local".parse().unwrap();
        let loc = Location {
            aor: aor.clone(),
            expires: 0,
            contact_raw: None,
            destination: None,
            ..Default::default()
        };
        let event = LocatorEvent::Unregistered(loc);
        let msg = ClusterLocatorMessage::from(&event);
        assert_eq!(msg.event, "unregistered");
        assert_eq!(msg.aor, "sip:2001@pbx.local");
        assert_eq!(msg.expires, 0);
        assert_eq!(msg.contact_raw, None);
    }

    #[test]
    fn test_locator_event_offline_to_message() {
        let aor: Uri = "sip:3001@pbx.local".parse().unwrap();
        let registered_aor: Uri = "sip:3001@example.com".parse().unwrap();
        let loc = Location {
            aor: aor.clone(),
            expires: 0,
            registered_aor: Some(registered_aor),
            contact_raw: Some("sip:3001@10.0.0.3".to_string()),
            destination: None,
            ..Default::default()
        };
        let event = LocatorEvent::Offline(vec![loc], LocatorOfflineReason::TransportClosed);
        let msg = ClusterLocatorMessage::from(&event);
        assert_eq!(msg.event, "unregistered");
        assert_eq!(msg.registered_aor.as_deref(), Some("sip:3001@example.com"));
        assert_eq!(msg.contact_raw.as_deref(), Some("sip:3001@10.0.0.3"));
    }

    /// An Offline event relayed through the cluster wire must reconstruct
    /// with its original reason, so peer-node agent events carry the same
    /// `reason_code` as the origin node.
    #[test]
    fn locator_offline_reason_survives_cluster_round_trip() {
        for (reason, wire) in [
            (LocatorOfflineReason::TransportClosed, "offline"),
            (LocatorOfflineReason::Expired, "expired"),
        ] {
            let loc = Location {
                aor: "sip:4001@pbx.local".parse().unwrap(),
                ..Default::default()
            };
            let event = LocatorEvent::Offline(vec![loc], reason);
            let msg = ClusterLocatorMessage::from(&event);
            assert_eq!(msg.event, "unregistered");
            assert_eq!(msg.reason.as_deref(), Some(wire));

            // JSON round-trip keeps the reason field.
            let body = ClusterMessageBody::Locator(msg);
            let json = serde_json::to_string(&body).unwrap();
            let parsed: ClusterMessageBody = serde_json::from_str(&json).unwrap();
            let ClusterMessageBody::Locator(m) = parsed else {
                panic!("expected Locator variant");
            };
            match m.to_event().unwrap() {
                LocatorEvent::Offline(locs, got) => {
                    assert_eq!(got, reason);
                    assert_eq!(locs.len(), 1);
                    assert_eq!(locs[0].aor.to_string(), "sip:4001@pbx.local");
                }
                other => panic!("expected Offline, got {other:?}"),
            }
        }
    }

    /// A legacy peer (or an explicit REGISTER expires=0 relay) sends
    /// "unregistered" WITHOUT a reason — it must deserialize back to a plain
    /// `Unregistered`, never be misread as an offline transition.
    #[test]
    fn locator_message_without_reason_stays_unregistered() {
        let json = serde_json::json!({
            "type": "locator",
            "event": "unregistered",
            "aor": "sip:5001@pbx.local",
            "expires": 0,
        });
        let parsed: ClusterMessageBody = serde_json::from_value(json).unwrap();
        let ClusterMessageBody::Locator(m) = parsed else {
            panic!("expected Locator variant");
        };
        assert!(matches!(m.to_event().unwrap(), LocatorEvent::Unregistered(_)));
    }

    /// Unknown reason spellings must not fabricate an offline reason either.
    #[test]
    fn locator_message_unknown_reason_stays_unregistered() {
        let json = serde_json::json!({
            "type": "locator",
            "event": "unregistered",
            "aor": "sip:5002@pbx.local",
            "expires": 0,
            "reason": "banished",
        });
        let parsed: ClusterMessageBody = serde_json::from_value(json).unwrap();
        let ClusterMessageBody::Locator(m) = parsed else {
            panic!("expected Locator variant");
        };
        assert!(matches!(m.to_event().unwrap(), LocatorEvent::Unregistered(_)));
    }

    // ── PresenceState → ClusterPresenceMessage conversion ───────────────────

    #[test]
    fn test_presence_state_to_message() {
        let state = PresenceState {
            reason: None,
            status: PresenceStatus::Idle,
            note: Some("online".to_string()),
            activity: Some("idle".to_string()),
            last_updated: 1714001000,
            offline_reason: None,
            ..Default::default()
        };
        let msg = ClusterPresenceMessage::from(("1001", &state));
        assert_eq!(msg.identity, "1001");
        assert_eq!(msg.status, "idle");
        assert_eq!(msg.note.as_deref(), Some("online"));
        assert_eq!(msg.activity.as_deref(), Some("idle"));
        assert_eq!(msg.last_updated, 1714001000);
    }

    #[test]
    fn test_presence_state_to_message_busy() {
        let state = PresenceState {
            reason: None,
            status: PresenceStatus::Busy,
            note: None,
            activity: None,
            last_updated: 0,
            offline_reason: None,
            ..Default::default()
        };
        let msg = ClusterPresenceMessage::from(("2001", &state));
        assert_eq!(msg.status, "busy");
    }

    // ── ClusterEventHandler default implementations ─────────────────────────

    #[tokio::test]
    async fn test_handler_default_impls_compile() {
        struct DummyHandler;
        #[async_trait::async_trait]
        impl ClusterEventHandler for DummyHandler {}

        let handler: Arc<dyn ClusterEventHandler> = Arc::new(DummyHandler);
        let aor: Uri = "sip:test@x".parse().unwrap();
        let loc = Location {
            aor,
            ..Default::default()
        };
        let state = PresenceState::default();
        let source = EventSource::Local;

        // Just verify they run without panic
        handler
            .on_locator_event(&LocatorEvent::Registered(loc), &source)
            .await;
        handler
            .on_presence_event("1001", None, &state, &source)
            .await;
    }

    // ── Hub handler notification ────────────────────────────────────────────

    struct CountingHandler {
        locator_count: std::sync::Mutex<usize>,
        presence_count: std::sync::Mutex<usize>,
    }

    impl CountingHandler {
        fn new() -> Self {
            Self {
                locator_count: std::sync::Mutex::new(0),
                presence_count: std::sync::Mutex::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl ClusterEventHandler for CountingHandler {
        async fn on_locator_event(&self, _event: &LocatorEvent, _source: &EventSource) {
            *self.locator_count.lock().unwrap() += 1;
        }
        async fn on_presence_event(
            &self,
            _identity: &str,
            _old_state: Option<&PresenceState>,
            _state: &PresenceState,
            _source: &EventSource,
        ) {
            *self.presence_count.lock().unwrap() += 1;
        }
    }

    fn make_test_hub() -> Arc<ClusterEventHub> {
        let (locator_tx, _) = tokio::sync::broadcast::channel(4);
        let presence_manager = Arc::new(PresenceManager::new(None));
        Arc::new(ClusterEventHub::new(
            locator_tx,
            presence_manager,
            tokio_util::sync::CancellationToken::new(),
        ))
    }

    fn make_test_location(user: &str) -> (Location, LocatorEvent) {
        let aor: Uri = format!("sip:{}@pbx.local", user).parse().unwrap();
        let loc = Location {
            aor,
            expires: 3600,
            ..Default::default()
        };
        let event = LocatorEvent::Registered(loc.clone());
        (loc, event)
    }

    #[tokio::test]
    async fn test_hub_register_and_notify_locator() {
        let hub = make_test_hub();
        let handler = Arc::new(CountingHandler::new());
        hub.register_handler(handler.clone());

        let (_, event) = make_test_location("1001");
        hub.on_remote_locator_event(event, EventSource::Local).await;

        assert_eq!(*handler.locator_count.lock().unwrap(), 1);
        assert_eq!(*handler.presence_count.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn test_hub_notify_presence() {
        let hub = make_test_hub();
        let handler = Arc::new(CountingHandler::new());
        hub.register_handler(handler.clone());

        let state = PresenceState {
            reason: None,
            status: PresenceStatus::Idle,
            ..Default::default()
        };
        hub.emit_presence_change("1001", None, &state).await;

        assert_eq!(*handler.presence_count.lock().unwrap(), 1);
        assert_eq!(*handler.locator_count.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn test_hub_multiple_handlers() {
        let hub = make_test_hub();
        let h1 = Arc::new(CountingHandler::new());
        let h2 = Arc::new(CountingHandler::new());
        hub.register_handler(h1.clone());
        hub.register_handler(h2.clone());

        let (_, event) = make_test_location("2001");
        hub.on_remote_locator_event(event, EventSource::Local).await;

        assert_eq!(*h1.locator_count.lock().unwrap(), 1);
        assert_eq!(*h2.locator_count.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn test_hub_remote_presence_does_not_write_db() {
        let hub = make_test_hub();
        let identity = "1001";
        let state = PresenceState {
            reason: None,
            status: PresenceStatus::Idle,
            note: Some("remote-test".to_string()),
            ..Default::default()
        };

        let remote_source = EventSource::Remote(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            5060,
        ));

        hub.on_remote_presence_change(identity, &state, &remote_source)
            .await;

        // Memory state should be updated
        let stored = hub.presence_manager.get_state(identity);
        assert_eq!(stored.status, PresenceStatus::Idle);
        assert_eq!(stored.note.as_deref(), Some("remote-test"));
    }

    #[tokio::test]
    async fn test_hub_remote_locator_updates_presence() {
        let hub = make_test_hub();
        let (_, event) = make_test_location("3001");

        // Pre-condition: user is offline
        assert_eq!(
            hub.presence_manager.get_state("3001").status,
            PresenceStatus::Offline
        );

        let remote_source = EventSource::Remote(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            5060,
        ));
        hub.on_remote_locator_event(event, remote_source).await;

        // After receipt, presence should be Idle (Registered from peer)
        let stored = hub.presence_manager.get_state("3001");
        assert_eq!(stored.status, PresenceStatus::Idle);
    }

    #[tokio::test]
    async fn test_hub_remote_offline_prunes_watcher_subscriptions() {
        let hub = make_test_hub();
        let watcher: Uri = "sip:4001@pbx.local".parse().unwrap();
        hub.presence_manager.add_subscriber(
            "4001",
            crate::proxy::presence::Subscriber {
                aor: watcher.clone(),
                dialog_id: rsipstack::dialog::DialogId {
                    call_id: "remote-sub".into(),
                    local_tag: "l".into(),
                    remote_tag: "r".into(),
                },
                expires: std::time::Instant::now() + std::time::Duration::from_secs(3600),
            },
        );
        assert_eq!(hub.presence_manager.subscriber_bindings_len(), 1);

        let loc = Location {
            aor: watcher.clone(),
            registered_aor: Some(watcher),
            ..Default::default()
        };
        let remote_source = EventSource::Remote(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3)),
            5060,
        ));
        hub.on_remote_locator_event(LocatorEvent::Unregistered(loc), remote_source)
            .await;

        assert_eq!(hub.presence_manager.subscriber_bindings_len(), 0);
        assert_eq!(
            hub.presence_manager.get_state("4001").status,
            PresenceStatus::Offline
        );
    }

    #[tokio::test]
    async fn test_hub_local_does_not_double_update() {
        // Verify that local locator events dispatched via hub do NOT
        // call handle_locator_event on the presence manager (that's done
        // by the PresenceModule separately).  The hub only notifies addon
        // handlers and forwards to peers.
        let hub = make_test_hub();
        let handler = Arc::new(CountingHandler::new());
        hub.register_handler(handler.clone());

        let (_, event) = make_test_location("4001");

        // Simulate what the hub's broadcast subscriber does for local events
        // (dispatch_local_locator_event only calls notify handlers + forward,
        // it does NOT call handle_locator_event)
        hub.notify_locator_handlers(&event, &EventSource::Local)
            .await;

        // Handler got notified
        assert_eq!(*handler.locator_count.lock().unwrap(), 1);

        // But presence should NOT have changed (no handle_locator_event called)
        assert_eq!(
            hub.presence_manager.get_state("4001").status,
            PresenceStatus::Offline
        );
    }

    #[tokio::test]
    async fn test_offline_event_no_double_notification() {
        // Regression test: Offline events with N locations must notify
        // handlers exactly N times (once per location), NOT N+1.
        // Previously the full Offline batch was sent to handlers AND then
        // each location was sent individually, causing double-processing.
        let (locator_tx, _) = tokio::sync::broadcast::channel(4);
        let presence_manager = Arc::new(PresenceManager::new(None));
        let hub = Arc::new(ClusterEventHub::new(
            locator_tx.clone(),
            presence_manager,
            tokio_util::sync::CancellationToken::new(),
        ));

        let handler = Arc::new(CountingHandler::new());
        hub.register_handler(handler.clone());

        // Start the hub's broadcast subscriber loop.
        hub.clone().start().await;

        // Send an Offline event with 2 locations.
        let loc1 = Location {
            aor: "sip:5001@pbx.local".parse().unwrap(),
            ..Default::default()
        };
        let loc2 = Location {
            aor: "sip:5002@pbx.local".parse().unwrap(),
            ..Default::default()
        };
        let _ = locator_tx.send(LocatorEvent::Offline(
            vec![loc1, loc2],
            LocatorOfflineReason::TransportClosed,
        ));

        // Give the async dispatch loop time to process.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // Each location should be delivered exactly once as Unregistered.
        // Before the fix this would be 3 (1 Offline batch + 2 individual).
        let count = *handler.locator_count.lock().unwrap();
        assert_eq!(
            count, 2,
            "Offline event with 2 locations must notify handlers exactly 2 times, got {}",
            count
        );
    }

    // ── Full round-trip: LocatorEvent → JSON → LocatorEvent ─────────────────

    #[test]
    fn test_locator_event_full_round_trip() {
        let aor: Uri = "sip:1001@pbx.local".parse().unwrap();
        let registered_aor: Uri = "sip:1001@example.com".parse().unwrap();
        let original_loc = Location {
            aor: aor.clone(),
            expires: 3600,
            registered_aor: Some(registered_aor),
            contact_raw: Some("sip:1001@10.0.0.1:5060;transport=udp".to_string()),
            destination: None,
            ..Default::default()
        };
        let original_event = LocatorEvent::Registered(original_loc);

        // Serialize
        let cluster_msg = ClusterLocatorMessage::from(&original_event);
        let body = ClusterMessageBody::Locator(cluster_msg);
        let json = serde_json::to_vec(&body).unwrap();

        // Deserialize
        let parsed: ClusterMessageBody = serde_json::from_slice(&json).unwrap();
        let reconstructed = match parsed {
            ClusterMessageBody::Locator(m) => m.to_event().unwrap(),
            _ => panic!("wrong variant"),
        };

        // Assert
        assert!(matches!(reconstructed, LocatorEvent::Registered(_)));
        if let LocatorEvent::Registered(loc) = reconstructed {
            assert_eq!(loc.aor, aor);
            assert_eq!(
                loc.registered_aor
                    .as_ref()
                    .map(|uri| uri.to_string())
                    .as_deref(),
                Some("sip:1001@example.com")
            );
            assert_eq!(loc.expires, 3600);
            assert_eq!(
                loc.contact_raw.as_deref(),
                Some("sip:1001@10.0.0.1:5060;transport=udp")
            );
        }
    }

    // ── Full round-trip: PresenceState → JSON → PresenceState ───────────────

    #[test]
    fn test_presence_state_full_round_trip() {
        let original = PresenceState {
            reason: None,
            status: PresenceStatus::Away(String::new()),
            note: Some("Lunch".to_string()),
            activity: Some("meal".to_string()),
            last_updated: 1715000000,
            offline_reason: None,
            ..Default::default()
        };

        // Serialize
        let cluster_msg = ClusterPresenceMessage::from(("1001", &original));
        let body = ClusterMessageBody::Presence(cluster_msg);
        let json = serde_json::to_vec(&body).unwrap();

        // Deserialize
        let parsed: ClusterMessageBody = serde_json::from_slice(&json).unwrap();
        let reconstructed = match parsed {
            ClusterMessageBody::Presence(m) => m.to_state().unwrap(),
            _ => panic!("wrong variant"),
        };

        // Assert
        assert_eq!(reconstructed.status, PresenceStatus::Away(String::new()));
        assert_eq!(reconstructed.note.as_deref(), Some("Lunch"));
        assert_eq!(reconstructed.activity.as_deref(), Some("meal"));
        assert_eq!(reconstructed.last_updated, 1715000000);
    }

    // ── Edge cases ──────────────────────────────────────────────────────────

    #[test]
    fn test_cluster_message_unknown_type_deserialize() {
        // Simulate an unknown JSON type
        let json = r#"{"type":"unknown","payload":"test"}"#;
        let result: Result<ClusterMessageBody, _> = serde_json::from_str(json);
        assert!(result.is_err());
    }

    #[test]
    fn test_locator_message_empty_strings() {
        let msg = ClusterLocatorMessage {
            event: String::new(),
            aor: String::new(),
            registered_aor: None,
            contact_raw: Some(String::new()),
            expires: 0,
            destination: None,
            reason: None,
        };

        assert!(msg.to_event().is_none()); // empty aor is not valid
    }

    #[test]
    fn test_presence_message_empty_status() {
        let msg = ClusterPresenceMessage {
            reason: None,
            identity: "test".to_string(),
            status: String::new(),
            note: None,
            activity: None,
            last_updated: 0,
            offline_reason: None,
        };
        let state = msg.to_state().unwrap();
        assert_eq!(state.status, PresenceStatus::Offline); // unknown -> offline
    }

    // ── ClusterAgentStatusMessage JSON round-trip ───────────────────────────

    #[test]
    fn test_agent_status_message_round_trip() {
        let msg = ClusterAgentStatusMessage {
            database_id: 1,
            agent_id: "agent-001".to_string(),
            status: "idle".to_string(),
            skills: serde_json::json!(["support", "english"]),
            skill_levels: serde_json::json!({"support": 5}),
            max_concurrency: 2,
            current_calls: 0,
            priority: 10,
            instance_id: "node-a".to_string(),
            revision: 1,
            status_since_ms: 42,
        };
        let body = ClusterMessageBody::AgentStatus(msg.clone());
        let json = serde_json::to_string(&body).unwrap();
        let parsed: ClusterMessageBody = serde_json::from_str(&json).unwrap();
        match parsed {
            ClusterMessageBody::AgentStatus(m) => {
                assert_eq!(m.agent_id, "agent-001");
                assert_eq!(m.status, "idle");
                assert_eq!(m.max_concurrency, 2);
                assert_eq!(m.instance_id, "node-a");
                assert_eq!(m.status_since_ms, 42);
            }
            _ => panic!("expected AgentStatus variant"),
        }
    }

    #[test]
    fn test_agent_status_message_tagged_correctly() {
        let msg = ClusterAgentStatusMessage {
            database_id: 1,
            agent_id: "a1".to_string(),
            status: "busy".to_string(),
            skills: serde_json::json!([]),
            skill_levels: serde_json::json!({}),
            max_concurrency: 1,
            current_calls: 1,
            priority: 0,
            instance_id: "node-b".to_string(),
            revision: 2,
            status_since_ms: 0,
        };
        let json = serde_json::to_string(&ClusterMessageBody::AgentStatus(msg)).unwrap();
        assert!(
            json.contains("\"type\":\"agent_status\""),
            "JSON should contain type=agent_status tag, got: {}",
            json
        );
    }

    // ── ClusterQueueEventMessage JSON round-trip ────────────────────────────

    #[test]
    fn test_queue_event_message_round_trip() {
        let msg = ClusterQueueEventMessage {
            action: "enqueue".to_string(),
            call_id: "call-123".to_string(),
            queue_id: "sg_support".to_string(),
            trace_id: "trace-1".to_string(),
            agent_id: None,
            required_skills: vec!["support".to_string()],
            priority: 0,
        };
        let body = ClusterMessageBody::QueueEvent(msg.clone());
        let json = serde_json::to_string(&body).unwrap();
        let parsed: ClusterMessageBody = serde_json::from_str(&json).unwrap();
        match parsed {
            ClusterMessageBody::QueueEvent(m) => {
                assert_eq!(m.action, "enqueue");
                assert_eq!(m.call_id, "call-123");
                assert_eq!(m.queue_id, "sg_support");
                assert!(m.agent_id.is_none());
            }
            _ => panic!("expected QueueEvent variant"),
        }
    }

    #[test]
    fn test_queue_event_assign_message() {
        let msg = ClusterQueueEventMessage {
            action: "assign".to_string(),
            call_id: "call-456".to_string(),
            queue_id: "sg_sales".to_string(),
            trace_id: "trace-2".to_string(),
            agent_id: Some("agent-007".to_string()),
            required_skills: vec![],
            priority: 5,
        };
        let json = serde_json::to_string(&ClusterMessageBody::QueueEvent(msg)).unwrap();
        assert!(
            json.contains("\"type\":\"queue_event\""),
            "JSON should contain type=queue_event tag, got: {}",
            json
        );
        assert!(json.contains("\"agent_id\":\"agent-007\""));
    }

    /// REGRESSION: the URL that `ClusterSync::broadcast` produces for a queue
    /// event (`AmiPeer::ami_url` + the etag used by
    /// `send_queue_event_to_peers`) must match a route registered on the
    /// peer's AMI router (`handler::ami`), or the POST 404s and
    /// `cluster_sync` silently drops it (`Ok(_) => {}` treats any completed
    /// response — including 404 — as success).
    ///
    /// Both sides derive from [`event_etags`]; this test pins the full
    /// URL → route → handler chain (it FAILED with 404 before the fix: the
    /// broadcast etag was `queue_event` while the route was `queue`).
    #[tokio::test]
    async fn queue_event_broadcast_url_reaches_ami_route() {
        use axum::extract::State;
        use axum::http::StatusCode;
        use axum::routing::post;
        use axum::{Json, Router};
        use tower::ServiceExt;

        // ── Production broadcast side ───────────────────────────────────
        // The etag `send_queue_event_to_peers` passes to ClusterSync.
        let broadcast_etag = event_etags::QUEUE;
        let peer = crate::proxy::cluster_sync::AmiPeer {
            addr: "10.0.0.9".to_string(),
            ami_port: 8081,
            ami_path: String::new(),
            sip_addr: "10.0.0.9".to_string(),
        };
        let url = peer.ami_url(broadcast_etag);
        // "http://host/cluster/event/<etag>" → "/cluster/event/<etag>"
        let url_path = format!("/{}", url.splitn(4, '/').nth(3).unwrap().to_string());

        // ── Production receiver side (route as registered in ami.rs) ────
        let route_path = format!("/cluster/event/{}", event_etags::QUEUE);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        async fn spy_handler(
            State(tx): State<tokio::sync::mpsc::UnboundedSender<ClusterQueueEventMessage>>,
            Json(msg): Json<ClusterQueueEventMessage>,
        ) -> StatusCode {
            let _ = tx.send(msg);
            StatusCode::OK
        }
        let app: Router = Router::new()
            .route(&route_path, post(spy_handler))
            .with_state(tx);

        let msg = ClusterQueueEventMessage {
            action: "ringing".to_string(),
            call_id: "sess-r1".to_string(),
            queue_id: "support".to_string(),
            trace_id: "trace-r1".to_string(),
            agent_id: Some("bob".to_string()),
            required_skills: vec![],
            priority: 0,
        };
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(&url_path)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&msg).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "broadcast URL must hit the AMI route — a 404 here means the peer \
             silently drops the event (handler never runs)"
        );
        let received = rx.recv().await.expect("handler must deliver the event");
        assert_eq!(received.action, "ringing");
        assert_eq!(received.call_id, "sess-r1");
        assert_eq!(received.agent_id.as_deref(), Some("bob"));
    }

    // ── ClusterUserDataMessage JSON round-trip ──────────────────────────────

    #[test]
    fn test_user_data_message_round_trip() {
        let msg = ClusterUserDataMessage {
            session_id: "sess-1".to_string(),
            data: Some(serde_json::json!({"crm_id": "C-1"})),
        };
        let body = ClusterMessageBody::UserData(msg.clone());
        let json = serde_json::to_string(&body).unwrap();
        let parsed: ClusterMessageBody = serde_json::from_str(&json).unwrap();
        match parsed {
            ClusterMessageBody::UserData(m) => {
                assert_eq!(m.session_id, "sess-1");
                assert_eq!(m.data.unwrap()["crm_id"], "C-1");
            }
            _ => panic!("expected UserData variant"),
        }
    }

    #[test]
    fn test_user_data_removal_serializes_as_null_and_tagged() {
        let msg = ClusterUserDataMessage {
            session_id: "sess-1".to_string(),
            data: None,
        };
        let json = serde_json::to_string(&ClusterMessageBody::UserData(msg)).unwrap();
        assert!(
            json.contains("\"type\":\"user_data\""),
            "JSON should contain type=user_data tag, got: {json}"
        );
        assert!(
            json.contains("\"data\":null"),
            "removal must serialize data as null, got: {json}"
        );
    }

    /// Same URL→route pin as the queue event: the broadcast etag must match a
    /// route registered in `handler::ami`, or the peer POST 404s and the
    /// replication silently drops.
    #[tokio::test]
    async fn user_data_broadcast_url_reaches_ami_route() {
        use axum::extract::State;
        use axum::http::StatusCode;
        use axum::routing::post;
        use axum::{Json, Router};
        use tower::ServiceExt;

        let broadcast_etag = event_etags::USER_DATA;
        let peer = crate::proxy::cluster_sync::AmiPeer {
            addr: "10.0.0.9".to_string(),
            ami_port: 8081,
            ami_path: String::new(),
            sip_addr: "10.0.0.9".to_string(),
        };
        let url = peer.ami_url(broadcast_etag);
        let url_path = format!("/{}", url.splitn(4, '/').nth(3).unwrap().to_string());

        let route_path = format!("/cluster/event/{}", event_etags::USER_DATA);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        async fn spy_handler(
            State(tx): State<tokio::sync::mpsc::UnboundedSender<ClusterUserDataMessage>>,
            Json(msg): Json<ClusterUserDataMessage>,
        ) -> StatusCode {
            let _ = tx.send(msg);
            StatusCode::OK
        }
        let app: Router = Router::new()
            .route(&route_path, post(spy_handler))
            .with_state(tx);

        let msg = ClusterUserDataMessage {
            session_id: "sess-u1".to_string(),
            data: Some(serde_json::json!({"ticket": "T-9"})),
        };
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(&url_path)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&msg).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "broadcast URL must hit the AMI route — a 404 here means the peer \
             silently drops the replication"
        );
        let received = rx.recv().await.expect("handler must deliver the event");
        assert_eq!(received.session_id, "sess-u1");
        assert_eq!(received.data.unwrap()["ticket"], "T-9");
    }

    /// `[cluster].relay_locator_presence_events = false` keeps locator events
    /// off the peer wire while local handlers still see every event. The
    /// mirror test below pins the legacy flag-on behavior.
    #[tokio::test]
    async fn locator_relay_disabled_keeps_events_off_peers_but_local_handlers_fire() {
        use axum::extract::State;
        use axum::routing::post;
        use axum::{Json, Router};

        // Spy peer counting locator posts on the AMI route.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ClusterLocatorMessage>();
        async fn spy(
            State(tx): State<tokio::sync::mpsc::UnboundedSender<ClusterLocatorMessage>>,
            Json(msg): Json<ClusterLocatorMessage>,
        ) -> axum::http::StatusCode {
            let _ = tx.send(msg);
            axum::http::StatusCode::OK
        }
        let route_path = format!("/cluster/event/{}", event_etags::LOCATOR);
        let app: Router = Router::new().route(&route_path, post(spy)).with_state(tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let (locator_tx, _) = tokio::sync::broadcast::channel(4);
        let hub = Arc::new(ClusterEventHub::new(
            locator_tx.clone(),
            Arc::new(PresenceManager::new(None)),
            tokio_util::sync::CancellationToken::new(),
        ));
        hub.set_relay_locator_presence_events(false);
        hub.set_cluster_sync(crate::proxy::cluster_sync::ClusterSync::new(
            reqwest::Client::new(),
            vec![crate::proxy::cluster_sync::AmiPeer {
                addr: "127.0.0.1".to_string(),
                ami_port: port,
                ami_path: String::new(),
                sip_addr: "127.0.0.1".to_string(),
            }],
        ));
        let counter = Arc::new(CountingHandler::new());
        hub.register_handler(counter.clone());
        hub.clone().start().await;

        let (_, event) = make_test_location("1001");
        locator_tx.send(event).unwrap();

        // Local handlers must still see the event.
        let mut seen_local = false;
        for _ in 0..40 {
            if *counter.locator_count.lock().unwrap() >= 1 {
                seen_local = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            seen_local,
            "disabling the relay must not gate the local handler fan-out"
        );

        // The peer must stay silent: no locator POST within the window.
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        assert!(
            rx.try_recv().is_err(),
            "relay_locator_presence_events = false must not deliver locator events to peers"
        );
    }

    /// Mirror of the test above with the legacy flag on: the gate is the only
    /// thing the flag controls, and flag on restores today's behavior.
    #[tokio::test]
    async fn locator_relay_enabled_still_reaches_peers() {
        use axum::extract::State;
        use axum::routing::post;
        use axum::{Json, Router};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ClusterLocatorMessage>();
        async fn spy(
            State(tx): State<tokio::sync::mpsc::UnboundedSender<ClusterLocatorMessage>>,
            Json(msg): Json<ClusterLocatorMessage>,
        ) -> axum::http::StatusCode {
            let _ = tx.send(msg);
            axum::http::StatusCode::OK
        }
        let route_path = format!("/cluster/event/{}", event_etags::LOCATOR);
        let app: Router = Router::new().route(&route_path, post(spy)).with_state(tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let (locator_tx, _) = tokio::sync::broadcast::channel(4);
        let hub = Arc::new(ClusterEventHub::new(
            locator_tx.clone(),
            Arc::new(PresenceManager::new(None)),
            tokio_util::sync::CancellationToken::new(),
        ));
        hub.set_relay_locator_presence_events(true);
        hub.set_cluster_sync(crate::proxy::cluster_sync::ClusterSync::new(
            reqwest::Client::new(),
            vec![crate::proxy::cluster_sync::AmiPeer {
                addr: "127.0.0.1".to_string(),
                ami_port: port,
                ami_path: String::new(),
                sip_addr: "127.0.0.1".to_string(),
            }],
        ));
        hub.clone().start().await;

        let (_, event) = make_test_location("1001");
        locator_tx.send(event).unwrap();

        let delivered = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await;
        assert!(
            matches!(delivered, Ok(Some(_))),
            "flag on must restore the legacy locator relay to peers"
        );
    }

    /// A selected relay (an addon's binding change that peers need even
    /// with routine fan-out off) is additive, never a second copy: with the
    /// full relay on, the routine fan-out already carries the event.
    #[tokio::test]
    async fn selected_relay_is_not_repeated_while_the_full_relay_is_on() {
        use axum::extract::State;
        use axum::routing::post;
        use axum::{Json, Router};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ClusterLocatorMessage>();
        async fn spy(
            State(tx): State<tokio::sync::mpsc::UnboundedSender<ClusterLocatorMessage>>,
            Json(msg): Json<ClusterLocatorMessage>,
        ) -> axum::http::StatusCode {
            let _ = tx.send(msg);
            axum::http::StatusCode::OK
        }
        let route_path = format!("/cluster/event/{}", event_etags::LOCATOR);
        let app: Router = Router::new().route(&route_path, post(spy)).with_state(tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let (locator_tx, _) = tokio::sync::broadcast::channel(4);
        let hub = Arc::new(ClusterEventHub::new(
            locator_tx.clone(),
            Arc::new(PresenceManager::new(None)),
            tokio_util::sync::CancellationToken::new(),
        ));
        hub.set_relay_locator_presence_events(true);
        hub.set_cluster_sync(crate::proxy::cluster_sync::ClusterSync::new(
            reqwest::Client::new(),
            vec![crate::proxy::cluster_sync::AmiPeer {
                addr: "127.0.0.1".to_string(),
                ami_port: port,
                ami_path: String::new(),
                sip_addr: "127.0.0.1".to_string(),
            }],
        ));
        hub.clone().start().await;

        let (_, event) = make_test_location("1001");
        locator_tx.send(event.clone()).unwrap();
        hub.relay_selected_locator_event(&event);

        let delivered = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await;
        assert!(matches!(delivered, Ok(Some(_))), "the full relay carries the event");
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        assert!(
            rx.try_recv().is_err(),
            "exactly one copy reaches the peer"
        );
    }

    /// The other cell of the same contract: with routine fan-out off, the
    /// selected relay is the one path that still reaches peers.
    #[tokio::test]
    async fn selected_relay_reaches_peers_while_routine_fan_out_is_off() {
        use axum::extract::State;
        use axum::routing::post;
        use axum::{Json, Router};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ClusterLocatorMessage>();
        async fn spy(
            State(tx): State<tokio::sync::mpsc::UnboundedSender<ClusterLocatorMessage>>,
            Json(msg): Json<ClusterLocatorMessage>,
        ) -> axum::http::StatusCode {
            let _ = tx.send(msg);
            axum::http::StatusCode::OK
        }
        let route_path = format!("/cluster/event/{}", event_etags::LOCATOR);
        let app: Router = Router::new().route(&route_path, post(spy)).with_state(tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let (locator_tx, _) = tokio::sync::broadcast::channel(4);
        let hub = Arc::new(ClusterEventHub::new(
            locator_tx,
            Arc::new(PresenceManager::new(None)),
            tokio_util::sync::CancellationToken::new(),
        ));
        hub.set_relay_locator_presence_events(false);
        hub.set_cluster_sync(crate::proxy::cluster_sync::ClusterSync::new(
            reqwest::Client::new(),
            vec![crate::proxy::cluster_sync::AmiPeer {
                addr: "127.0.0.1".to_string(),
                ami_port: port,
                ami_path: String::new(),
                sip_addr: "127.0.0.1".to_string(),
            }],
        ));
        hub.clone().start().await;

        let (_, event) = make_test_location("1002");
        hub.relay_selected_locator_event(&event);

        let delivered = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await;
        assert!(
            matches!(delivered, Ok(Some(_))),
            "a selected binding change still reaches peers with fan-out off"
        );
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        assert!(rx.try_recv().is_err(), "exactly one copy");
    }

    /// The locator/presence gate must not over-block: AGENT_STATUS (the
    /// channel peers converge CC agent state from) still relays with the
    /// locator relay disabled.
    #[tokio::test]
    async fn agent_status_relay_survives_locator_relay_disabled() {
        use axum::extract::State;
        use axum::routing::post;
        use axum::{Json, Router};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ClusterAgentStatusMessage>();
        async fn spy(
            State(tx): State<tokio::sync::mpsc::UnboundedSender<ClusterAgentStatusMessage>>,
            Json(msg): Json<ClusterAgentStatusMessage>,
        ) -> axum::http::StatusCode {
            let _ = tx.send(msg);
            axum::http::StatusCode::OK
        }
        let route_path = format!("/cluster/event/{}", event_etags::AGENT_STATUS);
        let app: Router = Router::new().route(&route_path, post(spy)).with_state(tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let hub = make_test_hub();
        hub.set_relay_locator_presence_events(false);
        hub.set_cluster_sync(crate::proxy::cluster_sync::ClusterSync::new(
            reqwest::Client::new(),
            vec![crate::proxy::cluster_sync::AmiPeer {
                addr: "127.0.0.1".to_string(),
                ami_port: port,
                ami_path: String::new(),
                sip_addr: "127.0.0.1".to_string(),
            }],
        ));

        let msg = ClusterAgentStatusMessage {
            database_id: 1,
            agent_id: "agent-001".to_string(),
            status: "idle".to_string(),
            skills: serde_json::json!(["support"]),
            skill_levels: serde_json::json!({"support": 5}),
            max_concurrency: 2,
            current_calls: 0,
            priority: 10,
            instance_id: "node-a".to_string(),
            revision: 1,
            status_since_ms: 42,
        };
        hub.send_agent_status_to_peers(&msg).await;

        let delivered = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await;
        assert!(
            matches!(delivered, Ok(Some(_))),
            "AGENT_STATUS must still relay while the locator relay is disabled"
        );
    }

    /// End-to-end: node A's hub broadcasts a user-data update over
    /// `ClusterSync`; a mock peer (node B's AMI route) applies it to node B's
    /// gateway, so B's own events can enrich with A's business context.
    #[tokio::test]
    async fn user_data_replication_reaches_peer_gateway() {
        use crate::rwi::{RwiGateway, RwiGatewayRef};
        use axum::extract::State;
        use axum::routing::post;
        use axum::{Json, Router};
        use parking_lot::RwLock as PlRwLock;

        // Node B gateway + receiver that applies replicated changes.
        let gateway_b: RwiGatewayRef = Arc::new(PlRwLock::new(RwiGateway::new()));
        let gw_for_handler = gateway_b.clone();
        async fn apply(
            State(gw): State<RwiGatewayRef>,
            Json(msg): Json<ClusterUserDataMessage>,
        ) -> axum::http::StatusCode {
            gw.write().apply_remote_user_data(&msg.session_id, msg.data);
            axum::http::StatusCode::OK
        }
        let app: Router = Router::new()
            .route("/cluster/event/user_data", post(apply))
            .with_state(gw_for_handler);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        // Node A hub wired to the peer.
        let hub = make_test_hub();
        let peer = crate::proxy::cluster_sync::AmiPeer {
            addr: "127.0.0.1".to_string(),
            ami_port: port,
            ami_path: String::new(),
            sip_addr: "127.0.0.1".to_string(),
        };
        hub.set_cluster_sync(crate::proxy::cluster_sync::ClusterSync::new(
            reqwest::Client::new(),
            vec![peer],
        ));

        hub.send_user_data_to_peers("sess-1", Some(serde_json::json!({"crm_id": "C-1"})));
        let mut seen = false;
        for _ in 0..60 {
            if gateway_b
                .read()
                .get_user_data(&"sess-1".to_string())
                .contains_key("crm_id")
            {
                seen = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(seen, "peer gateway must receive the replicated user data");

        // Removal replicates too.
        hub.send_user_data_to_peers("sess-1", None);
        let mut cleared = false;
        for _ in 0..60 {
            if gateway_b
                .read()
                .get_user_data(&"sess-1".to_string())
                .is_empty()
            {
                cleared = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(cleared, "peer gateway must drop the removed user data");
    }
}
