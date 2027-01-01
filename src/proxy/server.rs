use super::{
    FnCreateProxyModule, ProxyAction, ProxyModule,
    data::ProxyDataContext,
    locator::{Locator, create_locator_with_migrate},
    user::{UserBackend, build_user_backend},
};
use crate::{
    auth::{jwt_auth_backend::JwtAuthBackend, jwt_validator::JwtValidator},
    auto_external_ip,
    call::{MediaConfig, TransactionCookie, policy::FrequencyLimiter},
    callrecord::{
        CallRecordOverflowHandler, CallRecordSender,
        sipflow::{SipFlow, SipFlowBuilder},
    },
    config::{
        ClusterConfig, ClusterPeer, MediaProxyMode, NetworkProfile, ProxyConfig, RecordingPolicy,
        RtpConfig, SipContactConfig, SipFlowConfig,
    },
    proxy::{
        FnCreateRouteInvite,
        active_call_registry::ActiveProxyCallRegistry,
        auth::AuthBackend,
        call::CallRouter,
        cluster_event::ClusterEventHub,
        locator::{
            DialogTargetLocator, LocatorEvent, LocatorEventLock, LocatorEventSender,
            TransportInspectorLocator, sweep_offline_locations,
        },
        presence::PresenceManager,
    },
    sipflow::SipFlowBackend,
    sipflow::backend::create_backend,
};
use anyhow::{Result, anyhow};
use arc_swap::ArcSwap;
use dashmap::DashMap;
use rsipstack::sip::prelude::HeadersExt;
use rsipstack::sip::{Auth, Param, Transport};
use rsipstack::{
    EndpointBuilder,
    dialog::dialog_layer::DialogLayer,
    sip::HostWithPort,
    transaction::{
        Endpoint, TransactionReceiver,
        endpoint::{EndpointOption, MessageInspector},
        transaction::Transaction,
    },
    transport::{
        SipAddr, SipConnection, TcpListenerConnection, TlsConfig, TlsListenerConnection,
        TransportLayer, WebSocketListenerConnection, udp::UdpConnection,
    },
};

use sea_orm::DatabaseConnection;
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::select;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

pub struct SipServerInner {
    pub cancel_token: CancellationToken,
    pub http_client: reqwest::Client,
    pub rtp_config: ArcSwap<RtpConfig>,
    pub sip_contact_config: ArcSwap<SipContactConfig>,
    /// Named `[[network_profile]]` overrides (for trunks and HTTP routes).
    pub network_profiles: ArcSwap<Vec<NetworkProfile>>,
    /// Pre-resolved default network profile: either the named profile selected
    /// by `default_network_profile`, or generated from top-level global config.
    pub default_network_profile: ArcSwap<NetworkProfile>,
    pub media_proxy: ArcSwap<MediaProxyMode>,
    pub proxy_config: ArcSwap<ProxyConfig>,
    pub data_context: Arc<ProxyDataContext>,
    /// Shared routing state (round-robin counters + policy guard) used by the
    /// inbound route path and by app/transfer/RWI-originated legs that opt into
    /// routing via `route_outbound_leg`. `CallModule::new` replaces the initial
    /// value with the one it constructs (which carries the policy guard).
    pub routing_state: Arc<parking_lot::RwLock<Arc<crate::call::RoutingState>>>,
    pub database: Option<DatabaseConnection>,
    pub user_backend: Box<dyn UserBackend>,
    pub auth_backend: Vec<Box<dyn AuthBackend>>,
    pub registration_response_hook: Option<Arc<dyn super::registrar::RegistrationResponseHook>>,
    pub call_router: Option<Box<dyn CallRouter>>,
    pub dialplan_inspectors: Arc<
        parking_lot::RwLock<
            Vec<Arc<crate::proxy::routing::inspector_stack::OrderedDialplanInspector>>,
        >,
    >,
    pub locator: Arc<Box<dyn Locator>>,
    pub callrecord_sender: Arc<arc_swap::ArcSwapOption<CallRecordSender>>,
    pub callrecord_overflow: Option<Arc<dyn CallRecordOverflowHandler>>,
    pub endpoint: Endpoint,
    /// Startup-only snapshot of this node's listener addresses (host
    /// pre-formatted, port as `u16`), captured after every transport is bound
    /// but before any remote connection can exist. `Endpoint::get_addrs()`
    /// also mixes in every tracked remote connection — including the
    /// ever-growing WS/UDP peer cache — so hot-path checks such as
    /// `is_same_realm` must compare against this snapshot instead; otherwise
    /// each call clones and stringifies thousands of remote addresses.
    pub local_listen_addrs: Vec<(String, Option<u16>)>,
    pub dialog_layer: Arc<DialogLayer>,
    /// Drain-time idle-connection registry: close handles + Call-ID
    /// attribution for every bridged WS/WSS connection. Populated by ws.rs;
    /// consumed by the eviction loop the drain starts.
    pub drain_conns: Arc<crate::proxy::drain::DrainConns>,
    /// Idempotence guard for the eviction loop: drain mode can be entered
    /// from several entry points (signal, AMI /shutdown, boot flag) and the
    /// loop must spawn exactly once per process.
    pub drain_eviction_started: std::sync::atomic::AtomicBool,
    pub create_route_invites: Vec<FnCreateRouteInvite>,
    pub ignore_out_of_dialog_request: bool,
    pub locator_events: Option<LocatorEventSender>,
    pub locator_event_lock: LocatorEventLock,
    /// Top-level realtime presets, snapshotted when each call session is created.
    pub realtime_presets: ArcSwap<Option<Vec<crate::config::RealtimePreset>>>,
    pub sipflow_config: Arc<arc_swap::ArcSwap<Option<SipFlowConfig>>>,
    pub recording_policy: Arc<arc_swap::ArcSwap<Option<RecordingPolicy>>>,
    pub sip_flow: Option<SipFlow>,
    pub active_call_registry: Arc<ActiveProxyCallRegistry>,
    /// Relayed REFER (REFER-Replaces chain) replacements still awaited:
    /// keyed by the REPLACED dialog's bare Call-ID, armed when the REFER is
    /// relayed to the transferee UA and consumed when the replacement
    /// INVITE(Replaces) arrives. A final 2xx NOTIFY whose entry is still
    /// present means the UA reported success WITHOUT the replacement ever
    /// materializing here (observed: sipbot accepts the REFER and NOTIFYs
    /// 200 vacuously) — the transfer must fall back to the transfer room
    /// instead of tearing down both original dialogs and killing the media.
    pub(crate) relayed_refer_replacements: DashMap<String, std::time::Instant>,
    pub frequency_limiter: Option<Arc<dyn FrequencyLimiter>>,
    pub call_record_hooks: Arc<Vec<Box<dyn crate::callrecord::CallRecordHook>>>,
    pub runnings_tx: Arc<AtomicUsize>,
    pub storage: Option<crate::storage::Storage>,
    pub presence_manager: Arc<PresenceManager>,
    pub addon_registry: Option<Arc<crate::addons::registry::AddonRegistry>>,
    pub bans: Option<Arc<crate::security::BanStore>>,
    pub rwi_gateway: Option<crate::rwi::RwiGatewayRef>,
    /// IVR step trace collector (set by IVR Editor addon, accessed by StepIvrApp).
    pub ivr_trace: Option<Arc<crate::call::app::ivr::trace::IvrTraceCollector>>,
    pub tls_listener: Option<rsipstack::transport::TlsListenerConnection>,
    /// Every transport connection bound at startup (UDP sockets, TCP/TLS/WS
    /// listeners). The rolling handover closes them (cancel token + remove
    /// from the transport layer) without touching the media runtime.
    /// Empty outside rolling builds.
    pub bound_transports: std::sync::Mutex<Vec<SipConnection>>,
    pub conference_manager: Arc<crate::call::runtime::ConferenceManager>,
    pub conference_server: Arc<crate::call::runtime::ConferenceServer>,
    pub agent_registry: Option<Arc<dyn crate::call::app::agent_registry::AgentRegistry>>,
    /// Optional hook for enriching resolved agent locations before dialing (e.g. injecting
    /// CC / CRM headers for screen-pop).  Registered by the cc addon via proxy_server_hook.
    pub queue_location_enricher: Option<Arc<dyn crate::proxy::call::QueueLocationEnricher>>,
    /// CC quick-route feature-code resolver (`*81<sg-id>` / `*82<ivr-name>` /
    /// `*83<room-id>` → internal transfer targets). Consulted by the
    /// inbound-REFER hand-off.
    pub quick_route_resolver:
        Option<Arc<dyn crate::proxy::call::QuickRouteResolver>>,
    /// Subscribers for REFER NOTIFY events from SipSession.
    pub transfer_notify_subscribers:
        Arc<tokio::sync::Mutex<Vec<crate::call::domain::ReferNotifyTx>>>,
    /// Cluster event hub for local event dispatch to addon handlers.
    pub cluster_event_hub: Option<Arc<ClusterEventHub>>,
    /// SIP peer IPs for cluster auth bypass.
    pub cluster_peer_ips: Vec<IpAddr>,
    /// Full `[cluster].peers` entries (addr/sip_port/ami_port) for AMI forwards.
    pub cluster_peers: Vec<crate::config::ClusterPeer>,
    /// Cluster self address resolved from `[cluster].peers` at startup by matching
    /// the local endpoint listener against peer `addr:sip_port` entries. Used as
    /// the `home_proxy` stamped on registrations so cluster peers route INVITEs to
    /// this node's cluster-internal (reachable) address rather than a NAT/external
    /// address. `None` in single-node mode (no `[cluster]` peers), falling back to
    /// `default_contact_uri()`.
    pub cluster_self_addr: Option<SipAddr>,
    /// Cluster-wide session location registry (which node owns which call).
    /// Backend selected by `[cluster].session_registry_backend`; no-op when
    /// cluster is not configured.
    pub session_registry: crate::call::runtime::SessionRegistryRef,
    /// The SAME registry behind a TTL+LRU read cache, consulted by the
    /// owner-routed forwarding paths only. Everything that must observe the
    /// registry the moment this node itself writes it (session lifecycle,
    /// consult routing, cc owner routing, e2e polling) reads
    /// `session_registry` directly; the cache exists because a forwarded
    /// userdata op behind a caller budget of three seconds cannot afford one
    /// or two shared-DB point queries per request (perf review A060/A062).
    pub forward_registry: crate::call::runtime::SessionRegistryRef,
    /// Keeps the owning node's sessions alive (single batch update per tick).
    /// Mutex-wrapped so the rolling handover can stop the heartbeat without
    /// owning the server struct (`RollingRuntime::begin_handover`).
    pub session_registry_heartbeat:
        std::sync::Mutex<Option<crate::call::runtime::NodeHeartbeat>>,
    /// Trunk health check states (populated by trunk_health background loop).
    pub trunk_health: Option<crate::proxy::trunk_health::HealthStateMap>,
    /// Session lifecycle hooks (connected, held, unheld, ended).
    pub session_hooks: Arc<Vec<Arc<dyn crate::proxy::proxy_call::session_hooks::CallSessionHook>>>,
    /// Resolved contact username (from config or random hex).
    pub contact_username: String,
    /// Resolved CNAME for SDP ssrc attributes (from config or random hex).
    pub rtc_cname: String,
    /// Live emergency routing config, shared with `EmergencyInspector` so a
    /// hot-reload updates the numbers/trunk without restarting.
    pub emergency_config: ArcSwap<Option<crate::config::EmergencyConfig>>,
    /// Last applied `[rwi_webhook]` snapshot; `reload_proxy_config` compares
    /// against it to decide whether the webhook handler must be restarted.
    pub rwi_webhook_config: ArcSwap<Option<crate::config::LocatorWebhookConfig>>,
}

fn random_hex() -> String {
    format!("{:016x}", rand::random::<u64>())
}

pub type SipServerRef = Arc<SipServerInner>;

#[derive(Clone)]
pub struct SipServer {
    pub inner: SipServerRef,
    modules: Arc<Vec<Box<dyn ProxyModule>>>,
}

pub(crate) fn build_global_default_network_profile(
    rtp: &RtpConfig,
    sip: &SipContactConfig,
) -> NetworkProfile {
    NetworkProfile {
        id: crate::config::DEFAULT_NETWORK_PROFILE_ID.to_string(),
        label: Some("Default".to_string()),
        description: Some("Derived from top-level RTP/SIP Contact settings".to_string()),
        external_ip: rtp.external_ip.clone(),
        auto_external_ip: rtp.auto_external_ip.clone(),
        sip_external_ip: sip.sip_external_ip.clone(),
        auto_sip_external_ip: sip.auto_sip_external_ip.clone(),
        local_networks: sip.local_networks.iter().map(ToString::to_string).collect(),
        contact_lan_use_bind: sip.contact_lan_use_bind,
        sip_contact_always_bind: sip.sip_contact_always_bind,
        bind_ip: rtp.bind_ip.clone(),
        rtp_start_port: rtp.start_port,
        rtp_end_port: rtp.end_port,
    }
}

fn resolve_default_network_profile(
    profiles: &[NetworkProfile],
    default_id: Option<&str>,
    rtp: &RtpConfig,
    sip: &SipContactConfig,
) -> NetworkProfile {
    default_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .and_then(|id| profiles.iter().find(|p| p.id == id).cloned())
        .unwrap_or_else(|| build_global_default_network_profile(rtp, sip))
}

pub struct SipServerBuilder {
    rtp_config: Option<RtpConfig>,
    sip_contact_config: Option<SipContactConfig>,
    network_profiles: Option<Vec<NetworkProfile>>,
    default_network_profile_id: Option<String>,
    config: Arc<ProxyConfig>,
    cancel_token: Option<CancellationToken>,
    http_client: Option<reqwest::Client>,
    user_backend: Option<Box<dyn UserBackend>>,
    auth_backend: Vec<Box<dyn AuthBackend>>,
    registration_response_hook: Option<Arc<dyn super::registrar::RegistrationResponseHook>>,
    call_router: Option<Box<dyn CallRouter>>,
    module_fns: HashMap<String, FnCreateProxyModule>,
    locator: Option<Box<dyn Locator>>,
    /// Externally-provided session registry (embedder backend, e.g. an
    /// embedder-provided registry implementation). Takes precedence over the
    /// `[cluster].session_registry_backend` selection when set.
    session_registry: Option<crate::call::runtime::SessionRegistryRef>,
    callrecord_sender: Option<Arc<arc_swap::ArcSwapOption<CallRecordSender>>>,
    callrecord_overflow: Option<Arc<dyn CallRecordOverflowHandler>>,
    message_inspectors: Vec<Box<dyn MessageInspector>>,
    dialplan_inspectors: Vec<Arc<crate::proxy::routing::inspector_stack::OrderedDialplanInspector>>,
    create_route_invites: Vec<FnCreateRouteInvite>,
    database: Option<DatabaseConnection>,
    data_context: Option<Arc<ProxyDataContext>>,
    ignore_out_of_dialog_request: bool,
    locator_events: Option<LocatorEventSender>,
    frequency_limiter: Option<Arc<dyn FrequencyLimiter>>,
    call_record_hooks: Vec<Box<dyn crate::callrecord::CallRecordHook>>,
    storage: Option<crate::storage::Storage>,
    realtime_presets: Option<Vec<crate::config::RealtimePreset>>,
    sipflow_config: Option<SipFlowConfig>,
    /// Shared sipflow config slot (takes precedence over `sipflow_config`);
    /// lets the app share one live config handle between the server, the
    /// upload hooks and the console.
    sipflow_config_slot: Option<crate::callrecord::sipflow_upload::SipFlowConfigSlot>,
    /// Credential-scope cipher for trunk auth values (DB columns + generated
    /// trunks doc). Threaded from the app state; `None` = passthrough.
    credential_cipher: Option<Arc<dyn rustpbx_crypto::FieldCipher>>,
    /// Shared recording policy slot; the upload hook observes reloads through
    /// the same handle the server stores to.
    recording_policy_slot: Option<crate::callrecord::recording_upload::RecordingPolicySlot>,
    /// Pre-built SipFlow backend (takes precedence over sipflow_config).
    sipflow_backend: Option<Arc<dyn SipFlowBackend>>,
    no_bind: bool,
    /// Addon registry for accessing call applications (voicemail, ivr, etc.)
    addon_registry: Option<Arc<crate::addons::registry::AddonRegistry>>,
    bans: Option<Arc<crate::security::BanStore>>,
    /// RWI gateway to wire into the server for call-app factory use.
    rwi_gateway: Option<crate::rwi::RwiGatewayRef>,
    ivr_trace: Option<Arc<crate::call::app::ivr::trace::IvrTraceCollector>>,
    /// AgentRegistry for agent management and presence state.
    agent_registry: Option<Arc<dyn crate::call::app::agent_registry::AgentRegistry>>,
    queue_location_enricher: Option<Arc<dyn crate::proxy::call::QueueLocationEnricher>>,
    quick_route_resolver: Option<Arc<dyn crate::proxy::call::QuickRouteResolver>>,
    skip_migrate: bool,
    /// Cluster peer SocketAddrs for inter-node sync (derived from Config.cluster).
    cluster_peers: Vec<SocketAddr>,
    /// Original `[cluster]` config (peers etc.) used to resolve the self peer
    /// address at build time for `home_proxy` stamping.
    cluster_config: Option<ClusterConfig>,
    /// Media policy for deciding when to anchor media.
    /// Trunk health check states (shared map populated by background loop).
    trunk_health: Option<crate::proxy::trunk_health::HealthStateMap>,
    /// Session lifecycle hooks registered via [`SipServerBuilder::with_session_hook`].
    session_hooks: Vec<Arc<dyn crate::proxy::proxy_call::session_hooks::CallSessionHook>>,
    /// Rolling handover runtime (None unless `[rolling] enabled`). When
    /// present, UDP transports are created through the rolling pump
    /// (per-datagram forward hook) and listeners are retained in
    /// `SipServerInner::bound_transports` for the handover-time close.
    rolling: Option<Arc<crate::rolling::RollingRuntime>>,
}

impl SipServerBuilder {
    pub fn new(config: Arc<ProxyConfig>) -> Self {
        Self {
            config,
            rtp_config: None,
            sip_contact_config: None,
            network_profiles: None,
            default_network_profile_id: None,
            cancel_token: None,
            http_client: None,
            user_backend: None,
            auth_backend: Vec::new(),
            registration_response_hook: None,
            call_router: None,
            module_fns: HashMap::new(),
            locator: None,
            session_registry: None,
            callrecord_sender: None,
            callrecord_overflow: None,
            message_inspectors: Vec::new(),
            dialplan_inspectors: Vec::new(),
            create_route_invites: Vec::new(),
            database: None,
            data_context: None,
            ignore_out_of_dialog_request: true,
            locator_events: None,
            frequency_limiter: None,
            call_record_hooks: Vec::new(),
            storage: None,
            realtime_presets: None,
            sipflow_config: None,
            sipflow_config_slot: None,
            credential_cipher: None,
            recording_policy_slot: None,
            sipflow_backend: None,
            no_bind: false,
            addon_registry: None,
            bans: None,
            rwi_gateway: None,
            ivr_trace: None,
            agent_registry: None,
            queue_location_enricher: None,
            quick_route_resolver: None,
            skip_migrate: false,
            cluster_peers: Vec::new(),
            cluster_config: None,
            trunk_health: None,
            session_hooks: Vec::new(),
            rolling: None,
        }
    }

    pub fn with_rolling(
        mut self,
        rolling: Option<Arc<crate::rolling::RollingRuntime>>,
    ) -> Self {
        self.rolling = rolling;
        self
    }

    pub fn with_cluster_peers(mut self, peers: Vec<SocketAddr>) -> Self {
        self.cluster_peers = peers;
        self
    }

    pub fn with_cluster_config(mut self, config: Option<ClusterConfig>) -> Self {
        self.cluster_config = config;
        self
    }

    pub fn with_realtime_presets(mut self, presets: Option<Vec<crate::config::RealtimePreset>>) -> Self {
        self.realtime_presets = presets;
        self
    }

    pub fn with_sipflow_config(mut self, config: Option<SipFlowConfig>) -> Self {
        self.sipflow_config = config;
        self
    }

    /// Share a live sipflow config slot (takes precedence over
    /// `with_sipflow_config`). Hot-reloads that store into this slot are
    /// observed by the upload hooks and the console.
    /// Attach the credential-scope cipher (from `CipherHandles.credential`).
    pub fn with_credential_cipher(
        mut self,
        cipher: Arc<dyn rustpbx_crypto::FieldCipher>,
    ) -> Self {
        self.credential_cipher = Some(cipher);
        self
    }

    pub fn with_sipflow_config_slot(
        mut self,
        slot: crate::callrecord::sipflow_upload::SipFlowConfigSlot,
    ) -> Self {
        self.sipflow_config_slot = Some(slot);
        self
    }

    /// Share a live recording policy slot with the upload hook.
    pub fn with_recording_policy_slot(
        mut self,
        slot: crate::callrecord::recording_upload::RecordingPolicySlot,
    ) -> Self {
        self.recording_policy_slot = Some(slot);
        self
    }

    /// Use a pre-built SipFlow backend (takes precedence over `with_sipflow_config`).
    /// This allows sharing a single backend instance with other components, e.g.
    /// `SipFlowUploadHook`, avoiding duplicate writers to the same spool directory.
    pub fn with_sipflow_backend(mut self, backend: Option<Arc<dyn SipFlowBackend>>) -> Self {
        self.sipflow_backend = backend;
        self
    }

    pub fn with_no_bind(mut self, no_bind: bool) -> Self {
        self.no_bind = no_bind;
        self
    }

    pub fn with_user_backend(mut self, user_backend: Box<dyn UserBackend>) -> Self {
        self.user_backend = Some(user_backend);
        self
    }

    pub fn with_auth_backend(mut self, auth_backend: Box<dyn AuthBackend>) -> Self {
        self.auth_backend.push(auth_backend);
        self
    }

    pub fn with_registration_response_hook(
        mut self,
        hook: Arc<dyn super::registrar::RegistrationResponseHook>,
    ) -> Self {
        self.registration_response_hook = Some(hook);
        self
    }

    pub fn with_dialplan_inspector_entry(
        mut self,
        entry: crate::proxy::routing::inspector_stack::OrderedDialplanInspector,
    ) -> Self {
        self.dialplan_inspectors.push(Arc::new(entry));
        self
    }

    /// Apply `routing_stack.toml` overrides and sort the inspector chain.
    pub fn finalize_dialplan_inspectors(mut self, config: &crate::config::Config) -> Self {
        let file = crate::proxy::routing::stack::load_routing_stack_file(config);
        for entry in &mut self.dialplan_inspectors {
            if let Some(entry) = Arc::get_mut(entry) {
                crate::proxy::routing::stack::apply_overrides_to_inspector_meta(
                    &entry.id,
                    &mut entry.enabled,
                    &mut entry.priority,
                    &mut entry.eval_mode,
                    &file,
                );
            }
        }
        crate::proxy::routing::inspector_stack::sort_inspector_entries(
            &mut self.dialplan_inspectors,
        );
        self
    }

    pub fn with_locator(mut self, locator: Box<dyn Locator>) -> Self {
        self.locator = Some(locator);
        self
    }

    /// Inject an externally-provided session registry (embedder backend,
    /// e.g. an embedder-provided backend). Takes precedence over the
    /// `[cluster].session_registry_backend` selection and works with or
    /// without `[cluster]` peers — a `NodeHeartbeat` is spawned for the
    /// injected registry too so its rows stay fresh while the node holds
    /// live sessions (kept alive through a rolling drain, since the
    /// heartbeat owns its own cancellation token).
    pub fn with_session_registry(
        mut self,
        registry: crate::call::runtime::SessionRegistryRef,
    ) -> Self {
        self.session_registry = Some(registry);
        self
    }

    /// Pre-built data context (trunk registrar, NAT inspector, session-id
    /// correlation): lets a test harness share ONE context across two server
    /// instances the way a cluster pair does in production.
    pub fn with_data_context(mut self, data_context: Arc<ProxyDataContext>) -> Self {
        self.data_context = Some(data_context);
        self
    }

    pub fn with_cancel_token(mut self, cancel_token: CancellationToken) -> Self {
        self.cancel_token = Some(cancel_token);
        self
    }

    pub fn with_http_client(mut self, http_client: reqwest::Client) -> Self {
        self.http_client = Some(http_client);
        self
    }

    pub fn with_create_route_invite(mut self, f: FnCreateRouteInvite) -> Self {
        self.create_route_invites.push(f);
        self
    }

    pub fn register_module(mut self, name: &str, module_fn: FnCreateProxyModule) -> Self {
        self.module_fns.insert(name.to_lowercase(), module_fn);
        self
    }

    pub fn with_callrecord_sender(mut self, callrecord_sender: Option<CallRecordSender>) -> Self {
        self.callrecord_sender = Some(Arc::new(arc_swap::ArcSwapOption::new(
            callrecord_sender.map(Arc::new),
        )));
        self
    }

    pub fn with_callrecord_sender_slot(
        mut self,
        callrecord_sender: Arc<arc_swap::ArcSwapOption<CallRecordSender>>,
    ) -> Self {
        self.callrecord_sender = Some(callrecord_sender);
        self
    }

    pub fn with_callrecord_overflow(
        mut self,
        callrecord_overflow: Option<Arc<dyn CallRecordOverflowHandler>>,
    ) -> Self {
        self.callrecord_overflow = callrecord_overflow;
        self
    }

    pub fn with_message_inspector(mut self, inspector: Box<dyn MessageInspector>) -> Self {
        self.message_inspectors.push(inspector);
        self
    }

    pub fn with_rtp_config(mut self, config: RtpConfig) -> Self {
        self.rtp_config = Some(config);
        self
    }

    pub fn with_sip_contact_config(mut self, config: SipContactConfig) -> Self {
        self.sip_contact_config = Some(config);
        self
    }

    pub fn with_network_profiles(
        mut self,
        profiles: Vec<NetworkProfile>,
        default_id: Option<String>,
    ) -> Self {
        self.network_profiles = Some(profiles);
        self.default_network_profile_id = default_id;
        self
    }

    pub fn with_database_connection(mut self, db: DatabaseConnection) -> Self {
        self.database = Some(db);
        self
    }

    pub fn with_call_record_hooks(
        mut self,
        hooks: Vec<Box<dyn crate::callrecord::CallRecordHook>>,
    ) -> Self {
        self.call_record_hooks = hooks;
        self
    }

    pub fn with_storage(mut self, storage: crate::storage::Storage) -> Self {
        self.storage = Some(storage);
        self
    }

    pub fn with_addon_registry(
        mut self,
        registry: Option<Arc<crate::addons::registry::AddonRegistry>>,
    ) -> Self {
        self.addon_registry = registry;
        self
    }

    pub fn with_bans(mut self, bans: Option<Arc<crate::security::BanStore>>) -> Self {
        self.bans = bans;
        self
    }

    pub fn with_rwi_gateway(mut self, gateway: crate::rwi::RwiGatewayRef) -> Self {
        self.rwi_gateway = Some(gateway);
        self
    }

    pub fn with_agent_registry(
        mut self,
        registry: Arc<dyn crate::call::app::agent_registry::AgentRegistry>,
    ) -> Self {
        self.agent_registry = Some(registry);
        self
    }

    pub fn with_queue_location_enricher(
        mut self,
        enricher: Arc<dyn crate::proxy::call::QueueLocationEnricher>,
    ) -> Self {
        self.queue_location_enricher = Some(enricher);
        self
    }

    pub fn with_quick_route_resolver(
        mut self,
        resolver: Arc<dyn crate::proxy::call::QuickRouteResolver>,
    ) -> Self {
        self.quick_route_resolver = Some(resolver);
        self
    }

    /// Register a session lifecycle hook. Multiple hooks can be added; they are
    /// called in registration order.
    pub fn with_session_hook(
        mut self,
        hook: Arc<dyn crate::proxy::proxy_call::session_hooks::CallSessionHook>,
    ) -> Self {
        self.session_hooks.push(hook);
        self
    }

    pub fn with_skip_migrate(mut self, skip: bool) -> Self {
        self.skip_migrate = skip;
        self
    }

    pub async fn build(mut self) -> Result<SipServer> {
        let http_client = match self.http_client.take() {
            Some(client) => client,
            None => crate::http_util::build_keepalive_client(None, None)?,
        };
        let user_backend = if let Some(backend) = self.user_backend {
            backend
        } else {
            match build_user_backend(self.config.as_ref(), self.credential_cipher.clone()).await {
                Ok(backend) => backend,
                Err(e) => {
                    warn!(
                        "failed to create user backend: {} {:?}",
                        e, &self.config.user_backends
                    );
                    return Err(e);
                }
            }
        };

        // Build JWT auth backend if configured
        let mut auth_backend = self.auth_backend;
        if let Some(ref jwt_cfg) = self.config.jwt_auth {
            if jwt_cfg.enabled {
                let validator = JwtValidator::new(jwt_cfg);
                let local_ub = if jwt_cfg.check_local_user {
                    match build_user_backend(self.config.as_ref(), self.credential_cipher.clone()).await {
                        Ok(ub) => Some(ub),
                        Err(e) => {
                            warn!("failed to create user backend for JWT auth: {}", e);
                            None
                        }
                    }
                } else {
                    None
                };
                let jwt_backend =
                    JwtAuthBackend::new(validator, local_ub, jwt_cfg.sip_header_name.clone());
                info!(
                    header = %jwt_cfg.sip_header_name,
                    check_local = jwt_cfg.check_local_user,
                    "JWT auth backend enabled"
                );
                auth_backend.push(Box::new(jwt_backend));
            }
        }

        // Build HTTP token auth backend from user_backends config
        for backend_cfg in &self.config.user_backends {
            if let crate::config::UserBackendConfig::Http {
                url,
                method,
                username_field,
                realm_field,
                request_uri_field,
                headers,
                sip_headers,
                token_header: Some(token_hdr),
                http_timeout_ms,
                http_retry_count,
                http_retry_delay_ms,
                token_cache_ttl_secs,
                token_cache_size,
            } = backend_cfg
            {
                let http_backend = crate::proxy::user_http::HttpUserBackend::new(
                    url,
                    method,
                    username_field,
                    realm_field,
                    request_uri_field,
                    headers,
                    sip_headers,
                    &Some(token_hdr.clone()),
                    http_timeout_ms,
                    http_retry_count,
                    http_retry_delay_ms,
                );
                let cache_ttl = Duration::from_secs(token_cache_ttl_secs.unwrap_or(0));
                let cache_size = token_cache_size.unwrap_or(10000);
                let token_backend = crate::auth::http_token_auth_backend::HttpTokenAuthBackend::new(
                    http_backend,
                    token_hdr.clone(),
                    cache_ttl,
                    cache_size,
                );
                info!(
                    header = %token_hdr,
                    cache_ttl_secs = token_cache_ttl_secs.unwrap_or(0),
                    "HTTP token auth backend enabled"
                );
                auth_backend.push(Box::new(token_backend));
            }
        }

        let locator = if let Some(locator) = self.locator {
            locator
        } else {
            match create_locator_with_migrate(&self.config.locator, !self.skip_migrate).await {
                Ok(locator) => locator,
                Err(e) => {
                    warn!("failed to create locator: {} {:?}", e, self.config.locator);
                    return Err(e);
                }
            }
        };
        let locator = Arc::new(locator);
        let mut rtp_config = self.rtp_config.unwrap_or_default();
        let mut sip_contact_config = self.sip_contact_config.unwrap_or_default();
        let network_profiles = self.network_profiles.unwrap_or_default();
        let default_network_profile_id = self.default_network_profile_id;
        let cancel_token = self.cancel_token.unwrap_or_default();
        let config = self.config.clone();
        #[cfg(unix)]
        log_rlimit_nofile().await;
        let transport_layer = TransportLayer::new(cancel_token.clone());
        match config.stream_idle_timeout {
            Some(secs) => {
                transport_layer.set_stream_idle_timeout(std::time::Duration::from_secs(secs));
                info!(
                    secs,
                    "configured stream (TCP/TLS/WS) idle timeout (0 = disabled)"
                );
            }
            None => info!(
                default_secs = rsipstack::transport::transport_layer::DEFAULT_STREAM_IDLE_TIMEOUT_MS / 1000,
                "stream idle timeout not configured, using default"
            ),
        }
        if let Some(ca_path) = config.tls_ca_certificates.as_deref()
            && !ca_path.trim().is_empty()
        {
            let ca_path = ca_path.trim();
            let ca_certs = tokio::fs::read(ca_path).await.map_err(|e| {
                anyhow!(
                    "failed to read outbound SIP/TLS CA certificates {}: {}",
                    ca_path,
                    e
                )
            })?;
            transport_layer.set_tls_config(TlsConfig {
                ca_certs: Some(ca_certs),
                ..Default::default()
            });
            info!(
                path = ca_path,
                "configured outbound SIP/TLS CA certificates"
            );
        }
        // Clone of TLS listener for hot-reload support (initialized inside if !self.no_bind block)
        let mut tls_listener_clone: Option<rsipstack::transport::TlsListenerConnection> = None;
        // Rolling builds retain every transport for the handover-time close.
        let mut bound_transports: Vec<SipConnection> = Vec::new();

        let mut local_addrs: HashSet<SocketAddr> = HashSet::new();

        if !self.no_bind {
            let local_addr = config
                .addr
                .parse::<IpAddr>()
                .map_err(|e| anyhow!("failed to parse local ip address: {}", e))?;

            // Auto-detect external IP if not manually configured
            if rtp_config.external_ip.is_none() {
                if let Some(ref url) = rtp_config.auto_external_ip {
                    match auto_external_ip::detect_external_ip(url).await {
                        Ok(ip) => {
                            warn!(
                                "auto_external_ip: detected {} from '{}'",
                                ip,
                                if url.is_empty() {
                                    auto_external_ip::DEFAULT_AUTO_EXTERNAL_IP_URL
                                } else {
                                    url
                                }
                            );
                            rtp_config.external_ip = Some(ip.to_string());
                        }
                        Err(e) => {
                            warn!("auto_external_ip: detection failed: {}", e);
                        }
                    }
                }
            }

            if sip_contact_config.sip_external_ip.is_none() {
                if let Some(ref url) = sip_contact_config.auto_sip_external_ip {
                    match auto_external_ip::detect_external_ip(url).await {
                        Ok(ip) => {
                            warn!(
                                "auto_sip_external_ip: detected {} from '{}'",
                                ip,
                                if url.is_empty() {
                                    auto_external_ip::DEFAULT_AUTO_EXTERNAL_IP_URL
                                } else {
                                    url
                                }
                            );
                            sip_contact_config.sip_external_ip = Some(ip.to_string());
                        }
                        Err(e) => {
                            warn!("auto_sip_external_ip: detection failed: {}", e);
                        }
                    }
                }
            }

            let external_ip = match rtp_config.external_ip {
                Some(ref s) => Some(
                    s.parse::<IpAddr>()
                        .map_err(|e| anyhow!("failed to parse external ip address {}: {}", s, e))?,
                ),
                None => None,
            };

            if local_addr.is_unspecified()
                && rtp_config.external_ip.is_none()
                && sip_contact_config.sip_external_ip.is_none()
                && sip_contact_config.auto_sip_external_ip.is_none()
            {
                warn!(
                    bind = %config.addr,
                    "SIP bind addr is a wildcard with no external_ip/sip_external_ip configured; \
                     Contact headers will fall back to a detected local interface IP. \
                     Set sip_external_ip (or external_ip) so peers can route in-dialog \
                     requests (BYE, re-INVITE) back to this server"
                );
            }

            if config.all_udp_ports().is_empty()
                && config.tcp_port.is_none()
                && config.tls_port.is_none()
                && config.ws_port.is_none()
            {
                return Err(anyhow::anyhow!(
                    "No port specified, please specify at least one port: udp, tcp, tls, ws"
                ));
            }

            for udp_port in config.all_udp_ports() {
                let local_addr = SocketAddr::new(local_addr, udp_port);
                let external_addr = external_ip
                    .as_ref()
                    .map(|ip| SocketAddr::new(*ip, udp_port));
                let udp_conn = if let Some(rolling) = &self.rolling {
                    // Rolling: a REAL UdpConnection (unreliable semantics,
                    // per-datagram peer address) whose socket the runtime also
                    // keeps for relay_egress. Pre-transaction relay decisions
                    // live in the endpoint's transport inspector.
                    crate::rolling::create_udp_transport(
                        local_addr,
                        external_addr,
                        rolling.udp_close_token(),
                        rolling,
                    )
                    .await?
                } else {
                    // Bind ourselves and attach: the decorator normalizes
                    // scheme-less Request-URIs on the recv path (0.5.1's
                    // rsipstack 0.7 parsed them leniently; rsipstack 0.8
                    // drops them, starving legacy soft clients).
                    let std_socket = rsipstack::platform::net::socket_for(
                        local_addr,
                        socket2::Type::DGRAM,
                        socket2::Protocol::UDP,
                    )
                    .map_err(|e| {
                        anyhow!("Failed to create UDP socket {}: {}", local_addr, e)
                    })?;
                    std_socket
                        .set_nonblocking(true)
                        .map_err(|e| anyhow!("UDP socket {}: {}", local_addr, e))?;
                    std_socket
                        .bind(&local_addr.into())
                        .map_err(|e| anyhow!("Failed to bind UDP {}: {}", local_addr, e))?;
                    let tokio_socket =
                        tokio::net::UdpSocket::from_std(std_socket.into())?;
                    let conn: std::sync::Arc<
                        dyn rsipstack::platform::net::UdpSocket,
                    > = std::sync::Arc::new(
                        crate::proxy::scheme_lenient_udp::SchemeLenientUdpSocket::new(
                            std::sync::Arc::new(tokio_socket),
                        ),
                    );
                    let inner = rsipstack::transport::udp::UdpInner {
                        conn,
                        addr: rsipstack::transport::SipAddr {
                            r#type: Some(Transport::Udp),
                            addr: rsipstack::transport::SipConnection::resolve_bind_address(
                                local_addr,
                            )
                            .into(),
                        },
                    };
                    let udp_conn = UdpConnection::attach(
                        inner,
                        external_addr,
                        Some(cancel_token.child_token()),
                    )
                    .await;
                    let conn: SipConnection = udp_conn.into();
                    info!("start proxy, udp port: {}", udp_port);
                    conn
                };
                if self.rolling.is_some() {
                    bound_transports.push(udp_conn.clone());
                }
                transport_layer.add_transport(udp_conn.clone());
                local_addrs.insert(local_addr);
            }

            if let Some(tcp_port) = config.tcp_port {
                let local_addr = SocketAddr::new(local_addr, tcp_port);
                let external_addr = external_ip
                    .as_ref()
                    .map(|ip| SocketAddr::new(*ip, tcp_port));
                let tcp_conn = TcpListenerConnection::new(local_addr.into(), external_addr)
                    .await
                    .map_err(|e| anyhow!("Failed to create TCP connection: {}", e))?;
                info!("start proxy, tcp port: {}", tcp_conn.get_addr());
                let conn: SipConnection = tcp_conn.into();
                if self.rolling.is_some() {
                    bound_transports.push(conn.clone());
                }
                transport_layer.add_transport(conn);
                local_addrs.insert(local_addr);
            }

            if let Some(tls_port) = config.tls_port {
                let local_addr = SocketAddr::new(local_addr, tls_port);
                let external_addr = external_ip
                    .as_ref()
                    .map(|ip| SocketAddr::new(*ip, tls_port));

                let cert_path = config
                    .ssl_certificate
                    .as_ref()
                    .ok_or_else(|| anyhow!("ssl_certificate is required for tls transport"))?;

                let key_path = config
                    .ssl_private_key
                    .as_ref()
                    .ok_or_else(|| anyhow!("ssl_private_key is required for tls transport"))?;

                let mut well_done = true;
                if !std::path::Path::new(cert_path).exists() {
                    well_done = false;
                    warn!("ssl_certificate file does not exist: {}", cert_path);
                }

                if !std::path::Path::new(key_path).exists() {
                    well_done = false;
                    warn!("ssl_private_key file does not exist: {}", key_path);
                }

                if well_done {
                    match async {
                        let cert = tokio::fs::read(cert_path)
                            .await
                            .map_err(|e| anyhow!("failed to read cert: {}", e))?;
                        let key = tokio::fs::read(key_path)
                            .await
                            .map_err(|e| anyhow!("failed to read key: {}", e))?;
                        Ok::<_, anyhow::Error>((cert, key))
                    }
                    .await
                    {
                        Ok((cert_data, key_data)) => {
                            let tls_config = TlsConfig {
                                cert: Some(cert_data),
                                key: Some(key_data),
                                client_cert: None,
                                client_key: None,
                                ca_certs: None,
                                sni_hostname: None,
                            };
                            match TlsListenerConnection::new(
                                local_addr.into(),
                                external_addr,
                                tls_config,
                            )
                            .await
                            {
                                Ok(conn) => {
                                    info!(
                                        "start proxy, tls port: {} cert: {}, key: {}",
                                        conn.get_addr(),
                                        cert_path,
                                        key_path
                                    );
                                    // Clone for hot-reload support
                                    tls_listener_clone = Some(conn.clone());
                                    let sip_conn: SipConnection = conn.into();
                                    if self.rolling.is_some() {
                                        bound_transports.push(sip_conn.clone());
                                    }
                                    transport_layer.add_transport(sip_conn);
                                    local_addrs.insert(local_addr);
                                }
                                Err(e) => {
                                    warn!("failed to create TLS connection: {}", e);
                                }
                            };
                        }
                        Err(e) => {
                            warn!("failed to read TLS files: {}", e);
                        }
                    }
                } else {
                    warn!("skip starting TLS transport due to missing certificate or key");
                }
            }

            if let Some(ws_port) = config.ws_port {
                let local_addr = SocketAddr::new(local_addr, ws_port);
                let external_addr = external_ip.as_ref().map(|ip| SocketAddr::new(*ip, ws_port));
                let ws_conn =
                    WebSocketListenerConnection::new(local_addr.into(), external_addr, false)
                        .await
                        .map_err(|e| anyhow!("Failed to create WS connection: {}", e))?;
                // Give the listener its own cancel token: the rolling handover
                // cancels stream listeners via SipConnection::cancel_token()
                // so the ws_port socket is released at handover (before this,
                // the WS listener socket stayed held until process exit and
                // the successor could not bind during the handover window).
                ws_conn
                    .inner
                    .cancel_token
                    .set(tokio_util::sync::CancellationToken::new())
                    .ok();
                info!("start proxy, ws port: {}", ws_conn.get_addr());
                let conn: SipConnection = ws_conn.into();
                if self.rolling.is_some() {
                    bound_transports.push(conn.clone());
                }
                transport_layer.add_transport(conn);
                local_addrs.insert(local_addr);
            }
        }

        let mut endpoint_builder = EndpointBuilder::new();
        if let Some(ref user_agent) = config.useragent {
            endpoint_builder.with_user_agent(user_agent.as_str());
        }

        let mut endpoint_option = EndpointOption {
            callid_suffix: config.callid_suffix.clone(),
            // RFC 7044: advertise `Supported: histinfo` when History-Info
            // rendering is enabled so peers include their hi-entries.
            history_info_enabled: config.history_info,
            ..Default::default()
        };

        // Seed the global session-id generator from config. Invalid lengths
        // are clamped into the legal band (defaults keep the legacy 32-hex
        // behaviour when the keys are absent).
        //
        // Test-world guard: every test-server build runs this seed, and the
        // config default is `Native` mode — so a parallel server build would
        // re-seed the process-global mid-test and flip the wire-format
        // expectations of a settings-dependent test that holds the serial
        // lock (`session_id::settings_test_lock`). Skip the seed while the
        // lock is held; production boot is single-shot and unaffected.
        #[cfg(test)]
        let seed_allowed = !crate::call::session_id::settings_test_lock_held();
        #[cfg(not(test))]
        let seed_allowed = true;
        if seed_allowed {
            let session_id_length = crate::call::session_id::init_settings(
                config.session_id_length,
                config.session_id_header_mode,
                config.session_id_inherit_callid,
                config.session_id_default_header.clone(),
            );
            if session_id_length != config.session_id_length {
                warn!(
                    configured = config.session_id_length,
                    effective = session_id_length,
                    "proxy.session_id_length out of range, clamped"
                );
            } else if session_id_length != crate::call::session_id::LENGTH_MAX {
                info!(
                    length = session_id_length,
                    mode = ?config.session_id_header_mode,
                    inherit_callid = config.session_id_inherit_callid,
                    "session id generator configured"
                );
            }
        }

        if let Some(t1_timer) = config.t1_timer {
            endpoint_option.t1 = Duration::from_millis(t1_timer);
        }

        if let Some(t1x64_timer) = config.t1x64_timer {
            endpoint_option.t1x64 = Duration::from_millis(t1x64_timer);
        }

        let endpoint_local_addrs = transport_layer.get_addrs();
        // Snapshot the configured bind form for the listener-address
        // snapshot below (`config` itself is moved into a spawn task).
        let config_bind_addr = config.addr.clone();
        let config_listen_ports = [
            config.udp_port,
            config.tcp_port,
            config.tls_port,
            config.ws_port,
        ];
        let mut endpoint_builder = endpoint_builder
            .with_cancel_token(cancel_token.clone())
            .with_option(endpoint_option)
            .with_transport_layer(transport_layer);

        let database = self.database.clone();

        let data_context = if let Some(ref context) = self.data_context {
            context.clone()
        } else {
            let dc = Arc::new(
                ProxyDataContext::new(
                    self.config.clone(),
                    database.clone(),
                    self.credential_cipher.clone(),
                )
                    .await
                    .map_err(|err| anyhow!("failed to initialize proxy data context: {err}"))?,
            );
            self.data_context = Some(dc.clone());
            dc
        };

        let advertised_methods = Arc::new(OnceLock::new());
        let mut inspectors: Vec<Box<dyn MessageInspector>> = self.message_inspectors;
        // Always installed: trunks may enable `nat_fix` even when the global
        // switch is off. The data context keeps its trunk list current.
        inspectors.insert(0, Box::new(data_context.nat_inspector().clone()));
        inspectors.push(Box::new(
            super::capability_headers::CapabilityHeadersInspector::new(advertised_methods.clone()),
        ));

        let mut sip_flow = None;
        let sipflow_backend = if let Some(backend) = self.sipflow_backend.take() {
            Some(backend)
        } else if let Some(cfg) = self.sipflow_config.as_ref() {
            create_backend(cfg, cancel_token.clone()).await.ok()
        } else {
            None
        };
        if let Some(backend) = sipflow_backend {
            info!("Sipflow backend initialized");
            let local_addr_strs: Vec<String> = endpoint_local_addrs
                .iter()
                .map(|a| a.addr.to_string())
                .collect();
            let sflow = SipFlowBuilder::new()
                .with_backend(backend)
                .with_local_addrs(local_addr_strs)
                .build();
            sip_flow = Some(sflow.clone());
            inspectors.push(Box::new(sflow));
        }

        endpoint_builder =
            endpoint_builder.with_inspector(
                Box::new(CompositeMessageInspector { inspectors }) as Box<dyn MessageInspector>
            );

        let locator_events = self.locator_events.unwrap_or_else(|| {
            // All locator-event consumers (webhook, presence, cluster hub,
            // addon bridges) share this channel; a lagging consumer silently
            // drops events — including Offline. Size it for registration
            // bursts instead of a handful of slots.
            let (tx, _) = tokio::sync::broadcast::channel(1024);
            tx
        });
        let locator_event_lock = Arc::new(tokio::sync::Mutex::new(()));
        // Attached to the endpoint right after it is built; until then every
        // liveness query answers "unknown" and callers keep the time-grace
        // behavior.
        let mut stream_liveness = crate::proxy::locator::StreamBindingLiveness::detached();
        // Let the backend report bindings it removes on its own (e.g. expired
        // rows pruned during `lookup`) as LocatorEvent::Offline.
        locator.set_event_sender(Some(locator_events.clone()));
        locator.set_event_lock(Some(locator_event_lock.clone()));

        let locator_local_addrs = endpoint_local_addrs.clone();
        let cluster_enabled = !self.cluster_peers.is_empty();

        // Resolve this node's cluster-internal address from `[cluster].peers` by
        // matching a peer `addr:sip_port` entry against the local endpoint
        // listeners. The matching peer entry IS this node; its address is what
        // other peers use to reach us, so it is stamped as `home_proxy` on
        // registrations instead of a possibly-NATed/external endpoint address.
        // Resolved BEFORE the target locator exists: the locator's local-home
        // decision must compare against this same deterministic identity —
        // with a wildcard listener (docker / multi-homed host) the bare
        // listener-address comparison misreads the node's OWN registrations as
        // remote and loops in-dialog requests back to the node's own listener
        // ("dialog not found" on its own call layer — 2026-11-06 PRD
        // consult_state relay regression).
        let cluster_self_addr = self.cluster_config.as_ref().and_then(|cc| {
            if cc.peers.is_empty() {
                return None;
            }
            let mut local_addr_strs: Vec<String> = locator_local_addrs
                .iter()
                .map(|a| a.addr.to_string())
                .collect();
            local_addr_strs.extend(local_addrs.iter().map(|a| a.to_string()));
            match resolve_cluster_self_addr(&cc.peers, &local_addr_strs) {
                Some(addr) => {
                    info!(%addr, "resolved cluster self peer address for home_proxy stamping");
                    Some(addr)
                }
                None => {
                    warn!(
                        "cluster peers configured but none matched local endpoint addresses \
                         (endpoint_addrs={local_addr_strs:?}); home_proxy will fall back \
                         to default_contact_uri()"
                    );
                    None
                }
            }
        });

        let transport_inspector = TransportInspectorLocator::new(
            locator.clone(),
            locator_events.clone(),
            locator_event_lock.clone(),
            stream_liveness.clone(),
        );
        // Rolling: the successor must relay in-dialog datagrams belonging to
        // the predecessor's live calls BEFORE a local transaction exists.
        let transport_inspector = if self.rolling.is_some() {
            crate::rolling::RollingIngressInspector::new(transport_inspector, self.rolling.clone())
        } else {
            transport_inspector
        };

        endpoint_builder = endpoint_builder
            .with_target_locator(DialogTargetLocator::new(
                locator.clone(),
                locator_local_addrs,
                cluster_enabled,
                cluster_self_addr.clone(),
            ))
            .with_transport_inspector(transport_inspector);

        let endpoint = endpoint_builder.build();
        // The endpoint now owns the connection table the liveness oracle
        // reads; from here on transport-close handling and the registrar's
        // remaining-binding judgment can tell a dead connection from a
        // freshly renewed one without the time-grace guesswork.
        stream_liveness.attach(endpoint.inner.clone());

        let mut call_router = self.call_router;
        if call_router.is_none()
            && let Some(http_router_config) = &self.config.http_router
        {
            call_router = Some(Box::new(crate::proxy::routing::http::HttpCallRouter::new(
                http_router_config.clone(),
                data_context.clone(),
            )));
        }
        let dialog_layer = Arc::new(DialogLayer::new(endpoint.inner.clone()));

        // Resolve the active default profile AFTER probing auto_external_ip
        // and auto_sip_external_ip so the global-derived default carries
        // the detected public addresses automatically.
        let default_network_profile = resolve_default_network_profile(
            &network_profiles,
            default_network_profile_id.as_deref(),
            &rtp_config,
            &sip_contact_config,
        );
        // Wire up the SIP endpoint for trunk registration BEFORE reconciling,
        // so trunks with register_enabled=true are registered on startup.
        data_context.trunk_registrar().set_network_profiles(
            network_profiles.clone(), default_network_profile.clone(), config.as_ref().clone(),
        );
        data_context
            .trunk_registrar()
            .set_endpoint(endpoint.inner.clone());
        {
            let trunks = data_context.trunks_snapshot();
            data_context.trunk_registrar().reconcile(&trunks).await;
        }

        let active_call_registry = Arc::new(ActiveProxyCallRegistry::new());
        let presence_manager = Arc::new(
            PresenceManager::new(database.clone())
                .with_registration_guard(locator.clone(), locator_event_lock.clone()),
        );
        presence_manager.load_from_db().await.ok();

        // Create cluster event hub for local event dispatch.
        // Always provision the hub so local locator + presence events are
        // dispatched to addon handlers (e.g. the CC registrar bridge) even on a
        // single node — AMI cluster sync is a no-op without peers.
        let cluster_peer_ips: Vec<IpAddr> = self.cluster_peers.iter().map(|p| p.ip()).collect();
        let cluster_event_hub: Arc<ClusterEventHub> = Arc::new(ClusterEventHub::new(
            locator_events.clone(),
            presence_manager.clone(),
            cancel_token.child_token(),
        ));
        cluster_event_hub.set_dialog_layer(dialog_layer.clone());
        // Start the local event-dispatch loop.
        cluster_event_hub.clone().start().await;
        let cluster_event_hub: Option<Arc<ClusterEventHub>> = Some(cluster_event_hub);

        // Background sweeper for expired SIP REGISTER bindings.
        //
        // Why we need this:
        //   Transport-layer cleanup (TransportInspectorLocator::handle on
        //   TransportEvent::Closed) only fires when the TCP/WS connection is
        //   politely closed. When a client vanishes without sending a SIP
        //   REGISTER expires=0 AND without emitting a WebSocket Close frame
        //   (e.g. browser tab closed, network loss, laptop sleep), the only
        //   signal we have is the REGISTER expiry itself. `MemoryLocator`'s
        //   opportunistic GC only runs during `lookup`/`register`, so a
        //   binding that nobody looks up would linger forever, leaving the
        //   CC agent stuck in `idle`. This task periodically sweeps expired
        //   bindings and broadcasts `LocatorEvent::Offline` so the registrar
        //   bridge can move the agent back to `offline`.
        {
            let locator_for_sweep = locator.clone();
            let locator_events_for_sweep = locator_events.clone();
            let locator_event_lock_for_sweep = locator_event_lock.clone();
            let sweep_token = cancel_token.child_token();
            tokio::spawn(async move {
                // Run at a cadence below the shortest typical registrar
                // expiry (the server caps Contact expiry at ~50s, see
                // registrar.rs `max_registrar_expires`); config-driven
                // (default 15s) so e2e can shrink expiry-related waits.
                let sweep_interval = std::time::Duration::from_secs(
                    config.clamped_locator_sweep_secs() as u64,
                );
                let mut ticker = tokio::time::interval(sweep_interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                // Skip the immediate first tick — there is nothing to sweep
                // right after boot and we don't want to log a noisy "swept 0"
                // line during startup.
                ticker.tick().await;
                loop {
                    tokio::select! {
                        biased;
                        _ = sweep_token.cancelled() => break,
                        _ = ticker.tick() => {
                            let _event_guard = locator_event_lock_for_sweep.lock().await;
                            match sweep_offline_locations(locator_for_sweep.as_ref().as_ref()).await {
                                Ok(removed) if !removed.is_empty() => {
                                    info!(
                                        count = removed.len(),
                                        "locator swept expired registrations"
                                    );
                                    let _ = locator_events_for_sweep.send(
                                        LocatorEvent::Offline(
                                            removed,
                                            crate::proxy::locator::LocatorOfflineReason::Expired,
                                        ),
                                    );
                                }
                                Ok(_) => {}
                                Err(e) => warn!(error = %e, "locator sweep failed"),
                            }
                        }
                    }
                }
            });
        }

        // Create conference manager with in-server audio mixing. The empty-
        // room watchdog grace is configurable (`conference_empty_timeout_secs`
        // in the proxy config); 0 disables it.
        let conference_manager = Arc::new(
            crate::call::runtime::ConferenceManager::new()
                .with_empty_room_grace_secs(self.config.conference_empty_timeout_secs),
        );
        let conference_server = Arc::new(crate::call::runtime::ConferenceServer::new(
            conference_manager.clone(),
        ));

        // Build the cluster-wide session registry.  Backend selection:
        //   "db"     (cluster default) — shared PostgreSQL/MySQL
        //   "memory"                  — in-process, single-node/small deploys
        //   "noop"/"disabled"         — explicitly disable even with peers set
        //   no peers                  — no-op (single-node)
        let (session_registry, session_registry_heartbeat): (
            crate::call::runtime::SessionRegistryRef,
            std::sync::Mutex<Option<crate::call::runtime::NodeHeartbeat>>,
        ) = {
            use crate::call::runtime::{
                DbSessionRegistry, MemorySessionRegistry, NoopSessionRegistry,
            };
            let node_id = cluster_self_addr
                .as_ref()
                .map(|a| a.to_string())
                .unwrap_or_else(|| "local".to_string());
            // External injection (embedder backend, e.g. an embedder-provided session registry)
            // registry) takes precedence over `[cluster]`-driven selection
            // and works without any `[cluster]` config at all.  The
            // heartbeat keeps the injected rows fresh through a rolling
            // drain: the heartbeat task owns its own cancellation token,
            // so it keeps ticking while the predecessor holds calls.
            if let Some(injected) = self.session_registry.clone() {
                let heartbeat = self
                    .cluster_config
                    .as_ref()
                    .map(|c| Duration::from_secs(c.session_registry_heartbeat_secs))
                    .unwrap_or_else(|| Duration::from_secs(30));
                let live_ids_registry = active_call_registry.clone();
                let live_call_ids: crate::call::runtime::LiveCallIdsFn =
                    Arc::new(move || live_ids_registry.live_call_ids());
                let heartbeat_task = crate::call::runtime::NodeHeartbeat::spawn(
                    injected.clone(),
                    node_id,
                    heartbeat,
                    live_call_ids,
                );
                info!(
                    backend = "external",
                    heartbeat_secs = heartbeat.as_secs(),
                    "session registry: injected backend selected"
                );
                (injected, std::sync::Mutex::new(Some(heartbeat_task)))
            } else {
            match self.cluster_config.as_ref() {
                Some(cfg) if !cfg.peers.is_empty() => {
                    let ttl = Duration::from_secs(cfg.session_registry_ttl_secs);
                    let max_age = Duration::from_secs(cfg.session_max_age_secs);
                    let heartbeat = Duration::from_secs(cfg.session_registry_heartbeat_secs);
                    let registry: crate::call::runtime::SessionRegistryRef =
                        match cfg.session_registry_backend.as_str() {
                            "memory" => MemorySessionRegistry::new(node_id.clone(), ttl, max_age),
                            "noop" | "disabled" => {
                                info!(
                                    backend = %cfg.session_registry_backend,
                                    "session registry disabled despite cluster peers"
                                );
                                Arc::new(NoopSessionRegistry)
                            }
                            _ => {
                                // "db" (default) requires the shared database.
                                if let Some(db) = database.clone() {
                                    DbSessionRegistry::new(db, ttl, max_age)
                                } else {
                                    warn!(
                                        "cluster session registry backend \"db\" requested but no \
                                         database configured; falling back to noop"
                                    );
                                    Arc::new(NoopSessionRegistry)
                                }
                            }
                        };
                    // Keep locally-owned sessions alive with a single batch
                    // update per tick — scoped to sessions this node still
                    // holds live, so rows whose session is gone stop being
                    // refreshed and are reclaimed by the sweeper (ghost
                    // protection).  Harmless for a noop registry (no-op).
                    let live_ids_registry = active_call_registry.clone();
                    let live_call_ids: crate::call::runtime::LiveCallIdsFn =
                        Arc::new(move || live_ids_registry.live_call_ids());
                    let heartbeat_task = crate::call::runtime::NodeHeartbeat::spawn(
                        registry.clone(),
                        node_id,
                        heartbeat,
                        live_call_ids,
                    );
                    (registry, std::sync::Mutex::new(Some(heartbeat_task)))
                }
                _ => (
                    Arc::new(NoopSessionRegistry),
                    std::sync::Mutex::new(None),
                ),
            }
            }
        };
        // The forwarding path's cached view of the same registry. Built for
        // whichever backend was selected (caching a noop/memory backend is
        // harmless and uniform); `session_registry` itself stays uncached.
        let forward_registry: crate::call::runtime::SessionRegistryRef =
            crate::proxy::cluster_forward::CachingSessionRegistry::new(
                session_registry.clone(),
                crate::proxy::cluster_forward::REGISTRY_CACHE_TTL,
                crate::proxy::cluster_forward::REGISTRY_CACHE_CAPACITY,
            );

        // Create trunk health state map BEFORE inner so inner.trunk_health is populated
        // (the health loop itself is spawned after inner since it needs endpoint/cancel_token).
        let trunk_health_states: crate::proxy::trunk_health::HealthStateMap =
            Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));
        self.trunk_health = Some(trunk_health_states.clone());

        let inner = Arc::new(SipServerInner {
            http_client,
            rtp_config: ArcSwap::new(Arc::new(rtp_config)),
            sip_contact_config: ArcSwap::new(Arc::new(sip_contact_config)),
            network_profiles: ArcSwap::new(Arc::new(network_profiles)),
            default_network_profile: ArcSwap::new(Arc::new(default_network_profile)),
            media_proxy: ArcSwap::new(Arc::new(self.config.media_proxy)),
            proxy_config: ArcSwap::from_pointee(self.config.as_ref().clone()),
            cancel_token,
            data_context,
            routing_state: Arc::new(parking_lot::RwLock::new(Arc::new(
                crate::call::RoutingState::new(),
            ))),
            database: database.clone(),
            user_backend,
            auth_backend,
            registration_response_hook: self.registration_response_hook,
            call_router,
            locator: locator.clone(),
            callrecord_sender: self
                .callrecord_sender
                .unwrap_or_else(|| Arc::new(arc_swap::ArcSwapOption::empty())),
            callrecord_overflow: self.callrecord_overflow,
            endpoint,
            local_listen_addrs: {
                let mut addrs: Vec<(String, Option<u16>)> = endpoint_local_addrs
                    .iter()
                    .map(|a| (a.addr.host.to_string(), a.addr.port.map(|p| p.value())))
                    .collect();
                // rsipstack resolves an unspecified bind to the first
                // enumerated non-127.x interface address, which on
                // multi-address hosts can be an unrelated address (e.g. a
                // dummy address parked on `lo` for VM slirp access). The
                // listener snapshot must preserve the configured bind form
                // so realm matching keeps its `0.0.0.0` wildcard contract.
                if config_bind_addr == "0.0.0.0" || config_bind_addr == "::" {
                    for port in config_listen_ports.into_iter().flatten() {
                        if !addrs
                            .iter()
                            .any(|(h, p)| *p == Some(port) && h == config_bind_addr.as_str())
                        {
                            addrs.push((config_bind_addr.clone(), Some(port)));
                        }
                    }
                }
                addrs
            },
            dialog_layer,
            drain_conns: Arc::new(crate::proxy::drain::DrainConns::new()),
            drain_eviction_started: std::sync::atomic::AtomicBool::new(false),
            dialplan_inspectors: Arc::new(parking_lot::RwLock::new(self.dialplan_inspectors)),
            create_route_invites: self.create_route_invites,
            ignore_out_of_dialog_request: self.ignore_out_of_dialog_request,
            locator_events: Some(locator_events),
            locator_event_lock,
            realtime_presets: ArcSwap::from_pointee(self.realtime_presets),
            sipflow_config: self.sipflow_config_slot.unwrap_or_else(|| {
                Arc::new(ArcSwap::new(Arc::new(self.sipflow_config.clone())))
            }),
            recording_policy: self.recording_policy_slot.unwrap_or_else(|| {
                Arc::new(ArcSwap::new(Arc::new(self.config.recording.clone())))
            }),
            sip_flow,
            active_call_registry,
            relayed_refer_replacements: DashMap::new(),
            frequency_limiter: self.frequency_limiter,
            call_record_hooks: Arc::new(self.call_record_hooks),
            runnings_tx: Arc::new(AtomicUsize::new(0)),
            storage: self.storage,
            presence_manager,
            addon_registry: self.addon_registry,
            bans: self.bans,
            rwi_gateway: self.rwi_gateway,
            ivr_trace: self.ivr_trace,
            tls_listener: tls_listener_clone,
            bound_transports: std::sync::Mutex::new(bound_transports),
            conference_manager,
            conference_server,
            agent_registry: self.agent_registry,
            queue_location_enricher: self.queue_location_enricher,
            quick_route_resolver: self.quick_route_resolver,
            transfer_notify_subscribers: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            cluster_event_hub,
            cluster_peer_ips,
            cluster_peers: self
                .cluster_config
                .as_ref()
                .map(|c| c.peers.clone())
                .unwrap_or_default(),
            cluster_self_addr,
            session_registry,
            forward_registry,
            session_registry_heartbeat,
            trunk_health: self.trunk_health.clone(),
            session_hooks: Arc::new(self.session_hooks),
            contact_username: self
                .config
                .contact_username
                .clone()
                .unwrap_or_else(random_hex),
            rtc_cname: self.config.rtc_cname.clone().unwrap_or_else(random_hex),
            emergency_config: ArcSwap::from_pointee(self.config.emergency.clone()),
            rwi_webhook_config: ArcSwap::from_pointee(None),
        });

        let inner_weak = Arc::downgrade(&inner);
        inner.locator.set_realm_checker(Arc::new(move |realm| {
            let inner = inner_weak.clone();
            let realm = realm.to_string();
            Box::pin(async move {
                if let Some(inner) = inner.upgrade() {
                    inner.is_same_realm(&realm).await
                } else {
                    false
                }
            })
        }));

        let mut allow_methods = Vec::new();
        let mut modules = Vec::new();

        if let Some(load_modules) = self.config.modules.as_ref() {
            let start_time = Instant::now();
            for name in load_modules.iter() {
                if let Some(module_fn) = self.module_fns.get(name) {
                    let module_start_time = Instant::now();
                    let mut module = match module_fn(inner.clone(), self.config.clone()) {
                        Ok(module) => module,
                        Err(e) => {
                            warn!("failed to create module {}: {}", name, e);
                            continue;
                        }
                    };
                    match module.on_start().await {
                        Ok(_) => {}
                        Err(e) => {
                            warn!("failed to start module {}: {}", name, e);
                            continue;
                        }
                    }
                    allow_methods.extend(module.allow_methods());
                    modules.push(module);

                    debug!(
                        "module {} loaded in {:?}",
                        name,
                        module_start_time.elapsed()
                    );
                } else {
                    warn!("module {} not found", name);
                }
            }
            // remove duplicate methods
            let mut i = 0;
            while i < allow_methods.len() {
                let mut j = i + 1;
                while j < allow_methods.len() {
                    if allow_methods[i] == allow_methods[j] {
                        allow_methods.remove(j);
                    } else {
                        j += 1;
                    }
                }
                i += 1;
            }

            info!(
                "modules loaded in {:?} modules: {:?} allows: {}",
                start_time.elapsed(),
                modules.iter().map(|m| m.name()).collect::<Vec<_>>(),
                allow_methods
                    .iter()
                    .map(|m| m.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            );
        }
        // ── Trunk health check ──────────────────────────────────────
        if let Some(ref dc) = self.data_context {
            let local_sip = format!(
                "{}:{}",
                self.config.addr,
                self.config.udp_port.unwrap_or(5060),
            );
            let ep = inner.endpoint.inner.clone();
            let dc = dc.clone();
            crate::proxy::trunk_health::spawn_health_loop(
                move || dc.trunks_snapshot(),
                trunk_health_states,
                ep,
                local_sip,
                30u64,
                inner.cancel_token.clone(),
            );
        }

        advertised_methods
            .set(allow_methods.clone())
            .map_err(|_| anyhow!("advertised SIP methods already initialized"))?;
        inner.endpoint.inner.allows.lock().replace(allow_methods);
        Ok(SipServer {
            inner,
            modules: Arc::new(modules),
        })
    }
}

impl SipServer {
    /// Get a clone of the TLS listener for hot-reload support
    pub fn get_tls_listener(&self) -> Option<rsipstack::transport::TlsListenerConnection> {
        self.inner.tls_listener.clone()
    }

    pub async fn serve(&self) -> Result<()> {
        let incoming = self.inner.endpoint.incoming_transactions()?;
        let cancel_token = self.inner.cancel_token.clone();

        if let Some(webhook_config) = &self.inner.proxy_config.load().locator_webhook
            && let Some(events) = &self.inner.locator_events
        {
            let rx = events.subscribe();
            crate::utils::spawn(super::locator_webhook::handle_locator_webhook(
                webhook_config.clone(),
                rx,
            ));
        }

        // Spawn registry cleanup task
        let registry = self.inner.active_call_registry.clone();
        let cleanup_cancel = cancel_token.clone();
        crate::utils::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                tokio::select! {
                    _ = cleanup_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let removed = registry.cleanup_stale(std::time::Duration::from_secs(3600));
                        if removed > 0 {
                            tracing::warn!("Cleaned up {} stale registry entries", removed);
                        }
                    }
                }
            }
        });

        // Spawn Prometheus gauge sampling task. In-memory gauges (dialogs,
        // transaction endpoint stats) are refreshed every 5s; locator-backed
        // values (registrations, webrtc locations) every 15s since they may
        // hit the DB.
        let registry_for_metrics = self.inner.active_call_registry.clone();
        let locator_for_metrics = self.inner.locator.clone();
        let endpoint_inner_for_metrics = self.inner.endpoint.inner.clone();
        let runnings_for_metrics = self.inner.runnings_tx.clone();
        let metrics_cancel = cancel_token.clone();
        crate::utils::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut tick_count: u64 = 0;
            loop {
                tokio::select! {
                    _ = metrics_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        tick_count += 1;
                        let count = registry_for_metrics.count();
                        crate::metrics::sip::set_active_dialogs(count);
                        crate::metrics::sip::set_draining(crate::shutdown::is_draining());
                        let heartbeat = registry_for_metrics.heartbeat_stats(120);
                        crate::metrics::session::set_heartbeat_tracked(heartbeat.tracked);
                        crate::metrics::session::set_heartbeat_max_age(heartbeat.max_age_secs);
                        crate::metrics::session::set_heartbeat_stale(heartbeat.stale);
                        let stats = endpoint_inner_for_metrics.get_stats();
                        crate::metrics::transaction::set_endpoint_running(stats.running_transactions);
                        crate::metrics::transaction::set_endpoint_finished(stats.finished_transactions);
                        crate::metrics::transaction::set_endpoint_waiting_ack(stats.waiting_ack);
                        crate::metrics::transaction::set_running(
                            runnings_for_metrics.load(Ordering::Relaxed),
                        );
                        if tick_count % 3 == 0
                            && let Ok(stats) = locator_for_metrics.online_stats().await
                        {
                            crate::metrics::sip::set_active_registrations(stats.online_locations);
                            crate::metrics::sip::set_webrtc_locations(stats.webrtc_locations);
                        }
                    }
                }
            }
        });

        tokio::select! {
            _ = cancel_token.cancelled() => {
                info!("cancelled");
            }
            _ = self.inner.endpoint.serve() => {
                info!("endpoint finished");
            }
            _ = self.handle_incoming(incoming) => {
                info!("incoming transactions stopped");
            }
        };

        for module in self.modules.iter() {
            match module.on_stop().await {
                Ok(_) => {}
                Err(e) => {
                    warn!("failed to stop module {}: {}", module.name(), e);
                }
            }
        }
        info!("stopped");
        Ok(())
    }
    pub fn stop(&self) {
        self.inner.cancel_token.cancel();
    }

    pub fn get_inner(&self) -> SipServerRef {
        self.inner.clone()
    }

    async fn handle_incoming(&self, mut incoming: TransactionReceiver) -> Result<()> {
        while let Some(mut tx) = incoming.recv().await {
            crate::metrics::transaction::received();
            crate::sip_telemetry::SipTelemetry::tx_received();
            let modules = self.modules.clone();

            let token = tx
                .connection
                .as_ref()
                .and_then(|c| c.cancel_token())
                .unwrap_or_else(|| self.inner.cancel_token.clone())
                .child_token();

            let runnings_tx = self.inner.runnings_tx.clone();
            // Set when the per-connection token was cancelled mid-processing
            // (client connection torn down, e.g. drain-time eviction). The
            // 501 "not implemented" fallback below is meaningless on a dead
            // connection and — when the socket is only half-closed — actively
            // misleading: a UA that receives 501 for a REGISTER concludes the
            // registrar does not support REGISTER and may stop re-registering.
            let mut cancelled = false;

            let remote_addr = tx
                .connection
                .as_ref()
                .and_then(|conn| conn.get_remote_addr());
            let source_ip = remote_addr.and_then(crate::proxy::routing::source_addr_ip);
            let source_transport = remote_addr.and_then(|addr| addr.r#type);
            // Log-friendly "ip:port" / transport strings: Display formatting
            // keeps the noisy `Some(...)` Debug wrappers out of the logs.
            let source_addr = remote_addr
                .map(|addr| addr.addr.to_string())
                .unwrap_or_default();
            let source_transport_str = source_transport
                .map(|transport| transport.to_string())
                .unwrap_or_default();

            if let Some(max_concurrency) = self.inner.proxy_config.load().max_concurrency
                && runnings_tx.load(Ordering::Relaxed) >= max_concurrency
            {
                warn!(
                    key = %tx.key,
                    runnings = runnings_tx.load(Ordering::Relaxed),
                    "max concurrency reached, not process this transaction"
                );
                crate::metrics::transaction::rejected("max_concurrency");
                tx.reply(rsipstack::sip::StatusCode::ServiceUnavailable)
                    .await
                    .ok();
                continue;
            }
            // Graceful shutdown (drain): while draining, reject out-of-dialog
            // requests so the node does not take on unbounded new work.
            // In-dialog requests (To-tag present, e.g. BYE / re-INVITE /
            // ACK) keep flowing so active calls can finish cleanly. Health
            // probes answer 500 to signal the draining state to the load
            // balancer.
            //
            // Exempted in ALL modes:
            // - REGISTER: a registration refresh is not a new call, and
            //   refusing it during a rolling handover strands every
            //   WebSocket agent — their periodic re-registers land on the
            //   draining generation (flow affinity), get 503'd, and the
            //   agent is offline until the successor takes over and they
            //   reconnect (dev-1 2026-12-09 10:49:58: REGISTER 503'd
            //   mid-window on the xwork UA).
            // - INVITE and its CANCEL (2026-12-10 lc2enl4en): a NEW call
            //   placed by an agent whose WebSocket still belongs to the
            //   draining generation used to be rejected 503 — the
            //   idle-connection eviction reconnects idle agents onto the
            //   successor, but a connection WITH a live call is kept, and a
            //   second call placed on that kept connection was unreachable
            //   from the successor. Accepting the INVITE lets the draining
            //   generation serve it normally; the drain cap
            //   (rolling.rs drain_cap_secs) still bounds its lifetime, so
            //   the handover completes even with continuing call volume.
            //   CANCEL rides along: a CANCEL's To header carries no tag
            //   (the cancelled INVITE has no final response yet), so
            //   rejecting CANCEL here would make the hangup button dead
            //   during the drain window while the INVITE kept ringing.
            // The decision itself lives in `shutdown::drain_reject_code`
            // (unit-tested there): draining + out-of-dialog + not exempt +
            // the deployment kept `[rolling] drain_reply_5xx` on.
            if let Some(code) = crate::shutdown::drain_reject_code(
                &tx.original.method,
                tx.original
                    .to_header()
                    .and_then(|to| to.tag())
                    .ok()
                    .flatten()
                    .as_deref(),
            ) {
                crate::metrics::transaction::rejected("shutting_down");
                warn!(
                    key = %tx.key,
                    method = %tx.original.method,
                    "draining: rejecting out-of-dialog request"
                );
                tx.reply(code).await.ok();
                continue;
            }
            // Configured conference discovery is a service request, not an
            // unsolicited out-of-dialog probe. It still passes through modules.
            let conference_options = if tx.original.method == rsipstack::sip::Method::Options {
                let uri = tx.original.uri.to_string();
                super::text_rooms::is_discovery(&tx.original)
                    || self.inner.proxy_config.load().conference_factory_uri.as_deref() == Some(uri.as_str())
                    || self.inner.conference_server.list_conferences_detail().await.iter()
                        .any(|room| room.focus_uri.as_deref() == Some(uri.as_str()))
            } else { false };
            // Spam protection for out-of-dialog requests
            if self.inner.ignore_out_of_dialog_request && !conference_options
                && !super::text_rooms::is_room_refer(&tx.original)
                && matches!(
                    tx.original.method,
                    rsipstack::sip::Method::Options
                        | rsipstack::sip::method::Method::Info
                        | rsipstack::sip::method::Method::Refer
                        | rsipstack::sip::method::Method::Update
                )
            {
                let to_tag = tx
                    .original
                    .to_header()
                    .and_then(|to| to.tag())
                    .ok()
                    .flatten();
                if to_tag.is_none() {
                    let via_ip = crate::proxy::routing::extract_via_ip(&tx.original);
                    let via_ip_str = via_ip
                        .map(|ip| ip.to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    if tx.original.method == rsipstack::sip::Method::Options {
                        let from_websocket = matches!(
                            source_transport,
                            Some(Transport::Ws | Transport::Wss)
                        );
                        let from_trusted_proxy = source_ip.is_some_and(|ip| {
                            self.inner
                                .proxy_config
                                .load()
                                .trusted_proxies
                                .iter()
                                .filter_map(|proxy| {
                                    crate::proxy::routing::parse_trusted_proxy(proxy)
                                })
                                .any(|network| network.contains(&ip))
                        });
                        let source_port = remote_addr
                            .and_then(|addr| addr.addr.port.map(|p| p.0));
                        let is_trunk = if let Some(ref ip) = via_ip {
                            let inbound_trunks = self.inner.data_context.acl_inbound_trunks.load();
                            let source_network = ipnet::IpNet::from(*ip);
                            inbound_trunks.cover_values(&source_network).any(|candidates| {
                                candidates
                                    .iter()
                                    .any(|c| c.port.is_none() || c.port == source_port)
                            })
                        } else {
                            false
                        };
                        if from_websocket || is_trunk || from_trusted_proxy {
                            info!(key = %tx.key, via_ip = %via_ip_str, source = %source_addr, transport = %source_transport_str, "responding 200 OK to connectivity OPTIONS");
                            tx.reply(rsipstack::sip::StatusCode::OK).await.ok();
                            continue;
                        }
                        if matches!(
                            tx.connection.as_ref(),
                            Some(
                                SipConnection::Channel(_)
                                    | SipConnection::WebSocket(_)
                            )
                        ) {
                            info!(key = %tx.key, via_ip = %via_ip_str, "responding 200 OK OPTIONS (websocket keepalive)");
                            tx.reply(rsipstack::sip::StatusCode::OK).await.ok();
                            continue;
                        }
                    }
                    debug!(key = %tx.key, via_ip = %via_ip_str, "ignoring out-of-dialog {} request", tx.original.method);
                    continue;
                }
            }
            crate::utils::spawn(async move {
                runnings_tx.fetch_add(1, Ordering::Relaxed);
                let start_time = Instant::now();
                let call_id = tx.original.call_id_header().ok().map(|header| header.value().to_string());
                let cookie = TransactionCookie::from(&tx.key);
                let guard = token.clone().drop_guard();
                select! {
                    r = Self::process_transaction(token.clone(), modules, cookie.clone(),  &mut tx) => {
                        let final_status = tx
                            .last_response
                            .as_ref()
                            .map(|r| r.status_code().code().to_string())
                            .unwrap_or_default();
                        match r {
                            Ok(_) => {
                                debug!(call_id = call_id.as_deref(), key = %tx.key, source = %source_addr, final_status = %final_status, "transaction processed in {:?}", start_time.elapsed());
                            },
                            Err(e) => {
                                warn!(call_id = call_id.as_deref(), key = %tx.key, source = %source_addr, final_status = %final_status, "failed to process transaction: {} in {:?}", e, start_time.elapsed());
                            }
                        }
                    }
                    _ = token.cancelled() => {
                        cancelled = true;
                        info!(call_id = call_id.as_deref(), key = %tx.key, "transaction cancelled");
                    }
                };
                crate::metrics::transaction::latency_seconds(start_time.elapsed().as_secs_f64());
                crate::sip_telemetry::SipTelemetry::record_tx_latency(start_time.elapsed());
                runnings_tx.fetch_sub(1, Ordering::Relaxed);
                let is_mid_dialog = tx
                    .original
                    .to_header()
                    .ok()
                    .and_then(|h| h.tag().ok().flatten())
                    .is_some();

                if cancelled {
                    // The connection died mid-transaction: any reply is
                    // undeliverable or misleading (501 on a REGISTER makes
                    // UAs believe the method is unsupported). The client's
                    // own retransmit/reconnect logic recovers.
                    debug!(call_id = call_id.as_deref(), key = %tx.key, "transaction cancelled — skipping 501 fallback reply");
                } else if !matches!(
                    tx.original.method,
                    rsipstack::sip::Method::Bye
                        | rsipstack::sip::Method::Cancel
                        | rsipstack::sip::Method::Ack
                ) && !is_mid_dialog
                    && tx.last_response.is_none()
                    && !cookie.is_spam()
                {
                    tx.reply(rsipstack::sip::StatusCode::NotImplemented)
                        .await
                        .ok();
                }
                let _ = guard;
                Ok::<(), anyhow::Error>(())
            });
        }
        Ok(())
    }

    async fn process_transaction(
        token: CancellationToken,
        modules: Arc<Vec<Box<dyn ProxyModule>>>,
        cookie: TransactionCookie,
        tx: &mut Transaction,
    ) -> Result<()> {
        let call_id = tx.original.call_id_header().ok().map(|header| header.value().to_string());
        for module in modules.iter() {
            match module
                .on_transaction_begin(token.clone(), tx, cookie.clone())
                .await
            {
                Ok(action) => match action {
                    ProxyAction::Continue => {}
                    ProxyAction::Abort => break,
                },
                Err(e) => {
                    warn!(
                        call_id = call_id.as_deref(),
                        key = %tx.key,
                        module = module.name(),
                        "failed to handle transaction: {}",
                        e
                    );
                    if tx.last_response.is_none() {
                        tx.reply(rsipstack::sip::StatusCode::ServerInternalError)
                            .await
                            .ok();
                    }
                    return Ok(());
                }
            }
        }

        for module in modules.iter() {
            match module.on_transaction_end(tx).await {
                Ok(_) => {}
                Err(e) => {
                    warn!(call_id = call_id.as_deref(), key = %tx.key, "failed to handle transaction: {}", e);
                }
            }
        }
        Ok(())
    }
}

impl Drop for SipServerInner {
    fn drop(&mut self) {
        self.cancel_token.cancel();
        info!("SipServerInner dropped");
    }
}

impl SipServerInner {
    /// Re-read `routing_stack.toml` and refresh inspector priority/enabled/eval_mode.
    pub fn reapply_routing_stack_inspectors(&self, config: &crate::config::Config) {
        let file = crate::proxy::routing::stack::load_routing_stack_file(config);
        let mut entries = self.dialplan_inspectors.write();
        for entry in entries.iter_mut() {
            if let Some(entry) = Arc::get_mut(entry) {
                crate::proxy::routing::stack::apply_overrides_to_inspector_meta(
                    &entry.id,
                    &mut entry.enabled,
                    &mut entry.priority,
                    &mut entry.eval_mode,
                    &file,
                );
            }
        }
        crate::proxy::routing::inspector_stack::sort_inspector_entries(entries.as_mut_slice());
    }

    pub fn default_contact_uri(&self) -> Option<rsipstack::sip::Uri> {
        self.contact_uri_for_transport(Transport::Udp, None)
    }

    /// Build a Contact URI using configured listener ports and platform network policy.
    pub fn contact_uri_for_transport(
        &self,
        transport: Transport,
        destination: Option<IpAddr>,
    ) -> Option<rsipstack::sip::Uri> {
        self.contact_uri_for_transport_with_sip_contact(transport, destination, None)
    }

    pub fn contact_uri_for_transport_with_sip_contact(
        &self,
        transport: Transport,
        destination: Option<IpAddr>,
        sip_contact: Option<&SipContactConfig>,
    ) -> Option<rsipstack::sip::Uri> {
        self.contact_uri_for_transport_with_network(transport, destination, sip_contact, None)
    }

    pub fn contact_uri_for_transport_with_network(
        &self,
        transport: Transport,
        destination: Option<IpAddr>,
        sip_contact: Option<&SipContactConfig>,
        rtp_external_ip: Option<&str>,
    ) -> Option<rsipstack::sip::Uri> {
        let proxy = self.proxy_config.load();
        let global_contact = self.sip_contact_config.load();
        let mut contact = sip_contact
            .cloned()
            .unwrap_or_else(|| global_contact.as_ref().clone());
        // An RTP-only profile (no sip_external_ip) must not clobber an
        // explicitly configured global sip_external_ip with its RTP address.
        if contact
            .sip_external_ip
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        {
            contact.sip_external_ip = global_contact.sip_external_ip.clone();
        }
        let rtp = self.rtp_config.load();
        let effective_rtp_ext = rtp_external_ip.or(rtp.external_ip.as_deref());
        let sip_addr = super::sip_contact::build_contact_sip_addr(
            &proxy,
            &contact,
            effective_rtp_ext,
            transport,
            destination,
        )?;
        Some(build_contact_uri(
            &self.contact_username,
            &sip_addr,
            Some(transport),
        ))
    }

    /// Build a Contact URI for a response to an inbound SIP transaction.
    ///
    /// The incoming peer address selects LAN/WAN Contact advertisement.
    pub fn contact_uri_for_transaction(&self, tx: &Transaction) -> Option<rsipstack::sip::Uri> {
        self.contact_uri_for_transaction_with_network(tx, None, None)
    }

    /// Build a Contact URI for a response to an inbound SIP transaction using
    /// the caller leg's resolved SIP Contact policy and RTP external IP (falling
    /// back to server defaults when unset).
    pub fn contact_uri_for_transaction_with_network(
        &self,
        tx: &Transaction,
        sip_contact: Option<&SipContactConfig>,
        rtp_external_ip: Option<&str>,
    ) -> Option<rsipstack::sip::Uri> {
        let connection = tx.connection.as_ref()?;

        // The HTTP WebSocket adapter stores the remote client's address.
        // Use the default listener Contact for this adapter.
        if matches!(connection, SipConnection::Channel(_)) {
            return None;
        }

        let transport = connection.transport();
        let peer_ip = connection.get_remote_addr()
            .and_then(|addr| super::sip_contact::ip_from_sip_host(&addr.addr.host.to_string()));
        self.contact_uri_for_transport_with_network(
            transport,
            peer_ip,
            sip_contact,
            rtp_external_ip,
        )
    }

    /// Contact URI for an outbound leg toward `target`.
    pub fn contact_uri_for_location(
        &self,
        target: &crate::call::Location,
    ) -> Option<rsipstack::sip::Uri> {
        self.contact_uri_for_location_with_network(target, None, None)
    }

    pub fn contact_uri_for_location_with_sip_contact(
        &self,
        target: &crate::call::Location,
        sip_contact: Option<&SipContactConfig>,
    ) -> Option<rsipstack::sip::Uri> {
        self.contact_uri_for_location_with_network(target, sip_contact, None)
    }

    pub fn contact_uri_for_location_with_network(
        &self,
        target: &crate::call::Location,
        sip_contact: Option<&SipContactConfig>,
        rtp_external_ip: Option<&str>,
    ) -> Option<rsipstack::sip::Uri> {
        self.contact_uri_for_location_with_network_for_hop(
            target,
            false,
            sip_contact,
            rtp_external_ip,
        )
    }

    pub fn contact_uri_for_location_with_network_for_hop(
        &self,
        target: &crate::call::Location,
        route_via_home_proxy: bool,
        sip_contact: Option<&SipContactConfig>,
        rtp_external_ip: Option<&str>,
    ) -> Option<rsipstack::sip::Uri> {
        let transport = if route_via_home_proxy {
            target
                .home_proxy
                .as_ref()
                .and_then(|hp| hp.r#type)
                .or_else(|| target.destination.as_ref().and_then(|d| d.r#type))
        } else {
            target.destination.as_ref().and_then(|d| d.r#type)
        }
        .unwrap_or(Transport::Udp);
        // The HTTP WebSocket adapter uses the default UDP listener Contact.
        // This does not change the destination or the WebSocket connection.
        let transport = if matches!(transport, Transport::Ws | Transport::Wss)
            && self.proxy_config.load().ws_port.is_none()
        {
            Transport::Udp
        } else {
            transport
        };
        let destination =
            super::sip_contact::destination_ip_from_location(target, route_via_home_proxy);
        self.contact_uri_for_transport_with_network(
            transport,
            destination,
            sip_contact,
            rtp_external_ip,
        )
    }

    pub fn callrecord_sender(&self) -> Option<CallRecordSender> {
        self.callrecord_sender.load().as_deref().cloned()
    }

    pub fn network_profile(&self, id: &str) -> Option<NetworkProfile> {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return None;
        }
        self.network_profiles
            .load()
            .iter()
            .find(|p| p.id == trimmed)
            .cloned()
    }

    pub fn default_network_profile(&self) -> NetworkProfile {
        self.default_network_profile.load().as_ref().clone()
    }

    /// Resolve a `NetworkProfile` by optional `profile_id` (falling back to
    /// `default_network_profile()`), then apply any explicit `external_ip` /
    /// `bind_ip` overrides directly onto the profile.
    pub fn resolve_network_profile(
        &self,
        profile_id: Option<&str>,
        external_ip: Option<&str>,
        bind_ip: Option<&str>,
    ) -> NetworkProfile {
        let mut profile = profile_id
            .and_then(|id| self.network_profile(id))
            .unwrap_or_else(|| self.default_network_profile());
        if let Some(ip) = external_ip {
            profile.external_ip = Some(ip.to_string());
        }
        if let Some(ip) = bind_ip {
            profile.bind_ip = Some(ip.to_string());
        }
        profile
    }

    /// Resolve the `NetworkProfile` for a named trunk (trunk's `profile` or
    /// `default_network_profile()`, plus any trunk `external_ip`/`bind_ip`
    /// overrides).
    pub fn network_profile_for_trunk(&self, trunk_name: &str) -> NetworkProfile {
        match self.data_context.get_trunk(trunk_name) {
            Some(trunk) => self.resolve_network_profile(
                trunk.profile.as_deref(),
                trunk.external_ip.as_deref(),
                trunk.bind_ip.as_deref(),
            ),
            None => self.default_network_profile(),
        }
    }

    /// Resolve RTP/SDP network settings (`MediaNetworkConfig`) directly from a
    /// `NetworkProfile` without constructing a full `MediaConfig`.
    pub fn media_network_for_profile(
        &self,
        profile: &NetworkProfile,
    ) -> crate::call::MediaNetworkConfig {
        let proxy_bind = self.proxy_config.load().addr.clone();
        let rtp_cfg = self.rtp_config.load();
        let external_ip = profile.external_ip.clone().or_else(|| {
            profile
                .auto_external_ip
                .is_some()
                .then(|| rtp_cfg.external_ip.clone())
                .flatten()
        });
        let bind_ip = Some(
            profile
                .effective_bind_ip(&proxy_bind, rtp_cfg.bind_ip.as_deref())
                .to_string(),
        );
        crate::call::MediaNetworkConfig {
            external_ip,
            bind_ip,
            rtp_start_port: profile.rtp_start_port.or(rtp_cfg.start_port),
            rtp_end_port: profile.rtp_end_port.or(rtp_cfg.end_port),
        }
    }

    pub fn apply_network_profile_to_media(
        &self,
        profile: &NetworkProfile,
        media: &mut crate::call::MediaConfig,
    ) {
        let net = self.media_network_for_profile(profile);
        media.external_ip = net.external_ip;
        media.bind_ip = net.bind_ip;
        if let Some(start) = profile.rtp_start_port {
            media.rtp_start_port = Some(start);
        }
        if let Some(end) = profile.rtp_end_port {
            media.rtp_end_port = Some(end);
        }
        media.sip_contact = Some(profile.sip_contact_config());
    }

    pub fn default_media_config(&self) -> MediaConfig {
        let rtp = self.rtp_config.load();
        let media_proxy = **self.media_proxy.load();
        let proxy_config = self.proxy_config.load();
        let mut media = MediaConfig::new()
            .with_proxy_mode(media_proxy)
            .with_external_ip(rtp.external_ip.clone())
            .with_bind_ip(rtp.bind_ip.clone())
            .with_rtp_start_port(rtp.start_port)
            .with_rtp_end_port(rtp.end_port)
            .with_webrtc_start_port(rtp.webrtc_start_port)
            .with_webrtc_end_port(rtp.webrtc_end_port)
            .with_ice_servers(rtp.ice_servers.clone())
            .with_enable_latching(proxy_config.enable_latching)
            .with_probation_max_packets(proxy_config.latching_probation_max_packets)
            .with_comfort_noise(rtp.comfort_noise, rtp.comfort_noise_level_db)
            .with_ice_lite(rtp.ice_lite)
            .with_relay_ready_timeout_secs(rtp.relay_ready_timeout_secs)
            .with_stall_detect_secs(rtp.stall_detect_secs)
            .with_media_trace_interval_secs(rtp.media_trace_interval_secs)
            .with_quality_stats(rtp.quality_stats.clone())
            .with_volume_stats(rtp.volume_stats.clone())
            .with_inband_dtmf(rtp.inband_dtmf);
        let profile = self.default_network_profile();
        self.apply_network_profile_to_media(&profile, &mut media);
        media
    }

    /// Hot-reload the full `[proxy]` section plus related platform settings
    /// from the on-disk configuration. The live `ProxyConfig` snapshot is
    /// swapped atomically so all per-request / per-call reads (`rtp_timeout`,
    /// dos settings, session timers, realms, codecs, latching, etc.) observe
    /// the new values on the next request/call. Existing in-flight calls keep
    /// the config they were created with. `data_context` is re-synced so trunk,
    /// route and ACL reloads also see the updated config.
    pub async fn reload_proxy_config(&self, config_path: &str) -> Result<String> {
        let config = crate::config::Config::load_async(config_path)
            .await
            .map_err(|e| anyhow!("Failed to load config: {e}"))?;
        let parts = self.reload_proxy_config_loaded(config).await?;
        Ok(Self::format_proxy_reload_message(&parts))
    }

    pub(crate) fn format_proxy_reload_message(parts: &[String]) -> String {
        if parts.is_empty() {
            "Proxy config reloaded (no changes detected)".to_string()
        } else {
            tracing::info!(changed = %parts.join(", "), "Proxy config hot-reloaded");
            format!("Proxy config applied: {}", parts.join(", "))
        }
    }

    /// Apply a freshly parsed `Config` to the live proxy/platform slots.
    /// Validates hot-reloaded settings fail-closed before mutating live state.
    pub(crate) async fn reload_proxy_config_loaded(
        &self,
        config: crate::config::Config,
    ) -> Result<Vec<String>> {
        // Validate top-level hot-reloaded settings before mutating any live state.
        if let Some(level) = config
            .log_level
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            crate::log_reload::validate_level(level).map_err(|e| anyhow!("{e}"))?;
        }

        let mut new_proxy = config.proxy.clone();
        if new_proxy.recording.is_none() {
            new_proxy.recording = config.recording.clone();
        }
        new_proxy.ensure_recording_defaults();
        if let Some(ref policy) = new_proxy.recording {
            crate::callrecord::recording_upload::RecordingUploadRuntime::validate_policy(policy)?;
        }
        let security = config.security.clone().unwrap_or_default();
        crate::security::BanStore::validate_security_config(&security).map_err(|e| anyhow!("{e}"))?;

        let security_changed = if let Some(bans) = self.bans.as_ref() {
            let old_cfg = bans.config_snapshot();
            let old_hook = bans.webhook_url_snapshot();
            let old_sig = format!("{:?}|{:?}", old_cfg, old_hook);
            let mail = config.mail.as_ref().and_then(|mail_config| {
                crate::mail::transport_from_config(Some(mail_config))
                    .map(|transport| (transport, mail_config.to.clone()))
            });
            bans.apply_config(&security, mail)
                .await
                .map_err(|e| anyhow!("{e}"))?;
            let new_sig = format!(
                "{:?}|{:?}",
                security.bans, security.alerts.webhook_url
            );
            old_sig != new_sig
        } else {
            false
        };

        let old_proxy = self.proxy_config.load();
        let new_arc = Arc::new(new_proxy.clone());

        // Atomically swap the live proxy config.
        self.proxy_config.store(new_arc.clone());

        // Keep data_context in sync so trunk/route/ACL reloads reuse the
        // updated config (generated dirs, use_db_config, etc.).
        self.data_context.update_config(new_arc.clone());

        // Propagate the platform-level ArcSwap fields that are also derived
        // from the top-level config sections.
        let mut new_rtp = config.rtp_config();
        if new_rtp.external_ip.is_none() {
            if let Some(ref url) = new_rtp.auto_external_ip {
                if let Ok(ip) = crate::auto_external_ip::detect_external_ip(url).await {
                    tracing::info!(ip = %ip, url = %url, "auto_external_ip detected on proxy reload");
                    new_rtp.external_ip = Some(ip.to_string());
                }
            }
        }
        let mut new_sip_contact = config.sip_contact_config();
        if new_sip_contact.sip_external_ip.is_none() {
            if let Some(ref url) = new_sip_contact.auto_sip_external_ip {
                if let Ok(ip) = crate::auto_external_ip::detect_external_ip(url).await {
                    tracing::info!(ip = %ip, url = %url, "auto_sip_external_ip detected on proxy reload");
                    new_sip_contact.sip_external_ip = Some(ip.to_string());
                }
            }
        }
        let new_profiles = config.network_profiles.clone();
        let new_default_profile = resolve_default_network_profile(
            &new_profiles,
            config.default_network_profile.as_deref(),
            &new_rtp,
            &new_sip_contact,
        );
        self.rtp_config.store(Arc::new(new_rtp));
        self.sip_contact_config.store(Arc::new(new_sip_contact));
        self.network_profiles.store(Arc::new(new_profiles.clone()));
        self.default_network_profile
            .store(Arc::new(new_default_profile.clone()));
        self.data_context.trunk_registrar().set_network_profiles(
            new_profiles, new_default_profile, config.proxy.clone(),
        );
        self.data_context.trunk_registrar().reconcile(&self.data_context.trunks_snapshot()).await;
        self.media_proxy.store(Arc::new(config.proxy.media_proxy));
        self.recording_policy
            .store(Arc::new(new_proxy.recording.clone()));
        self.emergency_config
            .store(Arc::new(new_proxy.emergency.clone()));

        // Push the new emergency config into the shared inspector so existing
        // inspections observe the updated numbers/trunk immediately.
        for entry in self.dialplan_inspectors.read().iter() {
            if let Some(emg) = entry.inspector.as_any()
                && let Some(inspector) =
                    emg.downcast_ref::<crate::proxy::emergency::EmergencyInspector>()
            {
                inspector.reload_from(&new_proxy);
            }
        }

        let mut parts: Vec<String> = Vec::new();
        if self.realtime_presets.load().as_ref() != &config.realtime {
            self.realtime_presets.store(Arc::new(config.realtime.clone()));
            parts.push("realtime".to_string());
        }
        let old = &old_proxy;
        if old.rtp_timeout != new_proxy.rtp_timeout {
            parts.push("rtp_timeout".to_string());
        }
        if old.realms != new_proxy.realms {
            parts.push("realms".to_string());
        }
        if old.registrar_expires != new_proxy.registrar_expires
            || old.max_registrar_expires != new_proxy.max_registrar_expires
        {
            parts.push("registrar_expires".to_string());
        }
        if old.dos_enabled != new_proxy.dos_enabled
            || old.dos_max_cps_per_ip != new_proxy.dos_max_cps_per_ip
            || old.dos_max_concurrent_per_ip != new_proxy.dos_max_concurrent_per_ip
            || old.dos_scan_probe_threshold != new_proxy.dos_scan_probe_threshold
            || old.dos_scan_block_duration_secs != new_proxy.dos_scan_block_duration_secs
        {
            parts.push("dos".to_string());
        }
        if security_changed {
            parts.push("security".to_string());
        }
        if old.session_timer != new_proxy.session_timer
            || old.session_timer_always != new_proxy.session_timer_always
            || old.session_expires != new_proxy.session_expires
        {
            parts.push("session_timer".to_string());
        }
        if old.audio_codecs != new_proxy.audio_codecs
            || old.video_codecs != new_proxy.video_codecs
            || format!("{:?}", old.audio_profile) != format!("{:?}", new_proxy.audio_profile)
        {
            parts.push("audio/video codecs".to_string());
        }
        if old.enable_latching != new_proxy.enable_latching
            || old.latching_probation_max_packets != new_proxy.latching_probation_max_packets
        {
            parts.push("latching".to_string());
        }
        if old.max_concurrency != new_proxy.max_concurrency {
            parts.push("max_concurrency".to_string());
        }
        if old.hold_music != new_proxy.hold_music {
            parts.push("hold_music".to_string());
        }
        if old.queue_hold_music != new_proxy.queue_hold_music {
            parts.push("queue_hold_music".to_string());
        }
        if old.queue_transfer_prompt_enabled != new_proxy.queue_transfer_prompt_enabled {
            parts.push("queue_transfer_prompt_enabled".to_string());
        }
        if old.queue_comfort_prompt_enabled != new_proxy.queue_comfort_prompt_enabled {
            parts.push("queue_comfort_prompt_enabled".to_string());
        }
        if old.queue_busy_prompt_enabled != new_proxy.queue_busy_prompt_enabled {
            parts.push("queue_busy_prompt_enabled".to_string());
        }
        if old.queue_agent_ringback_enabled != new_proxy.queue_agent_ringback_enabled {
            parts.push("queue_agent_ringback_enabled".to_string());
        }
        if old.queue_no_answer_prompt_enabled != new_proxy.queue_no_answer_prompt_enabled {
            parts.push("queue_no_answer_prompt_enabled".to_string());
        }
        if old.voicemail_greeting != new_proxy.voicemail_greeting {
            parts.push("voicemail_greeting".to_string());
        }
        if old.parallel_fork != new_proxy.parallel_fork
            || old.passthrough_failure != new_proxy.passthrough_failure
        {
            parts.push("routing".to_string());
        }
        if old.max_ring_time != new_proxy.max_ring_time {
            parts.push("max_ring_time".to_string());
        }
        if old.quality != new_proxy.quality {
            parts.push("quality".to_string());
        }
        if format!("{:?}", old.locator_webhook) != format!("{:?}", new_proxy.locator_webhook) {
            parts.push("locator_webhook".to_string());
        }
        // Auth/user backends and HttpCallRouter are built once at startup
        // (see SipServerBuilder::build); mark them honestly as restart-required.
        if format!("{:?}", old.jwt_auth) != format!("{:?}", new_proxy.jwt_auth) {
            parts.push("jwt_auth (restart required)".to_string());
        }
        if format!("{:?}", old.user_backends) != format!("{:?}", new_proxy.user_backends) {
            parts.push("user_backends (restart required)".to_string());
        }
        if format!("{:?}", old.http_router) != format!("{:?}", new_proxy.http_router) {
            parts.push("http_router (restart required)".to_string());
        }
        if old.ua_white_list != new_proxy.ua_white_list
            || old.ua_black_list != new_proxy.ua_black_list
            || old.ua_block_scanners != new_proxy.ua_block_scanners
            || old.trusted_proxies != new_proxy.trusted_proxies
            || old.uri_max_length != new_proxy.uri_max_length
            || old.uri_reject_malformed != new_proxy.uri_reject_malformed
        {
            parts.push("acl/uri".to_string());
        }
        if format!("{:?}", old.emergency) != format!("{:?}", new_proxy.emergency) {
            parts.push("emergency".to_string());
        }
        if old.blind_transfer_use_refer != new_proxy.blind_transfer_use_refer {
            parts.push("transfer".to_string());
        }
        if old.session_cmd_channel_capacity != new_proxy.session_cmd_channel_capacity
            || old.session_state_channel_capacity != new_proxy.session_state_channel_capacity
        {
            parts.push("session channel capacity".to_string());
        }

        // Restart the RWI webhook handler when `[rwi_webhook]` changed so the
        // new url/headers/event filter take effect without a process restart.
        // The previous handler drains buffered events and exits once its
        // sender is replaced. When the gateway itself doesn't exist yet (no
        // `[rwi]` and previously no `[rwi_webhook]`), a restart is required to
        // create it.
        if format!("{:?}", self.rwi_webhook_config.load().as_ref())
            != format!("{:?}", config.rwi_webhook.as_ref())
        {
            match self.rwi_gateway.as_ref() {
                Some(gateway) => {
                    crate::rwi::webhook::restart_rwi_webhook_handler(
                        gateway,
                        config.rwi_webhook.clone(),
                    );
                    parts.push("rwi_webhook".to_string());
                }
                None if config.rwi_webhook.is_some() => {
                    parts.push("rwi_webhook (restart required)".to_string());
                }
                _ => {}
            }
            self.rwi_webhook_config
                .store(Arc::new(config.rwi_webhook.clone()));
        }

        let prev_trust_forward =
            crate::handler::middleware::clientaddr::forwarded_headers_trusted();
        if prev_trust_forward != config.trust_forward_headers {
            crate::handler::middleware::clientaddr::set_trust_forwarded_headers(
                config.trust_forward_headers,
            );
            tracing::info!(
                trust_forward_headers = config.trust_forward_headers,
                "trust_forward_headers hot-reloaded"
            );
            parts.push("trust_forward_headers".to_string());
        }

        if crate::log_reload::sync_configured_log_level(config.log_level.as_deref())
            .map_err(|e| anyhow!("{e}"))?
        {
            parts.push("log_level".to_string());
        }

        if format!("{:?}", old.recording) != format!("{:?}", new_proxy.recording) {
            parts.push("recording".to_string());
        }

        Ok(parts)
    }

    /// The server-wide recording policy in force — the ONE resolver every
    /// consumer goes through (dialplan builder, session install path,
    /// conference scope check, originate ringback, CDR reporting).
    ///
    /// Source: the live `[recording]` slot. The slot is seeded from the
    /// config file at boot (`[proxy.recording]`, else top-level
    /// `[recording]`) and rewritten by the console recording settings and by
    /// every reload path, so it always holds the policy in force;
    /// `proxy_config.recording` is the fallback for a server built without
    /// the slot (tests, embedded callers).
    pub fn base_recording_policy(&self) -> Option<RecordingPolicy> {
        self.recording_policy
            .load()
            .as_ref()
            .clone()
            .or_else(|| self.proxy_config.load().recording.clone())
    }

    /// The policy a call is recorded under: the server-wide policy with the
    /// call's route-layer overrides (`[route]` hint / trunk / queue
    /// `recording` block) merged on top.
    ///
    /// Override rules, low → high; a higher layer wins only where it is set:
    ///
    /// 1. the config file (`[proxy.recording]`, else `[recording]`);
    /// 2. the console recording settings — these rewrite the live slot and
    ///    so replace layer 1 as a whole;
    /// 3. the call's route layer — [`RecordingPolicy::merge_with`]: every
    ///    `Some` / non-empty field wins, and `scopes` merge per key, so a
    ///    route may flip one scope without restating the rest.
    ///
    /// Per-call requests (RWI `record.start`, app recordings, the CC agent
    /// segment) are not layers of this chain: they start their own segments
    /// on top of whatever this resolves to.
    pub fn effective_recording_policy(
        &self,
        overrides: Option<&RecordingPolicy>,
    ) -> Option<RecordingPolicy> {
        match (self.base_recording_policy(), overrides) {
            (Some(base), Some(overrides)) => Some(base.merge_with(overrides)),
            (None, Some(overrides)) => Some(overrides.clone()),
            (Some(base), None) => Some(base),
            (None, None) => None,
        }
    }

    /// Hot-reload recording policy from the on-disk configuration. New calls
    /// will use the updated policy immediately; existing calls are unaffected.
    /// Fails closed if an enabled S3/HTTP upload target cannot be built.
    pub async fn reload_recording_settings(&self, config_path: &str) -> Result<String> {
        let config = crate::config::Config::load_async(config_path)
            .await
            .map_err(|e| anyhow!("Failed to load config: {e}"))?;

        let mut new_policy = config.proxy.recording.or(config.recording);
        if let Some(ref mut policy) = new_policy {
            if policy.path.is_none() {
                policy.path = Some(crate::config::default_config_recorder_path());
            }
            crate::callrecord::recording_upload::RecordingUploadRuntime::validate_policy(policy)?;
        }

        self.recording_policy.store(Arc::new(new_policy.clone()));

        // Keep `proxy_config.recording` in sync so callers that fall back from
        // `recording_policy` to `proxy_config.recording` cannot resurrect a
        // cleared policy from boot.
        let mut updated_proxy = (**self.proxy_config.load()).clone();
        updated_proxy.recording = new_policy.clone();
        let updated_proxy = Arc::new(updated_proxy);
        self.proxy_config.store(updated_proxy.clone());
        self.data_context.update_config(updated_proxy);

        if let Some(ref policy) = new_policy {
            if policy.enabled.unwrap_or(false) {
                Ok(format!(
                    "Recording policy applied (enabled, type={})",
                    policy
                        .recording_type
                        .as_ref()
                        .map(|t| format!("{t:?}"))
                        .unwrap_or_else(|| "default".to_string())
                ))
            } else {
                Ok("Recording policy applied (disabled)".to_string())
            }
        } else {
            Ok("Recording policy cleared".to_string())
        }
    }
    pub async fn reload_sipflow(&self, config_path: &str) -> Result<String> {
        let config = crate::config::Config::load_async(config_path)
            .await
            .map_err(|e| anyhow!("Failed to load config: {e}"))?;

        let old_mode = self
            .sipflow_config
            .load()
            .as_ref()
            .as_ref()
            .map(|c| match c {
                crate::config::SipFlowConfig::Local { .. } => "local",
                crate::config::SipFlowConfig::Remote { .. } => "remote",
            })
            .unwrap_or("none");

        if let Some(ref new_cfg) = config.sipflow {
            let new_backend =
                crate::sipflow::backend::create_backend(new_cfg, self.cancel_token.clone())
                    .await
                    .map_err(|e| anyhow!("Failed to create SipFlow backend: {e}"))?;
            let new_mode = match new_cfg {
                crate::config::SipFlowConfig::Local { .. } => "local",
                crate::config::SipFlowConfig::Remote { .. } => "remote",
            };

            if let Some(ref sf) = self.sip_flow {
                sf.swap_backend(new_backend);
            }
            self.sipflow_config.store(Arc::new(Some(new_cfg.clone())));

            tracing::info!(old_mode, new_mode, "SipFlow backend hot-reloaded");
            Ok(format!(
                "SipFlow backend hot-reloaded: {old_mode} → {new_mode}"
            ))
        } else {
            if let Some(ref sf) = self.sip_flow {
                sf.clear_backend();
            }
            self.sipflow_config.store(Arc::new(None));

            tracing::info!(old_mode, "SipFlow backend removed (disabled)");
            Ok(format!("SipFlow disabled (was {old_mode})"))
        }
    }

    pub async fn is_same_realm(&self, callee_realm: &str) -> bool {
        let (host, port) = if let Some(pos) = callee_realm.find(':') {
            (
                &callee_realm[..pos],
                callee_realm[pos + 1..].parse::<u16>().ok(),
            )
        } else {
            (callee_realm, None)
        };

        let proxy_config = self.proxy_config.load();
        let is_my_port = |p: u16| {
            proxy_config.udp_port == Some(p)
                || proxy_config.tcp_port == Some(p)
                || proxy_config.tls_port == Some(p)
                || proxy_config.ws_port == Some(p)
        };

        match host {
            "localhost" | "127.0.0.1" | "::1" => port.map(is_my_port).unwrap_or(true),
            _ => {
                if let Some(external_ip) = self.rtp_config.load().external_ip.as_ref()
                    && external_ip == host
                {
                    return port.map(is_my_port).unwrap_or(true);
                }
                if let Some(realms) = proxy_config.realms.as_ref() {
                    for item in realms {
                        if item == callee_realm {
                            return true;
                        }
                        if item == host {
                            return port.map(is_my_port).unwrap_or(true);
                        }
                    }
                }
                let realms_empty = proxy_config.realms.as_ref().map_or(true, |v| v.is_empty());
                if Self::realm_matches_listen_addrs(
                    host,
                    port,
                    &self.local_listen_addrs,
                    realms_empty,
                ) {
                    return true;
                }
                self.user_backend.is_same_realm(callee_realm).await
            }
        }
    }

    /// Compare a callee `host:port` realm against the startup listener
    /// snapshot (`local_listen_addrs`). Pure function of its inputs so the
    /// matching rules stay unit-testable; mirrors the previous
    /// `Endpoint::get_addrs()` comparison exactly, minus the remote
    /// connection addresses that must never be consulted: remote peers
    /// (trunk gateways, NAT'd UAs) leaking into this check used to make
    /// external realms look "same realm" and blackhole their calls.
    fn realm_matches_listen_addrs(
        host: &str,
        port: Option<u16>,
        listen_addrs: &[(String, Option<u16>)],
        realms_empty: bool,
    ) -> bool {
        listen_addrs.iter().any(|(addr_host, addr_port)| {
            if addr_host == host {
                port.map(|p| *addr_port == Some(p)).unwrap_or(true)
            } else if realms_empty && (addr_host == "0.0.0.0" || addr_host == "::") {
                port.map(|p| *addr_port == Some(p)).unwrap_or(true)
            } else {
                false
            }
        })
    }

    /// Resolve the original-header passthrough rule for a callee destination.
    ///
    /// Internal destinations (same realm / registered AOR / home-proxy) always
    /// passthrough every custom header. External destinations use the
    /// destination trunk's `header_passthrough` config when it has one
    /// (`all` / `whitelist` / `blacklist` / `x_only`); a trunk without the
    /// config forwards no custom headers (legacy behaviour).
    ///
    /// `routed_trunk` is the name of the trunk the route table selected
    /// (`OutboundTrunkContext.name`): its rule applies directly. Legs that
    /// reach a trunk without a route (app/queue/transfer) fall back to
    /// matching `callee_uri` host:port against the trunk list.
    pub async fn header_passthrough_for(
        &self,
        target: &crate::call::Location,
        callee_is_same_realm: bool,
        callee_uri: &rsipstack::sip::Uri,
        routed_trunk: Option<&str>,
    ) -> Option<crate::proxy::routing::HeaderPassthrough> {
        use crate::proxy::routing::{HeaderPassthrough, find_trunk_by_dest};

        let trunks = self.data_context.trunks_snapshot();
        if let Some(name) = routed_trunk {
            return trunks.get(name).and_then(|trunk| trunk.header_passthrough.clone());
        }

        let internal =
            callee_is_same_realm || target.registered_aor.is_some() || target.home_proxy.is_some();
        if internal {
            return Some(HeaderPassthrough::all());
        }

        let host = callee_uri.host().to_string();
        let port = callee_uri.host_with_port.port.map(|p| p.0).unwrap_or(5060);
        find_trunk_by_dest(&trunks, &host, port).and_then(|trunk| trunk.header_passthrough.clone())
    }
}

/// Resolve this node's cluster-internal address from the `[cluster].peers` list by
/// matching a peer `addr:sip_port` entry against the local endpoint listener
/// addresses (`addr:port` strings). The matching peer entry IS this node, so its
/// address is what other peers use to reach us. Returns `None` when no peer entry
/// matches (e.g. NAT where the peer address is not on a local interface).
///
/// Wildcard binds (`0.0.0.0`/`::`) report no concrete local address, so peers
/// entries for this node are additionally matched against the host's network
/// interface addresses — otherwise `cluster_self_addr` never resolves and
/// registrations get stamped with the NAT/external contact instead of the
/// cluster-internal address.
fn resolve_cluster_self_addr(peers: &[ClusterPeer], local_addr_strs: &[String]) -> Option<SipAddr> {
    resolve_cluster_self_addr_with_interfaces(peers, local_addr_strs, &crate::utils::local_ips())
}

fn resolve_cluster_self_addr_with_interfaces(
    peers: &[ClusterPeer],
    local_addr_strs: &[String],
    interface_ips: &std::collections::HashSet<String>,
) -> Option<SipAddr> {
    let matched = match crate::config::match_self_peer_by_listeners(peers, local_addr_strs) {
        Some(peer) => peer,
        None => {
            let wildcard = local_addr_strs.iter().any(|la| {
                let host = la.rsplit_once(':').map(|(h, _)| h).unwrap_or(la.as_str());
                host == "0.0.0.0" || host == "::" || host.is_empty()
            });
            if !wildcard {
                return None;
            }
            crate::config::match_self_peer_by_interfaces(peers, interface_ips)?
        }
    };
    let peer_sip_addr = format!("{}:{}", matched.addr, matched.sip_port);
    HostWithPort::try_from(peer_sip_addr.as_str())
        .ok()
        .map(|addr| SipAddr { r#type: None, addr })
}

fn build_contact_uri(
    contact_username: &str,
    addr: &SipAddr,
    fallback_transport: Option<Transport>,
) -> rsipstack::sip::Uri {
    let transport = addr.r#type.or(fallback_transport);
    let mut params = Vec::new();
    if let Some(transport) = transport
        && !matches!(transport, Transport::Udp)
    {
        params.push(Param::Transport(transport));
    }
    rsipstack::sip::Uri {
        scheme: transport.map(|t| t.sip_scheme()),
        auth: Some(Auth {
            user: contact_username.to_string(),
            password: None,
        }),
        host_with_port: addr.addr.clone(),
        params,
        ..Default::default()
    }
}

struct CompositeMessageInspector {
    inspectors: Vec<Box<dyn MessageInspector>>,
}

impl MessageInspector for CompositeMessageInspector {
    fn before_send(
        &self,
        mut msg: rsipstack::sip::SipMessage,
        dest: Option<&rsipstack::transport::SipAddr>,
    ) -> rsipstack::sip::SipMessage {
        for inspector in &self.inspectors {
            msg = inspector.before_send(msg, dest);
        }
        msg
    }

    fn after_received(
        &self,
        mut msg: rsipstack::sip::SipMessage,
        from: Option<&rsipstack::transport::SipAddr>,
    ) -> rsipstack::sip::SipMessage {
        for inspector in &self.inspectors {
            msg = inspector.after_received(msg, from);
        }
        msg
    }
}

#[cfg(unix)]
async fn log_rlimit_nofile() {
    if let Ok(content) = tokio::fs::read_to_string("/proc/self/limits").await {
        for line in content.lines() {
            if line.contains("open files") || line.contains("Max open files") {
                info!("{line}");
                return;
            }
        }
    }
    // Fallback: check current fd count vs a reasonable estimate
    let mut count = 0;
    if let Ok(mut entries) = tokio::fs::read_dir("/proc/self/fd").await {
        while let Ok(Some(_)) = entries.next_entry().await {
            count += 1;
        }
    }
    info!("RLIMIT_NOFILE: current fd count ~{count}");
}

#[cfg(test)]
mod contact_uri_tests {
    use super::*;
    use crate::config::{ClusterPeer, SipContactConfig};
    use rsipstack::sip::HostWithPort;

    #[tokio::test]
    async fn transaction_log_correlation_preserves_complete_sip_call_id() {
        use crate::proxy::tests::common::{create_test_request, create_test_server, create_transaction};

        let (logs, _log_guard, _interest) = crate::log_capture::LogCapture::start();
        let (inner, config) = create_test_server().await;
        let proxy = SipServer {
            modules: Arc::new(vec![Box::new(crate::proxy::call::CallModule::new(config, inner.clone()))]),
            inner,
        };
        let mut request = create_test_request(rsipstack::sip::Method::Options, "alice", None, "example.test", None);
        request.headers.unique_push(rsipstack::sip::Header::To(
            rsipstack::sip::headers::To::new("<sip:alice@example.test>;tag=remote-tag")));
        let call_id = request.call_id_header().unwrap().value().to_string();
        let (tx, _endpoint) = create_transaction(request).await;
        let (sender, incoming) = tokio::sync::mpsc::unbounded_channel();
        sender.send(tx).unwrap();
        drop(sender);
        proxy.handle_incoming(incoming).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !logs.text().contains("transaction processed in") {
                tokio::task::yield_now().await;
            }
        }).await.expect("transaction must finish");
        let text = logs.text();
        for message in ["call transaction begin", "transaction processed in"] {
            let line = text.lines().find(|line| line.contains(message)).unwrap();
            let actual = line.split_whitespace()
                .find_map(|field| field.strip_prefix("call_id=")).unwrap();
            assert_eq!(actual.trim_matches('"'), call_id, "{line}");
        }
        let found = logs.search(&call_id).await;
        assert!(found.iter().any(|line| line.contains("call transaction begin")));
        assert!(found.iter().any(|line| line.contains("transaction processed in")));
        proxy.stop();
    }

    #[tokio::test]
    async fn incoming_udp_contact_uses_packet_source_and_local_network_policy() -> anyhow::Result<()> {
        use crate::proxy::tests::common::{create_test_request, create_test_server_with_config};
        use rsipstack::transaction::key::{TransactionKey, TransactionRole};
        use rsipstack::transport::{TransportEvent, udp::UdpInner};

        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        let local = socket.local_addr()?;
        let external = SocketAddr::new("203.0.113.10".parse()?, local.port());
        let connection = UdpConnection::attach(
            UdpInner { conn: std::sync::Arc::new(socket), addr: local.into() }, Some(external), None,
        ).await;
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        // The SIP headers claim a public host; only the packet source is LAN.
        let request = create_test_request(rsipstack::sip::Method::Invite, "alice", None, "198.51.100.20", None);
        peer.send_to(request.to_string().as_bytes(), local).await?;
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let event = tokio::select! {
            result = connection.serve_loop(sender) => panic!("UDP receive loop stopped: {result:?}"),
            event = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv()) => event?.unwrap(),
        };
        let TransportEvent::Incoming(rsipstack::sip::SipMessage::Request(request), connection, _) = event else {
            panic!("expected incoming UDP INVITE");
        };
        assert_eq!(connection.get_addr().addr.to_string(), external.to_string());
        let (server, _) = create_test_server_with_config(ProxyConfig {
            addr: "0.0.0.0".into(),
            udp_port: Some(local.port()),
            ..Default::default()
        }).await;
        let key = TransactionKey::from_request(&request, TransactionRole::Server)?;
        let tx = Transaction::new_server(key, request, server.endpoint.inner.clone(), Some(connection));
        for (always_bind, lan_enabled, expected) in [
            (false, true, "127.0.0.1"),
            (false, false, "203.0.113.10"),
            (true, false, "127.0.0.1"),
        ] {
            server.sip_contact_config.store(Arc::new(SipContactConfig {
                sip_external_ip: Some("203.0.113.10".into()),
                contact_lan_use_bind: lan_enabled,
                sip_contact_always_bind: always_bind,
                ..Default::default()
            }));
            let contact = server.contact_uri_for_transaction(&tx).unwrap();
            assert_eq!(contact.host_with_port.host.to_string(), expected);
            assert_eq!(contact.host_with_port.port, Some(local.port().into()));
        }
        Ok(())
    }

    #[tokio::test]
    async fn outgoing_contact_uses_our_listener_port() -> anyhow::Result<()> {
        use crate::proxy::tests::common::create_test_server_with_config;
        let (server, _) = create_test_server_with_config(ProxyConfig {
            addr: "0.0.0.0".into(),
            udp_port: Some(15070),
            ..Default::default()
        }).await;
        server.sip_contact_config.store(Arc::new(SipContactConfig {
            sip_external_ip: Some("203.0.113.10".into()),
            ..Default::default()
        }));
        for transport in [Transport::Ws, Transport::Wss] {
            let target = crate::call::Location {
                aor: "sip:browser@client.invalid;transport=ws".try_into()?,
                destination: Some(sip_addr("127.0.0.1:25070", Some(transport))),
                ..Default::default()
            };
            let contact = server.contact_uri_for_location(&target).unwrap();
            assert_eq!(contact.host_with_port.to_string(), "127.0.0.1:15070");
        }
        server.proxy_config.store(Arc::new(ProxyConfig {
            addr: "0.0.0.0".into(),
            udp_port: Some(15070),
            tcp_port: Some(15071),
            tls_port: Some(15072),
            ws_port: Some(15073),
            ..Default::default()
        }));
        for (transport, port) in [
            (Transport::Udp, 15070),
            (Transport::Tcp, 15071),
            (Transport::Tls, 15072),
            (Transport::Ws, 15073),
            (Transport::Wss, 15073),
        ] {
            let target = crate::call::Location {
                aor: "sip:callee@127.0.0.1:25070".try_into()?,
                destination: Some(sip_addr("127.0.0.1:25070", Some(transport))),
                ..Default::default()
            };
            let contact = server.contact_uri_for_location(&target).unwrap();
            assert_eq!(contact.host_with_port.to_string(), format!("127.0.0.1:{port}"));
        }
        Ok(())
    }

    fn sip_addr(value: &str, transport: Option<Transport>) -> SipAddr {
        SipAddr {
            r#type: transport,
            addr: HostWithPort::try_from(value).expect("valid SIP address"),
        }
    }

    #[test]
    fn contact_uri_uses_tls_listener_address_and_transport() {
        let addr = sip_addr("[2001:db8::20]:5061", Some(Transport::Tls));

        let uri = build_contact_uri("rustpbx", &addr, Some(Transport::Udp));

        assert_eq!(
            uri.to_string(),
            "sips:rustpbx@[2001:db8::20]:5061;transport=TLS"
        );
    }

    #[test]
    fn contact_uri_falls_back_to_connection_transport() {
        let addr = sip_addr("[2001:db8::20]:5061", None);

        let uri = build_contact_uri("rustpbx", &addr, Some(Transport::Tls));

        assert_eq!(
            uri.to_string(),
            "sips:rustpbx@[2001:db8::20]:5061;transport=TLS"
        );
    }

    #[test]
    fn contact_uri_from_listener_not_ephemeral_port() {
        let proxy = ProxyConfig {
            addr: "192.168.10.252".to_string(),
            udp_port: Some(5060),
            tls_port: Some(5061),
            ..ProxyConfig::default()
        };
        let contact = SipContactConfig {
            sip_external_ip: Some("203.0.113.10".to_string()),
            contact_lan_use_bind: true,
            ..Default::default()
        };
        let addr = crate::proxy::sip_contact::build_contact_sip_addr(
            &proxy,
            &contact,
            Some("203.0.113.10"),
            Transport::Tls,
            Some("127.0.0.1".parse().unwrap()),
        )
        .unwrap();
        assert_eq!(addr.addr.to_string(), "192.168.10.252:5061");
        assert_eq!(addr.r#type, Some(Transport::Tls));
    }

    #[test]
    fn udp_contact_uri_does_not_add_transport_parameter() {
        let addr = sip_addr("192.0.2.20:5060", Some(Transport::Udp));

        let uri = build_contact_uri("rustpbx", &addr, None);

        assert_eq!(uri.to_string(), "sip:rustpbx@192.0.2.20:5060");
    }

    #[test]
    fn realm_listen_matches_exact_listener_host_and_port() {
        let listens = vec![
            ("192.168.1.10".to_string(), Some(15060u16)),
            ("pbx.example.com".to_string(), Some(5060u16)),
        ];
        assert!(SipServerInner::realm_matches_listen_addrs(
            "pbx.example.com",
            Some(5060),
            &listens,
            false
        ));
        assert!(SipServerInner::realm_matches_listen_addrs(
            "192.168.1.10",
            Some(15060),
            &listens,
            false
        ));
    }

    #[test]
    fn realm_listen_matches_listener_host_without_port_in_realm() {
        let listens = vec![("192.168.1.10".to_string(), Some(15060u16))];
        // Callee realm with no ":port" → port None → any bound port matches.
        assert!(SipServerInner::realm_matches_listen_addrs(
            "192.168.1.10",
            None,
            &listens,
            false
        ));
    }

    #[test]
    fn realm_listen_rejects_wrong_port_on_matching_host() {
        let listens = vec![("192.168.1.10".to_string(), Some(15060u16))];
        assert!(!SipServerInner::realm_matches_listen_addrs(
            "192.168.1.10",
            Some(9999),
            &listens,
            false
        ));
        assert!(!SipServerInner::realm_matches_listen_addrs(
            "192.168.1.10",
            Some(5060),
            &listens,
            false
        ));
    }

    #[test]
    fn realm_listen_wildcard_bind_matches_only_when_realms_empty() {
        let listens = vec![("0.0.0.0".to_string(), Some(15060u16))];
        // realms empty → wildcard bind answers any host on its bound port.
        assert!(SipServerInner::realm_matches_listen_addrs(
            "any.provider.net",
            Some(15060),
            &listens,
            true
        ));
        // realms configured → wildcard bind must NOT claim foreign hosts.
        assert!(!SipServerInner::realm_matches_listen_addrs(
            "any.provider.net",
            Some(15060),
            &listens,
            false
        ));
        // Still port-sensitive on the wildcard bind.
        assert!(!SipServerInner::realm_matches_listen_addrs(
            "8.8.8.8",
            Some(5060),
            &listens,
            true
        ));
    }

    #[test]
    fn realm_listen_wildcard_ipv6_bind_matches_when_realms_empty() {
        let listens = vec![("::".to_string(), Some(5060u16))];
        assert!(SipServerInner::realm_matches_listen_addrs(
            "203.0.113.9",
            Some(5060),
            &listens,
            true
        ));
        assert!(!SipServerInner::realm_matches_listen_addrs(
            "203.0.113.9",
            Some(5060),
            &listens,
            false
        ));
    }

    /// Regression anchor for the transport-connection leak fix: remote peer
    /// addresses (trunk gateways / NAT'd UAs / disconnected WS clients
    /// accumulated in the transport connection cache) must never satisfy a
    /// same-realm check. The old `endpoint.get_addrs()` path consulted them,
    /// so a callee realm that happened to equal a cached remote `ip:port`
    /// was routed internally and blackholed.
    #[test]
    fn realm_listen_ignores_remote_connection_addresses() {
        let listens = vec![("10.0.0.5".to_string(), Some(5060u16))];
        // A remote trunk peer cached in the connection table.
        assert!(!SipServerInner::realm_matches_listen_addrs(
            "1.2.3.4",
            Some(5080),
            &listens,
            false
        ));
        // Remote host that even shares our listen port.
        assert!(!SipServerInner::realm_matches_listen_addrs(
            "1.2.3.4",
            Some(5060),
            &listens,
            false
        ));
    }

    #[test]
    fn realm_listen_empty_snapshot_never_matches() {
        // Defensive: a server with no captured listeners must not claim
        // same-realm via this path (call falls through to user_backend).
        let listens: Vec<(String, Option<u16>)> = vec![];
        assert!(!SipServerInner::realm_matches_listen_addrs(
            "192.168.1.10",
            Some(5060),
            &listens,
            true
        ));
    }

    #[test]
    fn resolve_cluster_self_addr_matches_peer_sip_port_against_local_listener() {
        let peers = vec![
            ClusterPeer {
                addr: "172.25.224.232".to_string(),
                sip_port: 15060,
                ami_port: 13080,
            },
            ClusterPeer {
                addr: "172.25.225.2".to_string(),
                sip_port: 15060,
                ami_port: 13080,
            },
        ];
        // This node is the first peer (Node B); its listener matches peer[0].
        let local_addrs = vec![
            "172.25.224.232:15060".to_string(),
            "192.0.2.247:15060".to_string(),
        ];

        let result = resolve_cluster_self_addr(&peers, &local_addrs).unwrap();

        assert_eq!(result.addr.to_string(), "172.25.224.232:15060");
        assert!(result.r#type.is_none());
    }

    #[test]
    fn resolve_cluster_self_addr_returns_none_when_no_peer_matches() {
        let peers = vec![ClusterPeer {
            addr: "10.0.0.1".to_string(),
            sip_port: 5060,
            ami_port: 5038,
        }];
        let local_addrs = vec!["172.25.224.232:15060".to_string()];

        assert!(resolve_cluster_self_addr(&peers, &local_addrs).is_none());
    }

    #[test]
    fn resolve_cluster_self_addr_returns_none_for_empty_peer_list() {
        let local_addrs = vec!["127.0.0.1:15060".to_string()];

        assert!(resolve_cluster_self_addr(&[], &local_addrs).is_none());
    }

    #[test]
    fn resolve_cluster_self_addr_matches_interface_ip_when_listener_is_wildcard() {
        let peers = vec![
            ClusterPeer {
                addr: "172.25.224.232".to_string(),
                sip_port: 15060,
                ami_port: 13080,
            },
            ClusterPeer {
                addr: "172.25.225.2".to_string(),
                sip_port: 15060,
                ami_port: 13080,
            },
        ];
        // Wildcard bind: the endpoint only reports 0.0.0.0, so the listener
        // alone can never match a peers entry. The host interface IP breaks
        // the tie.
        let local_addrs = vec!["0.0.0.0:15060".to_string()];
        let interfaces: std::collections::HashSet<String> =
            ["172.25.225.2".to_string()].into_iter().collect();

        let result =
            resolve_cluster_self_addr_with_interfaces(&peers, &local_addrs, &interfaces).unwrap();

        assert_eq!(result.addr.to_string(), "172.25.225.2:15060");
    }

    #[test]
    fn resolve_cluster_self_addr_wildcard_still_none_when_peer_not_on_any_interface() {
        let peers = vec![ClusterPeer {
            addr: "10.9.9.9".to_string(),
            sip_port: 15060,
            ami_port: 13080,
        }];
        let local_addrs = vec!["0.0.0.0:15060".to_string()];
        let interfaces: std::collections::HashSet<String> =
            ["172.25.225.2".to_string()].into_iter().collect();

        assert!(
            resolve_cluster_self_addr_with_interfaces(&peers, &local_addrs, &interfaces).is_none()
        );
    }

    #[test]
    fn resolve_cluster_self_addr_concrete_bind_does_not_consult_interfaces() {
        // A concrete listener that matches no peer must stay None even when
        // the interface list would have matched — non-wildcard deployments
        // keep the strict listener semantics.
        let peers = vec![ClusterPeer {
            addr: "172.25.224.232".to_string(),
            sip_port: 15060,
            ami_port: 13080,
        }];
        let local_addrs = vec!["192.168.1.10:15060".to_string()];
        let interfaces: std::collections::HashSet<String> =
            ["172.25.224.232".to_string()].into_iter().collect();

        assert!(
            resolve_cluster_self_addr_with_interfaces(&peers, &local_addrs, &interfaces).is_none()
        );
    }

    #[tokio::test]
    async fn reload_proxy_config_swaps_live_snapshot_and_syncs_data_context() {
        use crate::proxy::tests::common::create_test_server;
        use std::io::Write;

        let _log_lock = crate::log_reload::test_lock();
        let _trust_guard =
            crate::handler::middleware::clientaddr::TrustForwardedHeadersGuard::set(false);
        let (server, _) = create_test_server().await;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rustpbx.toml");
        let mut file = std::fs::File::create(&path).expect("create config file");
        let toml = r#"
[proxy]
addr = "0.0.0.0"
rtp_timeout = 42
registrar_expires = 120
dos_enabled = true
session_timer = true
max_ring_time = 45
"#;
        file.write_all(toml.as_bytes()).expect("write config");
        drop(file);

        let msg = server
            .reload_proxy_config(path.to_str().unwrap())
            .await
            .expect("reload should succeed");

        assert!(
            msg.contains("rtp_timeout"),
            "message should mention rtp_timeout, got: {msg}"
        );
        assert_eq!(server.proxy_config.load().rtp_timeout, Some(42));
        assert_eq!(server.proxy_config.load().registrar_expires, Some(120));
        assert!(server.proxy_config.load().dos_enabled);
        assert!(server.proxy_config.load().session_timer);
        assert_eq!(server.proxy_config.load().max_ring_time, Some(45));
        assert!(
            msg.contains("max_ring_time"),
            "message should mention max_ring_time, got: {msg}"
        );
        // data_context must see the same live config.
        assert_eq!(server.data_context.config().rtp_timeout, Some(42));
    }

    #[tokio::test]
    async fn reload_proxy_config_reports_no_changes_when_identical() {
        use crate::proxy::tests::common::create_test_server;
        use std::io::Write;

        let (_log_guard, _layer) =
            crate::log_reload::TestLogFilterGuard::install(crate::log_reload::LevelSpec::configured(None), None);
        let _trust_guard =
            crate::handler::middleware::clientaddr::TrustForwardedHeadersGuard::set(false);
        let (server, config) = create_test_server().await;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rustpbx.toml");
        let mut file = std::fs::File::create(&path).expect("create config file");
        let toml = format!(
            "\n[proxy]\naddr = \"0.0.0.0\"\nrtp_timeout = {}\n",
            config.rtp_timeout.unwrap_or(15)
        );
        file.write_all(toml.as_bytes()).expect("write config");
        drop(file);

        // First reload applies, second is a no-change.
        server
            .reload_proxy_config(path.to_str().unwrap())
            .await
            .expect("reload should succeed");
        let msg = server
            .reload_proxy_config(path.to_str().unwrap())
            .await
            .expect("reload should succeed");
        assert!(
            msg.contains("no changes detected"),
            "expected no-op message, got: {msg}"
        );
    }

    #[tokio::test]
    async fn reload_proxy_config_hot_reloads_trust_forward_headers_and_log_level_and_fails_closed() {
        use crate::handler::middleware::clientaddr::{
            TrustForwardedHeadersGuard, forwarded_headers_trusted,
        };
        use crate::log_reload::{LevelSpec, TestLogFilterGuard, status};
        use crate::proxy::tests::common::create_test_server;

        let (_log_guard, _layer) = TestLogFilterGuard::install(LevelSpec::configured(None), None);
        let _trust_guard = TrustForwardedHeadersGuard::set(false);
        let (server, _) = create_test_server().await;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rustpbx.toml");

        // 1. Flip trust_forward_headers on and raise log_level to debug.
        std::fs::write(
            &path,
            "trust_forward_headers = true\nlog_level = \"debug\"\n[proxy]\naddr = \"0.0.0.0\"\n",
        )
        .unwrap();
        let msg = server
            .reload_proxy_config(path.to_str().unwrap())
            .await
            .expect("valid reload");
        assert!(msg.contains("trust_forward_headers"), "{msg}");
        assert!(msg.contains("log_level"), "{msg}");
        assert!(forwarded_headers_trusted());
        assert_eq!(status().active, "debug");
        assert_eq!(status().configured, "debug");

        // 2. Malformed log_level fails closed BEFORE mutating trust_forward_headers.
        std::fs::write(
            &path,
            "trust_forward_headers = false\nlog_level = \"info,bad[\"\n[proxy]\naddr = \"0.0.0.0\"\n",
        )
        .unwrap();
        let err = server
            .reload_proxy_config(path.to_str().unwrap())
            .await
            .expect_err("invalid log_level must fail closed");
        assert!(err.to_string().contains("Invalid log level"), "{err}");
        assert!(
            forwarded_headers_trusted(),
            "failed reload must leave trust_forward_headers untouched"
        );
        assert_eq!(status().active, "debug");

        // 3. Clearing log_level and turning trust_forward_headers off both apply.
        std::fs::write(&path, "trust_forward_headers = false\n[proxy]\naddr = \"0.0.0.0\"\n")
            .unwrap();
        let msg = server
            .reload_proxy_config(path.to_str().unwrap())
            .await
            .expect("clear reload");
        assert!(msg.contains("trust_forward_headers"), "{msg}");
        assert!(msg.contains("log_level"), "{msg}");
        assert!(!forwarded_headers_trusted());
        assert_eq!(status().active, "info");
    }

    /// The live sipflow slot is shared with the app-level upload hooks and
    /// console: `reload_sipflow` storing the new `[sipflow.upload]` must be
    /// visible through it, so HTTP uploaders take effect without a restart.
    #[tokio::test]
    async fn reload_sipflow_propagates_upload_config_to_shared_slot() {
        use crate::proxy::tests::common::create_test_server;
        use std::io::Write;

        let (server, _) = create_test_server().await;
        assert!(server.sipflow_config.load().as_ref().is_none());

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rustpbx.toml");
        let mut file = std::fs::File::create(&path).expect("create config file");
        let toml = r#"
[proxy]
addr = "0.0.0.0"

[sipflow]
type = "local"
root = "./config/sipflow"

[sipflow.upload]
type = "http"
url = "https://archive.example.com/upload"
signaling = true
media = false
"#;
        file.write_all(toml.as_bytes()).expect("write config");
        drop(file);

        server
            .reload_sipflow(path.to_str().unwrap())
            .await
            .expect("reload should succeed");

        let cfg = server.sipflow_config.load();
        let upload = match cfg.as_ref() {
            Some(crate::config::SipFlowConfig::Local { upload, .. }) => upload.clone(),
            other => panic!("expected local sipflow config, got {other:?}"),
        };
        let Some(crate::config::SipFlowUploadConfig::Http { url, signaling, .. }) = upload else {
            panic!("expected http upload config after reload");
        };
        assert_eq!(url, "https://archive.example.com/upload");
        assert_eq!(signaling, Some(true));
    }
}
