use anyhow::{Result, anyhow};
use rsipstack::dialog::DialogId;
use rsipstack::dialog::authenticate::Credential;
use rsipstack::dialog::dialog::{Dialog, DialogState, DialogStateSender};
use rsipstack::dialog::dialog_layer::DialogLayer;
use rsipstack::dialog::invitation::InviteOption;
use rsipstack::dialog::registration::Registration;
use rsipstack::sip::prelude::HeadersExt;
use rsipstack::sip::{Param, transport::Transport};
use rsipstack::transaction::{EndpointBuilder, TransactionReceiver};
use rsipstack::transport::{SipAddr, TransportLayer, SipConnection, tcp::TcpConnection, udp::UdpConnection, websocket::WebSocketConnection};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::select;
use tokio::sync::{Mutex, mpsc::unbounded_channel};
use tokio_util::sync::CancellationToken;
use tracing::debug;

// Extension trait for converting rsipstack::Error to anyhow::Error
trait RsipErrorExt {
    fn into_anyhow(self) -> anyhow::Error;
}

impl RsipErrorExt for rsipstack::Error {
    fn into_anyhow(self) -> anyhow::Error {
        anyhow!("rsipstack error: {:?}", self)
    }
}

/// Simplified test UA configuration
#[derive(Debug, Clone)]
pub struct TestUaConfig {
    pub username: String,
    pub password: String,
    pub realm: String,
    pub local_port: u16,
    pub proxy_addr: SocketAddr,
    /// When true, the UA generates a real WebRTC (DTLS-SRTP) offer/answer via a
    /// rustrtc PeerConnection instead of the fake SDP strings used elsewhere.
    pub webrtc: bool,
}

/// SIP signaling transport the UA uses toward the proxy. `Udp` binds
/// `local_port` as usual; `Tcp`/`Ws` dial the proxy as a stream client (the
/// OS assigns the local port — it is written back into `config.local_port`
/// once the connection is up so the Contact/Via reflect reality).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UaTransport {
    #[default]
    Udp,
    Tcp,
    Ws,
}

impl UaTransport {
    /// `;transport=` URI param for this transport (empty for UDP — the
    /// SIP default), so server-side routing resolves the right connection.
    fn uri_param(self) -> Option<Param> {
        match self {
            UaTransport::Udp => None,
            UaTransport::Tcp => Some(Param::Transport(Transport::Tcp)),
            UaTransport::Ws => Some(Param::Transport(Transport::Ws)),
        }
    }

    fn target(self, proxy_addr: SocketAddr) -> SipAddr {
        SipAddr {
            r#type: match self {
                UaTransport::Udp => Some(Transport::Udp),
                UaTransport::Tcp => Some(Transport::Tcp),
                UaTransport::Ws => Some(Transport::Ws),
            },
            addr: proxy_addr.into(),
        }
    }
}

/// Simplified TestUa structure with essential fields only
#[derive(Clone)]
pub struct TestUa {
    config: TestUaConfig,
    cancel_token: CancellationToken,
    dialog_layer: Option<Arc<DialogLayer>>,
    state_sender: Option<DialogStateSender>,
    /// Events collected by the background dialog-state pump (see `start`).
    pending_events: Arc<tokio::sync::Mutex<Vec<TestUaEvent>>>,
    /// Every in-dialog NOTIFY this UA ever received (dialog, sipfrag body,
    /// Subscription-State) — recorded at arrival, independent of who drains
    /// `pending_events`. The negative half of the REFER-notify contract: a
    /// subscription-less dialog must never receive one.
    notify_log: Arc<tokio::sync::Mutex<Vec<String>>>,
    contact_uri: Option<rsipstack::sip::Uri>,
    /// Store answer SDP per dialog for re-INVITE responses
    answer_sdps: Arc<Mutex<HashMap<DialogId, String>>>,
    /// Store received offer SDP per dialog from incoming INVITE
    received_offer_sdps: Arc<Mutex<HashMap<DialogId, String>>>,
    /// From-user of each incoming INVITE (caller-id assertions).
    incoming_from_users: Arc<Mutex<HashMap<DialogId, String>>>,
    /// All headers of each incoming initial INVITE — screen-pop `Call-Info` /
    /// `User-to-User` assertions on queue-dispatched legs.
    incoming_invite_headers: Arc<Mutex<HashMap<DialogId, Vec<(String, String)>>>>,
    /// Headers of every 1xx response seen on this UA's dialogs.
    provisional_headers: Arc<Mutex<Vec<(String, String)>>>,
    /// Headers of the 200 OK answering each outgoing INVITE.
    answer_headers: Arc<Mutex<HashMap<DialogId, Vec<(String, String)>>>>,
    /// Headers of the 200 OK that answered the REGISTER (e.g. the phone-auth
    /// token injector's `X-Agent-Token`, when wired). Wire-lint surface.
    register_response_headers: Arc<Mutex<Vec<(String, String)>>>,
    /// Headers of every in-dialog request this UA received (BYE / re-INVITE /
    /// REFER / NOTIFY / INFO / UPDATE), as `(method, name, value)`. Wire-lint
    /// surface for the mid-dialog outbound faces of the proxy.
    in_dialog_request_headers: Arc<Mutex<Vec<(String, String, String)>>>,
    /// Store negotiated answer SDP received by caller side after INVITE 200 OK
    negotiated_answer_sdps: Arc<Mutex<HashMap<DialogId, String>>>,
    /// Real rustrtc PeerConnection used when the UA runs with live media
    /// (`MediaMode::WebRtc` or `MediaMode::Srtp`).
    webrtc_pc: Option<Arc<rustrtc::PeerConnection>>,
    /// Which transport the PeerConnection uses (DTLS-SRTP vs SDES-SRTP).
    media_mode: MediaMode,
    /// SIP signaling transport toward the proxy (Udp default; Tcp/Ws dial
    /// the proxy as a stream client — see [`UaTransport`]).
    transport: UaTransport,
    /// Source IP the UDP socket binds (None = 127.0.0.1). Lets tests
    /// exercise source-IP-dependent paths (ACL rules, trunk-by-IP) using a
    /// second loopback address (127.0.0.2 — the whole 127/8 is loopback).
    udp_bind_ip: Option<std::net::IpAddr>,
    /// Inbound RTP collector (plaintext, post-SRTP-unprotect) for the
    /// PeerConnection. Attached via [`TestUa::attach_webrtc_rx_tap`].
    webrtc_rx: Option<Arc<WebRtcRxTap>>,
    /// Endpoint `User-Agent` override, applied before [`TestUa::start`] —
    /// e.g. a value the PBX's REFER-relay capability probe keys on.
    user_agent: Option<String>,
}

/// Media transport mode for a [`TestUa`] with a real rustrtc PeerConnection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaMode {
    /// No PeerConnection (fake SDP strings only).
    None,
    /// DTLS-SRTP over full ICE (browsers).
    WebRtc,
    /// SDES-SRTP over direct RTP (RFC 4568 `a=crypto`).
    Srtp,
}

/// One inbound RTP packet observed on a WebRTC PeerConnection after SRTP
/// unprotect — i.e. exactly what the remote peer's plaintext payload was.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ObservedRtp {
    pub payload_type: u8,
    pub marker: bool,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: Vec<u8>,
}

/// [`rustrtc::RtpObserver`] implementation that records inbound (decrypted)
/// RTP packets so tests can assert on media content delivered over DTLS-SRTP.
#[allow(dead_code)]
pub struct WebRtcRxTap {
    packets: std::sync::Mutex<Vec<ObservedRtp>>,
    egress_packets: std::sync::atomic::AtomicU64,
    capacity: usize,
}

#[allow(dead_code)]
impl WebRtcRxTap {
    pub fn new(capacity: usize) -> Self {
        Self {
            packets: std::sync::Mutex::new(Vec::new()),
            egress_packets: std::sync::atomic::AtomicU64::new(0),
            capacity,
        }
    }

    pub fn snapshot(&self) -> Vec<ObservedRtp> {
        self.packets.lock().unwrap().clone()
    }

    pub fn len(&self) -> usize {
        self.packets.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Count of outbound RTP packets observed before SRTP protect.
    pub fn egress_count(&self) -> u64 {
        self.egress_packets
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl rustrtc::peer_connection::RtpObserver for WebRtcRxTap {
    fn on_ingress(&self, packet: &rustrtc::rtp::RtpPacket, _src_addr: SocketAddr) {
        let mut buf = self.packets.lock().unwrap();
        if buf.len() < self.capacity {
            buf.push(ObservedRtp {
                payload_type: packet.header.payload_type,
                marker: packet.header.marker,
                sequence_number: packet.header.sequence_number,
                timestamp: packet.header.timestamp,
                ssrc: packet.header.ssrc,
                payload: packet.payload.to_vec(),
            });
        }
    }

    fn on_egress(&self, _packet: &rustrtc::rtp::RtpPacket, _dst_addr: SocketAddr) {
        self.egress_packets
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[derive(Debug, Clone)]
#[allow(unused)]
pub enum TestUaEvent {
    Registered,
    RegistrationFailed(String),
    /// Incoming call with optional SDP from the INVITE request
    IncomingCall(DialogId, Option<String>),
    CallRinging(DialogId),
    EarlyMedia(DialogId),
    CallEstablished(DialogId),
    CallTerminated(DialogId),
    CallFailed(String),
    CallUpdated(DialogId, rsipstack::sip::Method, Option<String>),
    /// restend consult_state marker relayed on an in-dialog UPDATE
    /// (`User-to-User: consult-state=<phase>`)
    ConsultStateUpdated(DialogId, String),
    /// In-dialog UPDATE naming the connected party
    /// (`P-Asserted-Identity` value)
    ConnectedParty(DialogId, String),
    /// Refer received with target URI
    Referred(DialogId, String),
    /// REFER progress: dialog, sipfrag body, Subscription-State.
    ReferNotify(DialogId, String, String),
    /// SIP INFO with DTMF (application/dtmf-relay) received on this dialog
    DtmfInfo(DialogId, String),
    /// SIP INFO (non-DTMF) received: (dialog_id, content_type, body)
    InfoReceived(DialogId, String, Vec<u8>),
}

impl TestUa {
    pub fn new(config: TestUaConfig) -> Self {
        Self::new_with_transport(config, UaTransport::Udp)
    }

    /// A UA that signals over TCP or WS (WebSocket) toward the proxy —
    /// used by the rolling container-mode suite to cover every public
    /// SIP transport across a handover.
    pub fn new_with_transport(config: TestUaConfig, transport: UaTransport) -> Self {
        Self::new_inner(config, None, MediaMode::None, transport)
    }

    /// A UDP UA bound to a specific source IP (e.g. 127.0.0.2) so tests can
    /// exercise source-IP-dependent server paths — ACL allow/deny rules,
    /// trunk-by-IP resolution, per-source bans. The whole 127/8 range is
    /// loopback on Linux, so distinct addresses need no extra setup.
    pub fn new_udp_bound_to(config: TestUaConfig, bind_ip: std::net::IpAddr) -> Self {
        let mut ua = Self::new_inner(config, None, MediaMode::None, UaTransport::Udp);
        ua.udp_bind_ip = Some(bind_ip);
        ua
    }

    fn with_udp_bind_ip(mut self, bind_ip: std::net::IpAddr) -> Self {
        self.udp_bind_ip = Some(bind_ip);
        self
    }

    /// Create a WebRTC UA whose PeerConnection advertises only `audio_caps`
    /// in its offer (e.g. PCMU-only to exercise the same-codec fastpath, or
    /// Opus-only to force transcoding toward a PCMU callee).
    pub fn new_webrtc_with_caps(
        config: TestUaConfig,
        audio_caps: Vec<rustrtc::config::AudioCapability>,
    ) -> Self {
        Self::new_inner(config, Some(audio_caps), MediaMode::WebRtc, UaTransport::Udp)
    }

    /// Create an SDES-SRTP UA (RFC 4568): the PeerConnection offers/answers
    /// `RTP/SAVP` + `a=crypto` and the SDP carries no ICE/DTLS attributes.
    /// Loopback only: the c-line is pinned to 127.0.0.1.
    pub fn new_srtp_with_caps(
        mut config: TestUaConfig,
        audio_caps: Vec<rustrtc::config::AudioCapability>,
    ) -> Self {
        config.webrtc = false; // no DTLS offer; SDES offers `RTP/SAVP` + a=crypto
        Self::new_inner(config, Some(audio_caps), MediaMode::Srtp, UaTransport::Udp)
    }

    fn new_inner(
        config: TestUaConfig,
        webrtc_audio_caps: Option<Vec<rustrtc::config::AudioCapability>>,
        media_mode: MediaMode,
        transport: UaTransport,
    ) -> Self {
        let udp_bind_ip = None;

        let webrtc_pc = if media_mode != MediaMode::None {
            let mut rtc_config = match media_mode {
                MediaMode::WebRtc => rustpbx::media::TransportMode::WebRtc,
                MediaMode::Srtp => rustpbx::media::TransportMode::Srtp,
                MediaMode::None => rustpbx::media::TransportMode::Rtp,
            }
            .rtc_configuration(false);
            if media_mode == MediaMode::Srtp {
                // SDES direct mode: pin the advertised c-line/bind address so
                // loopback e2e media can flow without ICE.
                rtc_config.external_ips = vec!["127.0.0.1".parse().unwrap()];
                rtc_config.bind_ips = vec!["127.0.0.1".parse().unwrap()];
            }
            if let Some(caps) = webrtc_audio_caps {
                let mut media_caps = rustrtc::MediaCapabilities::default();
                media_caps.audio = caps;
                rtc_config.media_capabilities = Some(media_caps);
            }
            let pc = rustrtc::PeerConnection::new(rtc_config);
            // Add an audio transceiver so create_offer produces an m=audio line.
            pc.add_transceiver(
                rustrtc::MediaKind::Audio,
                rustrtc::TransceiverDirection::SendRecv,
            );
            Some(Arc::new(pc))
        } else {
            None
        };
        let webrtc_rx = webrtc_pc.as_ref().map(|_| Arc::new(WebRtcRxTap::new(4096)));
        Self {
            config,
            cancel_token: CancellationToken::new(),
            dialog_layer: None,
            state_sender: None,
            pending_events: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            notify_log: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            contact_uri: None,
            answer_sdps: Arc::new(Mutex::new(HashMap::new())),
            received_offer_sdps: Arc::new(Mutex::new(HashMap::new())),
            incoming_from_users: Arc::new(Mutex::new(HashMap::new())),
            incoming_invite_headers: Arc::new(Mutex::new(HashMap::new())),
            provisional_headers: Arc::new(Mutex::new(Vec::new())),
            answer_headers: Arc::new(Mutex::new(HashMap::new())),
            register_response_headers: Arc::new(Mutex::new(Vec::new())),
            in_dialog_request_headers: Arc::new(Mutex::new(Vec::new())),
            negotiated_answer_sdps: Arc::new(Mutex::new(HashMap::new())),
            user_agent: None,
            webrtc_pc,
            media_mode,
            transport,
            udp_bind_ip,
            webrtc_rx,
        }
    }

    /// Return the local SIP port this UA is bound to.
    pub fn local_port(&self) -> u16 {
        self.config.local_port
    }

    /// Start the UA with simplified initialization
    pub async fn start(&mut self) -> Result<()> {
        let transport_layer = TransportLayer::new(self.cancel_token.clone());
        let local_addr = format!("127.0.0.1:{}", self.config.local_port).parse::<SocketAddr>()?;

        // Setup transport. Udp binds `local_port`; Tcp/Ws dial the proxy as
        // a stream client (the OS assigns the local port, written back into
        // `config.local_port` so Contact/Via reflect reality).
        let connection: SipConnection = match self.transport {
            UaTransport::Udp => {
                let bind = SocketAddr::new(
                    self.udp_bind_ip.unwrap_or(local_addr.ip()),
                    self.config.local_port,
                );
                UdpConnection::create_connection(
                    bind,
                    None,
                    Some(self.cancel_token.clone()),
                )
                .await
                .map_err(|e| e.into_anyhow())?
                .into()
            }
            UaTransport::Tcp => TcpConnection::connect(
                &self.transport.target(self.config.proxy_addr),
                Some(self.cancel_token.clone()),
            )
            .await
            .map_err(|e| e.into_anyhow())?
            .into(),
            UaTransport::Ws => WebSocketConnection::connect_with_path(
                &self.transport.target(self.config.proxy_addr),
                Some("/ws"),
                Some(self.cancel_token.clone()),
            )
            .await
            .map_err(|e| e.into_anyhow())?
            .into(),
        };
        let local_sip_addr = connection.get_addr().clone();
        if self.transport != UaTransport::Udp {
            self.config.local_port = local_sip_addr.addr.port.map(|p| p.value()).unwrap_or(0);
        }
        // UDP: `create_connection` already pumps its socket and the layer's
        // UDP lookup falls back to `listens` — register as a listener.
        // Tcp/Ws: client streams must be SERVED (a read loop feeds the
        // responses) and cached by remote addr so request routing finds
        // them — `add_connection` does both. `add_transport` (listens) would
        // leave the socket unread and pollute the listen-address semantics
        // (Via/Contact "where we receive" would claim the ephemeral port).
        match self.transport {
            UaTransport::Udp => transport_layer.add_transport(connection),
            _ => transport_layer.add_connection(connection),
        }

        let mut endpoint_builder = EndpointBuilder::new();
        endpoint_builder
            .with_cancel_token(self.cancel_token.clone())
            .with_transport_layer(transport_layer);
        if let Some(user_agent) = &self.user_agent {
            endpoint_builder.with_user_agent(user_agent);
        }
        let endpoint = endpoint_builder.build();

        let incoming = endpoint.incoming_transactions()?;
        let dialog_layer = Arc::new(DialogLayer::new(endpoint.inner.clone()));
        let (state_sender, mut state_receiver) = dialog_layer.new_dialog_state_channel();
        self.dialog_layer = Some(dialog_layer);
        self.state_sender = Some(state_sender.clone());

        // Background dialog-state pump. It consumes states continuously so
        // that:
        // - server-initiated re-INVITEs are answered right away (an unanswered
        //   re-INVITE wedges the remote session's command loop — e.g. a
        //   merge-restore Hold — stalling every later request, BYE included);
        // - every other state is buffered for `process_dialog_events`, which
        //   the tests poll at phase boundaries.
        let pump_ua = self.clone();
        rustpbx::utils::spawn(async move {
            loop {
                let state = select! {
                    _ = pump_ua.cancel_token.cancelled() => break,
                    state = state_receiver.recv() => match state {
                        Some(state) => state,
                        None => break,
                    }
                };
                let mut events = Vec::new();
                pump_ua.collect_dialog_event(state, &mut events).await;
                if !events.is_empty() {
                    pump_ua.pending_events.lock().await.extend(events);
                }
            }
        });

        // Create Contact URI (actual local addr — the OS-assigned port for
        // Tcp/Ws clients) carrying the transport param so the proxy routes
        // in-dialog requests back over the same stream connection.
        self.contact_uri = Some(rsipstack::sip::Uri {
            scheme: Some(rsipstack::sip::Scheme::Sip),
            auth: Some(rsipstack::sip::Auth {
                user: self.config.username.clone(),
                password: None,
            }),
            host_with_port: local_sip_addr.addr,
            params: self.transport.uri_param().into_iter().collect(),
            headers: vec![],
        });

        // Start endpoint service
        let cancel_token = self.cancel_token.clone();
        rustpbx::utils::spawn(async move {
            select! {
                _ = endpoint.serve() => {},
                _ = cancel_token.cancelled() => {}
            }
        });

        // Process incoming transactions
        if let Some(dialog_layer) = &self.dialog_layer {
            let dialog_layer_clone = dialog_layer.clone();
            let state_sender_clone = state_sender.clone();
            let contact_clone = self.contact_uri.clone().unwrap();
            let cancel_token = self.cancel_token.clone();
            let received_sdps_clone = self.received_offer_sdps.clone();
            let incoming_from_clone = self.incoming_from_users.clone();
            let incoming_headers_clone = self.incoming_invite_headers.clone();

            rustpbx::utils::spawn(async move {
                Self::process_incoming_request(
                    dialog_layer_clone,
                    incoming,
                    state_sender_clone,
                    contact_clone,
                    cancel_token,
                    received_sdps_clone,
                    incoming_from_clone,
                    incoming_headers_clone,
                )
                .await
                .ok();
            });
        }

        Ok(())
    }

    /// Register with the proxy server
    pub async fn register(&self) -> Result<()> {
        tokio::time::timeout(std::time::Duration::from_secs(10), self.register_inner())
            .await
            .map_err(|_| anyhow!("register timed out after 10s"))?
    }

    async fn register_inner(&self) -> Result<()> {
        let dialog_layer = self
            .dialog_layer
            .as_ref()
            .ok_or_else(|| anyhow!("TestUa not started"))?;

        let credential = Credential {
            username: self.config.username.clone(),
            auth_username: None,
            password: self.config.password.clone(),
            realm: Some(self.config.realm.clone()),
        };

        let sip_server = rsipstack::sip::Uri {
            scheme: Some(rsipstack::sip::Scheme::Sip),
            auth: None,
            host_with_port: self.config.proxy_addr.into(),
            params: self.transport.uri_param().into_iter().collect(),
            headers: vec![],
        };

        let mut registration = Registration::new(dialog_layer.endpoint.clone(), Some(credential));
        let resp = registration
            .register(sip_server, None)
            .await
            .map_err(|e| e.into_anyhow())?;

        if resp.status_code == rsipstack::sip::StatusCode::OK {
            *self.register_response_headers.lock().await = resp
                .headers
                .iter()
                .map(|h| (h.name().to_string(), h.value().to_string()))
                .collect();
            debug!("Registration successful for {}", self.config.username);
            Ok(())
        } else {
            Err(anyhow!("Registration failed: {}", resp.status_code))
        }
    }

    /// Make a call with optional SDP
    pub async fn make_call(&self, callee: &str, sdp_offer: Option<String>) -> Result<DialogId> {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.make_call_with_sdp(callee, sdp_offer),
        )
        .await
        .map_err(|_| anyhow!("make_call timed out after 30s for callee '{}'", callee))?
    }

    /// Make a call with optional SDP (internal implementation)
    pub async fn make_call_with_sdp(
        &self,
        callee: &str,
        sdp_offer: Option<String>,
    ) -> Result<DialogId> {
        let callee_uri = format!(
            "sip:{}@{}:{}{}",
            callee,
            self.config.proxy_addr.ip(),
            self.config.proxy_addr.port(),
            self.transport
                .uri_param()
                .map(|p| format!("{p}"))
                .unwrap_or_default()
        )
        .try_into()
        .map_err(|e| anyhow!("Invalid callee URI: {:?}", e))?;
        self.make_call_uri_inner(callee_uri, sdp_offer, None, Vec::new())
            .await
    }

    /// Dial an arbitrary callee URI — e.g. a canonical cluster address
    /// (`sip:user@realm`) instead of this UA's proxy socket. Cluster fork
    /// tests need this to exercise the home-hop vs canonical-realm
    /// distinction.
    pub async fn make_call_to_uri(
        &self,
        callee_uri: &str,
        sdp_offer: Option<String>,
    ) -> Result<DialogId> {
        let callee_uri: rsipstack::sip::Uri = callee_uri
            .parse()
            .map_err(|e| anyhow!("Invalid callee URI '{callee_uri}': {e}"))?;
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.make_call_uri_inner(callee_uri.clone(), sdp_offer, None, Vec::new()),
        )
        .await
        .map_err(|_| anyhow!("make_call_to_uri timed out after 30s for callee '{callee_uri}'"))?
    }

    /// Make a call whose initial INVITE carries extra application headers
    /// (surfaced in `call_created.sip_headers`).
    pub async fn make_call_with_headers(
        &self,
        callee: &str,
        sdp_offer: Option<String>,
        extra_headers: Vec<(String, String)>,
    ) -> Result<DialogId> {
        let callee_uri = format!(
            "sip:{}@{}:{}{}",
            callee,
            self.config.proxy_addr.ip(),
            self.config.proxy_addr.port(),
            self.transport
                .uri_param()
                .map(|p| format!("{p}"))
                .unwrap_or_default()
        )
        .try_into()
        .map_err(|e| anyhow!("Invalid callee URI: {:?}", e))?;
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.make_call_uri_inner(callee_uri, sdp_offer, None, extra_headers),
        )
        .await
        .map_err(|_| anyhow!("make_call_with_headers timed out after 30s for callee '{}'", callee))?
    }

    /// Make a call whose PC-generated SDP offer advertises `fake_ip` in the
    /// `c=` line instead of the real address (NAT simulation: the advertised
    /// address is unreachable, so the remote can only reach us via
    /// symmetric-RTP latching). The PeerConnection still sends from its real
    /// socket.
    pub async fn make_call_spoofed_cline(
        &self,
        callee: &str,
        fake_ip: &str,
    ) -> Result<DialogId> {
        let callee_uri = format!(
            "sip:{}@{}:{}{}",
            callee,
            self.config.proxy_addr.ip(),
            self.config.proxy_addr.port(),
            self.transport
                .uri_param()
                .map(|p| format!("{p}"))
                .unwrap_or_default()
        )
        .try_into()
        .map_err(|e| anyhow!("Invalid callee URI: {:?}", e))?;
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.make_call_uri_inner(callee_uri, None, Some(fake_ip.to_string()), Vec::new()),
        )
        .await
        .map_err(|_| anyhow!("make_call_spoofed_cline timed out after 30s for callee '{callee}'"))?
    }

    async fn make_call_uri_inner(
        &self,
        callee_uri: rsipstack::sip::Uri,
        sdp_offer: Option<String>,
        spoof_cline_ip: Option<String>,
        extra_headers: Vec<(String, String)>,
    ) -> Result<DialogId> {
        let dialog_layer = self
            .dialog_layer
            .as_ref()
            .ok_or_else(|| anyhow!("TestUa not started"))?;

        let contact = self
            .contact_uri
            .as_ref()
            .ok_or_else(|| anyhow!("Contact URI not available"))?;

        let credential = Credential {
            username: self.config.username.clone(),
            auth_username: None,
            password: self.config.password.clone(),
            realm: Some(self.config.realm.clone()),
        };

        // The Route header must carry the transport param for Tcp/Ws UAs:
        // strict-route target resolution reads it into the SipAddr, and a
        // transport-less Route would miss the cached stream connection
        // (keyed `(Tcp, addr)`) and fail out before the INVITE is ever
        // sent. UDP UAs keep the bare form (falls back to the listener).
        let proxy_uri: rsipstack::sip::Uri = format!(
            "sip:{}:{};lr{}",
            self.config.proxy_addr.ip(),
            self.config.proxy_addr.port(),
            self.transport
                .uri_param()
                .map(|p| p.to_string())
                .unwrap_or_default()
        )
        .try_into()
        .map_err(|e| anyhow!("Invalid proxy URI: {:?}", e))?;
        let route_header =
            rsipstack::sip::Header::from(rsipstack::sip::typed::Route::from(proxy_uri));
        let mut invite_headers = vec![route_header];
        for (name, value) in extra_headers {
            invite_headers.push(rsipstack::sip::Header::Other(name.into(), value.into()));
        }

        let (content_type, offer) = if let Some(sdp) = sdp_offer {
            (Some("application/sdp".to_string()), Some(sdp.into_bytes()))
        } else if let Some(pc) = self.webrtc_pc.as_ref() {
            // Real SDP offer from the UA's PeerConnection (DTLS-SRTP or SDES).
            let _ = pc
                .create_offer()
                .await
                .map_err(|e| anyhow!("create_offer failed: {}", e))?;
            if self.media_mode == MediaMode::WebRtc {
                pc.wait_for_gathering_complete().await;
            }
            let mut offer = pc
                .create_offer()
                .await
                .map_err(|e| anyhow!("create_offer (gathered) failed: {}", e))?;
            offer.sdp_type = rustrtc::SdpType::Offer;
            // Set the local description so the PC enters have-local-offer and
            // can later apply the remote answer (ICE + DTLS role negotiation).
            if let Some(ref ip) = spoof_cline_ip {
                // NAT simulation: advertise the unreachable address but keep
                // the PC's local description in sync (as a parsed SDP) so the
                // remote answer can still be applied.
                let spoofed = offer.to_sdp_string().replace("IN IP4 127.0.0.1", &format!("IN IP4 {ip}"));
                let desc = rustrtc::SessionDescription::parse(rustrtc::SdpType::Offer, &spoofed)
                    .map_err(|e| anyhow!("parse spoofed offer failed: {}", e))?;
                pc.set_local_description(desc)
                    .map_err(|e| anyhow!("set_local_description(spoofed offer) failed: {}", e))?;
                (
                    Some("application/sdp".to_string()),
                    Some(spoofed.into_bytes()),
                )
            } else {
                pc.set_local_description(offer.clone())
                    .map_err(|e| anyhow!("set_local_description(offer) failed: {}", e))?;
                (
                    Some("application/sdp".to_string()),
                    Some(offer.to_sdp_string().into_bytes()),
                )
            }
        } else {
            (None, None)
        };

        let invite_option = InviteOption {
            callee: callee_uri,
            caller: contact.clone(),
            content_type,
            offer,
            contact: contact.clone(),
            credential: Some(credential),
            headers: Some(invite_headers),
            ..Default::default()
        };

        let state_sender = self.state_sender.clone().unwrap_or_else(|| {
            let (sender, _) = unbounded_channel();
            sender
        });
        let (dialog, resp) = dialog_layer
            .do_invite(invite_option, state_sender)
            .await
            .map_err(|e| e.into_anyhow())?;
        let resp = resp.ok_or_else(|| anyhow!("No response"))?;

        if resp.status_code == rsipstack::sip::StatusCode::OK {
            if !resp.body().is_empty() {
                let answer_sdp = String::from_utf8_lossy(resp.body()).to_string();
                // Apply the remote answer to the WebRTC PeerConnection.
                if let Some(pc) = self.webrtc_pc.as_ref() {
                    let desc =
                        rustrtc::SessionDescription::parse(rustrtc::SdpType::Answer, &answer_sdp)
                            .map_err(|e| anyhow!("parse answer SDP failed: {}", e))?;
                    pc.set_remote_description(desc)
                        .await
                        .map_err(|e| anyhow!("set_remote_description(answer) failed: {}", e))?;
                }
                let mut sdps = self.negotiated_answer_sdps.lock().await;
                sdps.insert(dialog.id(), answer_sdp);
            }
            self.answer_headers.lock().await.insert(
                dialog.id(),
                resp.headers
                    .iter()
                    .map(|h| (h.name().to_string(), h.value().to_string()))
                    .collect(),
            );
            Ok(dialog.id())
        } else {
            Err(anyhow!("Call failed: {}", resp.status_code))
        }
    }

    /// Values of header `name` (case-insensitive) on the 200 OK that answered
    /// the outgoing INVITE of `dialog_id`.
    pub async fn answer_header_values(&self, dialog_id: &DialogId, name: &str) -> Vec<String> {
        self.answer_headers
            .lock()
            .await
            .get(dialog_id)
            .into_iter()
            .flatten()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
            .collect()
    }

    /// All headers of the 200 OK that answered the REGISTER (wire-lint
    /// surface; see docs/x-header-inventory.md).
    pub async fn register_response_headers(&self) -> Vec<(String, String)> {
        self.register_response_headers.lock().await.clone()
    }

    /// All `(name, value)` headers of every in-dialog request with `method`
    /// this UA received (case-insensitive method match) — the wire-lint
    /// surface for the proxy's mid-dialog outbound faces (BYE / re-INVITE /
    /// REFER / NOTIFY / INFO / UPDATE).
    pub async fn in_dialog_request_all_headers(&self, method: &str) -> Vec<(String, String)> {
        self.in_dialog_request_headers
            .lock()
            .await
            .iter()
            .filter(|(m, _, _)| m.eq_ignore_ascii_case(method))
            .map(|(_, name, value)| (name.clone(), value.clone()))
            .collect()
    }

    /// Record every header of an in-dialog `request` (wire-lint surface).
    async fn record_in_dialog_request(&self, request: &rsipstack::sip::Request) {
        self.in_dialog_request_headers.lock().await.extend(
            request
                .headers
                .iter()
                .map(|h| (request.method.to_string(), h.name().to_string(), h.value().to_string())),
        );
    }

    /// Methods of every in-dialog request received so far, in arrival order
    /// (diagnostics for the wire-lint suite).
    pub async fn captured_in_dialog_methods(&self) -> Vec<String> {
        self.in_dialog_request_headers
            .lock()
            .await
            .iter()
            .map(|(method, _, _)| method.clone())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect()
    }

    /// All headers of the incoming initial INVITE for `dialog_id`
    /// (wire-lint surface).
    pub async fn incoming_invite_all_headers(
        &self,
        dialog_id: &DialogId,
    ) -> Vec<(String, String)> {
        self.incoming_invite_headers
            .lock()
            .await
            .get(dialog_id)
            .cloned()
            .unwrap_or_default()
    }

    /// All 1xx response headers seen on this UA's dialogs (wire-lint surface).
    pub async fn provisional_all_headers(&self) -> Vec<(String, String)> {
        self.provisional_headers.lock().await.clone()
    }

    /// All headers of the 200 OK that answered the outgoing INVITE of
    /// `dialog_id` (wire-lint surface).
    pub async fn answer_all_headers(&self, dialog_id: &DialogId) -> Vec<(String, String)> {
        self.answer_headers
            .lock()
            .await
            .get(dialog_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Get negotiated answer SDP for a successfully established outgoing INVITE.
    pub async fn get_negotiated_answer_sdp(&self, dialog_id: &DialogId) -> Option<String> {
        let sdps = self.negotiated_answer_sdps.lock().await;
        sdps.get(dialog_id).cloned()
    }

    /// Access the real WebRTC PeerConnection (when this is a webrtc UA).
    #[allow(dead_code)]
    pub fn webrtc_pc(&self) -> Option<Arc<rustrtc::PeerConnection>> {
        self.webrtc_pc.clone()
    }

    /// Wait until the media path is ready: ICE + DTLS connected for WebRtc
    /// UAs, or the direct RTP/SRTP transport armed for Srtp (SDES) UAs.
    /// Fails after `timeout`.
    #[allow(dead_code)]
    pub async fn wait_webrtc_connected(&self, timeout: std::time::Duration) -> Result<()> {
        let pc = self
            .webrtc_pc
            .as_ref()
            .ok_or_else(|| anyhow!("not a webrtc UA"))?;
        if self.media_mode == MediaMode::Srtp {
            tokio::time::timeout(timeout, pc.wait_for_rtp_transport_ready(timeout))
                .await
                .map_err(|_| anyhow!("sdes RTP transport not ready within {:?}", timeout))?
                .map_err(|e| anyhow!("sdes connection failed: {:?}", e))
        } else {
            tokio::time::timeout(timeout, pc.wait_for_connected())
                .await
                .map_err(|_| anyhow!("webrtc ICE/DTLS not connected within {:?}", timeout))?
                .map_err(|e| anyhow!("webrtc connection failed: {:?}", e))
        }
    }

    /// The UA's media transport mode.
    #[allow(dead_code)]
    pub fn media_mode(&self) -> MediaMode {
        self.media_mode
    }

    /// Attach the inbound RTP tap to the PeerConnection. Must be called after
    /// the RTP transport exists (ICE pair selected); waits for it internally.
    /// The tap observes plaintext packets AFTER SRTP unprotect.
    #[allow(dead_code)]
    pub async fn attach_webrtc_rx_tap(&self) -> Result<()> {
        let pc = self
            .webrtc_pc
            .as_ref()
            .ok_or_else(|| anyhow!("not a webrtc UA"))?;
        let tap = self
            .webrtc_rx
            .clone()
            .ok_or_else(|| anyhow!("webrtc rx tap missing"))?;
        pc.wait_for_rtp_transport_ready(std::time::Duration::from_secs(10))
            .await
            .map_err(|e| anyhow!("webrtc RTP transport not ready: {:?}", e))?;
        pc.add_observer(tap);
        Ok(())
    }

    /// Snapshot of inbound (SRTP-decrypted) RTP packets observed so far.
    #[allow(dead_code)]
    pub fn webrtc_rx_packets(&self) -> Vec<ObservedRtp> {
        self.webrtc_rx
            .as_ref()
            .map(|tap| tap.snapshot())
            .unwrap_or_default()
    }

    /// Cumulative count of inbound RTP packets accepted (SRTP-authenticated)
    /// by the PeerConnection transport, regardless of the tap.
    #[allow(dead_code)]
    pub fn webrtc_received_rtp_packets(&self) -> u64 {
        self.webrtc_pc
            .as_ref()
            .map(|pc| pc.received_rtp_packets())
            .unwrap_or(0)
    }

    /// Count of outbound RTP packets observed before SRTP protect.
    #[allow(dead_code)]
    pub fn webrtc_egress_packet_count(&self) -> u64 {
        self.webrtc_rx
            .as_ref()
            .map(|tap| tap.egress_count())
            .unwrap_or(0)
    }

    /// Sender SSRC of this UA's audio transceiver (as announced in SDP when
    /// a track exists), or a deterministic fallback for raw injection.
    #[allow(dead_code)]
    pub fn webrtc_sender_ssrc(&self) -> u32 {
        self.webrtc_pc
            .as_ref()
            .and_then(|pc| {
                pc.get_transceivers()
                    .into_iter()
                    .find(|t| t.kind() == rustrtc::MediaKind::Audio)
                    .and_then(|t| t.sender_ssrc())
            })
            .unwrap_or(0x5A5A5A5A)
    }

    /// Send a plaintext RTP packet on the WebRTC leg; rustrtc SRTP-protects
    /// it before it hits the wire.
    ///
    /// In SDES mode the SRTP session is armed asynchronously after the SDP
    /// answer is applied (rustrtc 0.4.x `wait_for_rtp_transport_ready` only
    /// waits for the transport to EXIST), so an immediate send can race the
    /// `start_srtp` arm. Retry briefly on that specific not-ready error.
    #[allow(dead_code)]
    pub async fn send_webrtc_rtp(
        &self,
        payload_type: u8,
        sequence_number: u16,
        timestamp: u32,
        ssrc: u32,
        marker: bool,
        payload: Vec<u8>,
    ) -> Result<()> {
        let pc = self
            .webrtc_pc
            .as_ref()
            .ok_or_else(|| anyhow!("not a webrtc UA"))?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let mut header =
                rustrtc::rtp::RtpHeader::new(payload_type, sequence_number, timestamp, ssrc);
            header.marker = marker;
            let packet = rustrtc::rtp::RtpPacket::new(header, payload.clone());
            match pc.send_raw_rtp(packet).await {
                Ok(sent) => return Ok(sent),
                Err(e) => {
                    let transient = e.to_string().contains("session not ready");
                    if transient && tokio::time::Instant::now() < deadline {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        continue;
                    }
                    return Err(anyhow!("send_raw_rtp failed: {:?}", e));
                }
            }
        }
    }

    /// Set answer SDP for a dialog, used for re-INVITE responses.
    pub async fn set_answer_sdp(&self, dialog_id: &DialogId, sdp: &str) {
        let mut sdps = self.answer_sdps.lock().await;
        sdps.insert(dialog_id.clone(), sdp.to_string());
    }

    /// Answer an incoming call with optional SDP
    /// Send a 180 Ringing provisional response for an incoming call —
    /// simulates a real phone ringing before the agent answers. The session
    /// turns this into `call_ringing` / `queue_agent_offered` RWI events.
    pub async fn ring_call(&self, dialog_id: &DialogId) -> Result<()> {
        let dialog_layer = self
            .dialog_layer
            .as_ref()
            .ok_or_else(|| anyhow!("TestUa not started"))?;
        if let Some(dialog) = dialog_layer.get_dialog(dialog_id) {
            match dialog {
                Dialog::Invite(d) => {
                    d.ringing(None, None).map_err(|e| e.into_anyhow())?;
                    Ok(())
                }
                _ => Err(anyhow!("Invalid dialog type for ringing")),
            }
        } else {
            Err(anyhow!("Dialog not found: {}", dialog_id))
        }
    }

    /// Answer an incoming call with a 200 OK (optionally carrying an SDP answer).
    pub async fn answer_call(
        &self,
        dialog_id: &DialogId,
        sdp_answer: Option<String>,
    ) -> Result<()> {
        self.answer_call_with_headers(dialog_id, sdp_answer, Vec::new())
            .await
    }

    /// Answer with a 200 OK carrying extra headers (e.g. `X-` metadata).
    pub async fn answer_call_with_headers(
        &self,
        dialog_id: &DialogId,
        sdp_answer: Option<String>,
        extra_headers: Vec<(String, String)>,
    ) -> Result<()> {
        let dialog_layer = self
            .dialog_layer
            .as_ref()
            .ok_or_else(|| anyhow!("TestUa not started"))?;

        // If this is a media UA and no explicit answer was supplied, derive
        // one from the received offer via the PeerConnection (real DTLS-SRTP
        // or SDES-SRTP depending on the UA's mode).
        let sdp_answer = match sdp_answer {
            Some(s) => Some(s),
            None if self.webrtc_pc.is_some() => {
                let offer = self
                    .received_offer_sdps
                    .lock()
                    .await
                    .get(dialog_id)
                    .cloned()
                    .ok_or_else(|| anyhow!("No received offer for WebRTC answer"))?;
                let pc = self.webrtc_pc.as_ref().expect("webrtc pc");
                let desc = rustrtc::SessionDescription::parse(rustrtc::SdpType::Offer, &offer)
                    .map_err(|e| anyhow!("parse offer failed: {}", e))?;
                pc.set_remote_description(desc)
                    .await
                    .map_err(|e| anyhow!("set_remote_description failed: {}", e))?;
                let _ = pc
                    .create_answer()
                    .await
                    .map_err(|e| anyhow!("create_answer failed: {}", e))?;
                if self.media_mode == MediaMode::WebRtc {
                    pc.wait_for_gathering_complete().await;
                }
                let mut answer = pc
                    .create_answer()
                    .await
                    .map_err(|e| anyhow!("create_answer (gathered) failed: {}", e))?;
                answer.sdp_type = rustrtc::SdpType::Answer;
                pc.set_local_description(answer)
                    .map_err(|e| anyhow!("set_local_description failed: {}", e))?;
                pc.local_description().map(|d| d.to_sdp_string())
            }
            None => None,
        };

        if let Some(dialog) = dialog_layer.get_dialog(dialog_id) {
            match dialog {
                Dialog::Invite(d) => {
                    // Store answer SDP for potential re-INVITE responses
                    if let Some(ref sdp) = sdp_answer {
                        let mut sdps = self.answer_sdps.lock().await;
                        sdps.insert(dialog_id.clone(), sdp.clone());
                    }

                    let body = sdp_answer.map(|sdp| sdp.into_bytes());
                    let mut headers = if body.is_some() {
                        vec![rsipstack::sip::Header::ContentType(
                            "application/sdp".into(),
                        )]
                    } else {
                        vec![]
                    };
                    headers.extend(
                        extra_headers
                            .into_iter()
                            .map(|(name, value)| rsipstack::sip::Header::Other(name, value)),
                    );

                    d.accept(Some(headers), body).map_err(|e| e.into_anyhow())?;
                    Ok(())
                }
                _ => Err(anyhow!("Invalid dialog type for answering")),
            }
        } else {
            Err(anyhow!("Dialog not found: {}", dialog_id))
        }
    }

    pub async fn reject_call(&self, dialog_id: &DialogId) -> Result<()> {
        self.reject_call_with_reason(dialog_id, None, None).await
    }

    pub async fn reject_call_with_reason(
        &self,
        dialog_id: &DialogId,
        status_code: Option<u16>,
        reason: Option<String>,
    ) -> Result<()> {
        use rsipstack::sip::StatusCode;

        let dialog_layer = self
            .dialog_layer
            .as_ref()
            .ok_or_else(|| anyhow!("TestUa not started"))?;

        if let Some(dialog) = dialog_layer.get_dialog(dialog_id) {
            match dialog {
                Dialog::Invite(d) => {
                    let code = status_code.map(StatusCode::from);
                    d.reject(code, reason).map_err(|e| e.into_anyhow())?;
                    Ok(())
                }
                _ => Err(anyhow!("Invalid dialog type for rejecting")),
            }
        } else {
            Err(anyhow!("Dialog not found: {}", dialog_id))
        }
    }

    /// Send ringing response
    pub async fn send_ringing(
        &self,
        dialog_id: &DialogId,
        early_media_sdp: Option<String>,
    ) -> Result<()> {
        self.send_ringing_with_headers(dialog_id, early_media_sdp, Vec::new())
            .await
    }

    /// Send a ringing response carrying extra headers (e.g. `P-Early-Media`).
    pub async fn send_ringing_with_headers(
        &self,
        dialog_id: &DialogId,
        early_media_sdp: Option<String>,
        extra_headers: Vec<(String, String)>,
    ) -> Result<()> {
        let dialog_layer = self
            .dialog_layer
            .as_ref()
            .ok_or_else(|| anyhow!("TestUa not started"))?;

        if let Some(dialog) = dialog_layer.get_dialog(dialog_id) {
            match dialog {
                Dialog::Invite(d) => {
                    let contact = rsipstack::sip::typed::Contact {
                        display_name: None,
                        uri: self.contact_uri.clone().unwrap(),
                        params: vec![],
                    };

                    let mut headers = vec![contact.into()];
                    headers.extend(
                        extra_headers
                            .into_iter()
                            .map(|(name, value)| rsipstack::sip::Header::Other(name, value)),
                    );
                    let body = if let Some(sdp) = early_media_sdp {
                        headers.push(rsipstack::sip::Header::ContentType(
                            "application/sdp".into(),
                        ));
                        Some(sdp.into_bytes())
                    } else {
                        None
                    };

                    d.ringing(Some(headers), body)
                        .map_err(|e| e.into_anyhow())?;
                    Ok(())
                }
                _ => Err(anyhow!("Invalid dialog type for sending ringing")),
            }
        } else {
            Err(anyhow!("Dialog not found: {}", dialog_id))
        }
    }

    /// Hang up a call
    pub async fn hangup(&self, dialog_id: &DialogId) -> Result<()> {
        let dialog_layer = self
            .dialog_layer
            .as_ref()
            .ok_or_else(|| anyhow!("TestUa not started"))?;

        if let Some(dialog) = dialog_layer.get_dialog(dialog_id) {
            dialog.hangup().await.map_err(|e| e.into_anyhow())?;
            Ok(())
        } else {
            Err(anyhow!("Dialog not found: {}", dialog_id))
        }
    }

    /// Cancel a call (alias for hangup - same mechanism in SIP)
    pub async fn cancel_call(&self, dialog_id: &DialogId) -> Result<()> {
        self.hangup(dialog_id).await
    }

    /// Send UPDATE request within a dialog and return the answer SDP if any
    pub async fn send_update(
        &self,
        dialog_id: &DialogId,
        sdp: Option<String>,
    ) -> Result<Option<String>> {
        self.send_mid_dialog_request(dialog_id, rsipstack::sip::Method::Update, sdp)
            .await
    }

    /// Send a header-only UPDATE (no SDP) — e.g. the restend consult_state
    /// marker (`User-to-User: consult-state=…`). Replies OK when the relay
    /// path handles it.
    pub async fn send_update_with_headers(
        &self,
        dialog_id: &DialogId,
        headers: Vec<rsipstack::sip::Header>,
    ) -> Result<()> {
        let dialog_layer = self
            .dialog_layer
            .as_ref()
            .ok_or_else(|| anyhow!("TestUa not started"))?;
        if let Some(mut dialog) = dialog_layer.get_dialog(dialog_id) {
            if let Dialog::Invite(d) = &mut dialog {
                d.update(Some(headers), None)
                    .await
                    .map_err(|e| e.into_anyhow())?;
                return Ok(());
            }
        }
        Err(anyhow!("dialog not found"))
    }

    /// Send re-INVITE request within a dialog and return the answer SDP if any
    pub async fn send_reinvite(
        &self,
        dialog_id: &DialogId,
        sdp: Option<String>,
    ) -> Result<Option<String>> {
        self.send_mid_dialog_request(dialog_id, rsipstack::sip::Method::Invite, sdp)
            .await
    }

    /// Send SIP REFER request on an established dialog.
    /// Returns the status code of the REFER response (typically 202 Accepted).
    /// Override the endpoint `User-Agent` (call before [`TestUa::start`]).
    pub fn set_user_agent(&mut self, user_agent: impl Into<String>) {
        self.user_agent = Some(user_agent.into());
    }

    /// Send the final NOTIFY of a REFER this UA accepted — the transferee's
    /// report on a relayed attended transfer. `sub_state` e.g.
    /// `"terminated;reason=noresource"`.
    pub async fn send_refer_notify(
        &self,
        dialog_id: &DialogId,
        status: u16,
        sub_state: &str,
    ) -> Result<()> {
        let dialog_layer = self
            .dialog_layer
            .as_ref()
            .ok_or_else(|| anyhow!("TestUa not started"))?;

        let Some(Dialog::Invite(invite)) = dialog_layer.get_dialog(dialog_id) else {
            return Err(anyhow!("Dialog not found or not an INVITE dialog: {}", dialog_id));
        };
        invite
            .notify_refer(rsipstack::sip::StatusCode::from(status), sub_state)
            .await
            .map_err(|e| e.into_anyhow())?;
        Ok(())
    }

    pub async fn send_refer(&self, dialog_id: &DialogId, refer_to: &str) -> Result<u16> {
        let dialog_layer = self
            .dialog_layer
            .as_ref()
            .ok_or_else(|| anyhow!("TestUa not started"))?;

        let refer_to_uri = rsipstack::sip::Uri::try_from(refer_to)
            .map_err(|e| anyhow!("Invalid Refer-To URI: {:?}", e))?;

        if let Some(dialog) = dialog_layer.get_dialog(dialog_id) {
            let resp = match dialog {
                Dialog::Invite(d) => d
                    .refer(refer_to_uri, None, None)
                    .await
                    .map_err(|e| e.into_anyhow())?,
                _ => return Err(anyhow!("Dialog does not support REFER request")),
            };
            Ok(resp.map(|r| r.status_code().code()).unwrap_or(408))
        } else {
            Err(anyhow!("Dialog not found: {}", dialog_id))
        }
    }

    /// Send SIP INFO with DTMF signal
    pub async fn send_dtmf_info(&self, dialog_id: &DialogId, digit: &str) -> Result<()> {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            self.send_dtmf_info_inner(dialog_id, digit),
        )
        .await
        .map_err(|_| anyhow!("send_dtmf_info timed out after 10s"))?
    }

    async fn send_dtmf_info_inner(&self, dialog_id: &DialogId, digit: &str) -> Result<()> {
        let dialog_layer = self
            .dialog_layer
            .as_ref()
            .ok_or_else(|| anyhow!("TestUa not started"))?;

        let body = format!("Signal={}\n", digit).into_bytes();
        let headers = vec![rsipstack::sip::Header::ContentType(
            "application/dtmf-relay".into(),
        )];

        if let Some(dialog) = dialog_layer.get_dialog(dialog_id) {
            match dialog {
                Dialog::Invite(d) => {
                    d.info(Some(headers), Some(body))
                        .await
                        .map_err(|e| e.into_anyhow())?;
                }
                _ => return Err(anyhow!("Dialog does not support INFO request")),
            }
        }
        Ok(())
    }

    /// Send a SIP INFO with an arbitrary content type and body.
    /// Returns instantly (fire-and-forget on the dialog).
    pub async fn send_info(
        &self,
        dialog_id: &DialogId,
        content_type: &str,
        body: Vec<u8>,
    ) -> Result<()> {
        let dialog_layer = self
            .dialog_layer
            .as_ref()
            .ok_or_else(|| anyhow!("TestUa not started"))?;

        let headers = vec![rsipstack::sip::Header::ContentType(
            rsipstack::sip::headers::ContentType::from(content_type),
        )];

        if let Some(dialog) = dialog_layer.get_dialog(dialog_id) {
            match dialog {
                Dialog::Invite(d) => {
                    d.info(Some(headers), Some(body))
                        .await
                        .map_err(|e| e.into_anyhow())?;
                }
                _ => return Err(anyhow!("Dialog does not support INFO request")),
            }
        }
        Ok(())
    }

    async fn send_mid_dialog_request(
        &self,
        dialog_id: &DialogId,
        method: rsipstack::sip::Method,
        sdp: Option<String>,
    ) -> Result<Option<String>> {
        let dialog_layer = self
            .dialog_layer
            .as_ref()
            .ok_or_else(|| anyhow!("TestUa not started"))?;

        if let Some(mut dialog) = dialog_layer.get_dialog(dialog_id) {
            let body = sdp.map(|s| s.into_bytes());
            let headers = if body.is_some() {
                vec![rsipstack::sip::Header::ContentType(
                    "application/sdp".into(),
                )]
            } else {
                vec![]
            };

            let resp = match (method, &mut dialog) {
                (rsipstack::sip::Method::Update, Dialog::Invite(d)) => d
                    .update(Some(headers), body)
                    .await
                    .map_err(|e| e.into_anyhow())?,
                (rsipstack::sip::Method::Invite, Dialog::Invite(d)) => d
                    .reinvite(Some(headers), body)
                    .await
                    .map_err(|e| e.into_anyhow())?,
                (other, _) => return Err(anyhow!("Dialog does not support {} request", other)),
            };

            let sdp_answer = if let Some(r) = resp {
                if !r.body().is_empty() {
                    Some(String::from_utf8_lossy(r.body()).to_string())
                } else {
                    None
                }
            } else {
                None
            };
            Ok(sdp_answer)
        } else {
            Err(anyhow!("Dialog not found: {}", dialog_id))
        }
    }

    /// Drain dialog events collected by the background pump (see `start`).
    /// NOTIFYs received so far (see `notify_log`).
    pub async fn notifies_received(&self) -> Vec<String> {
        self.notify_log.lock().await.clone()
    }

    pub async fn process_dialog_events(&self) -> Result<Vec<TestUaEvent>> {
        let events = std::mem::take(&mut *self.pending_events.lock().await);
        Ok(events)
    }

    /// From-user presented by the INVITE that created `dialog_id`.
    pub async fn incoming_from_user(&self, dialog_id: &DialogId) -> Option<String> {
        self.incoming_from_users.lock().await.get(dialog_id).cloned()
    }

    /// First header `name` (case-insensitive) of the initial INVITE that
    /// created `dialog_id` — screen-pop `Call-Info` / `User-to-User`
    /// assertions on queue-dispatched legs.
    pub async fn incoming_invite_header(
        &self,
        dialog_id: &DialogId,
        name: &str,
    ) -> Option<String> {
        self.incoming_invite_headers
            .lock()
            .await
            .get(dialog_id)?
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    }

    /// Values of header `name` (case-insensitive) across every 1xx response
    /// seen on this UA's dialogs, in arrival order. Query it on the caller UA
    /// to inspect what the proxy relayed.
    pub async fn provisional_header_values(&self, name: &str) -> Vec<String> {
        self.provisional_headers
            .lock()
            .await
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
            .collect()
    }

    /// Map one dialog state to test events, performing the in-band replies
    /// the harness owes the peer (200 for re-INVITE / NOTIFY / INFO, 202 for
    /// REFER, ...). Runs on the background pump task.
    async fn collect_dialog_event(&self, state: DialogState, events: &mut Vec<TestUaEvent>) {
        match state {
                    DialogState::Calling(id) => {
                        debug!("TestUa: Received Calling state for {}", id);
                        // Get SDP from stored received offers
                        let sdp = {
                            let sdps = self.received_offer_sdps.lock().await;
                            sdps.get(&id).cloned()
                        };
                        events.push(TestUaEvent::IncomingCall(id, sdp));
                    }
                    DialogState::Trying(id) => {
                        debug!("TestUa: Received Trying state for {}", id);
                        // Get SDP from stored received offers
                        let sdp = {
                            let sdps = self.received_offer_sdps.lock().await;
                            sdps.get(&id).cloned()
                        };
                        events.push(TestUaEvent::IncomingCall(id, sdp));
                    }
                    DialogState::Early(id, resp) => {
                        debug!(
                            "TestUa: Received Early state ({}) for {}",
                            resp.status_code, id
                        );
                        self.provisional_headers.lock().await.extend(
                            resp.headers
                                .iter()
                                .map(|h| (h.name().to_string(), h.value().to_string())),
                        );
                        // Mirror JsSIP/browser behaviour: apply a 1xx body as a
                        // PRANSWER on the WebRTC PeerConnection so ICE/DTLS (and
                        // early-media transmission) start before the 200 OK.
                        if !resp.body().is_empty() {
                            if let Some(pc) = self.webrtc_pc.as_ref() {
                                let body = String::from_utf8_lossy(resp.body()).to_string();
                                if let Ok(desc) = rustrtc::SessionDescription::parse(
                                    rustrtc::SdpType::Pranswer,
                                    &body,
                                ) {
                                    let _ = pc.set_remote_description(desc).await;
                                }
                            }
                            events.push(TestUaEvent::EarlyMedia(id.clone()));
                        }
                        match resp.status_code {
                            rsipstack::sip::StatusCode::Ringing => {
                                events.push(TestUaEvent::CallRinging(id));
                            }
                            rsipstack::sip::StatusCode::SessionProgress => {
                                events.push(TestUaEvent::CallRinging(id));
                            }
                            _ => {
                                // Get SDP from stored received offers
                                let sdp = {
                                    let sdps = self.received_offer_sdps.lock().await;
                                    sdps.get(&id).cloned()
                                };
                                events.push(TestUaEvent::IncomingCall(id, sdp));
                            }
                        }
                    }
                    DialogState::Confirmed(id, _) => {
                        events.push(TestUaEvent::CallEstablished(id));
                    }
                    DialogState::Terminated(id, _reason) => {
                        // The remote BYE (UAS side) — the proxy's mid-dialog
                        // outbound face. Grab it before the dialog is removed.
                        if let Some(dialog_layer) = &self.dialog_layer
                            && let Some(Dialog::Invite(invite)) =
                                dialog_layer.get_dialog(&id)
                            && let Some((bye, _)) = invite.remote_termination_request()
                        {
                            self.record_in_dialog_request(&bye).await;
                        }
                        events.push(TestUaEvent::CallTerminated(id.clone()));
                        if let Some(dialog_layer) = &self.dialog_layer {
                            dialog_layer.remove_dialog(&id);
                        }
                    }
                    DialogState::Updated(id, request, tx_handle) => {
                        self.record_in_dialog_request(&request).await;
                        debug!(
                            "TestUa: Received UPDATED state for {} (method: {})",
                            id, request.method
                        );
                        let sdp = if !request.body().is_empty() {
                            Some(String::from_utf8_lossy(request.body()).to_string())
                        } else {
                            None
                        };
                        // restend consult_state marker (User-to-User:
                        // consult-state=…) — for the relay end-to-end assertion.
                        let mut consult_phase = None;
                        for header in request.headers.iter() {
                            let raw = match header {
                                // A typed header's to_string() renders the full
                                // header line (name included) — take the bare
                                // value via value(), otherwise the marker parse
                                // never matches.
                                rsipstack::sip::Header::UserToUser(v) => v.value().to_string(),
                                rsipstack::sip::Header::Other(name, v)
                                    if name.eq_ignore_ascii_case("User-to-User") =>
                                {
                                    v.clone()
                                }
                                _ => continue,
                            };
                            for part in raw.split(';') {
                                if let Some(p) = part.trim().strip_prefix("consult-state=") {
                                    consult_phase = Some(p.trim().to_string());
                                }
                            }
                        }
                        if request.method == rsipstack::sip::Method::Update {
                            for header in request.headers.iter() {
                                if header.name().eq_ignore_ascii_case("P-Asserted-Identity") {
                                    events.push(TestUaEvent::ConnectedParty(
                                        id.clone(),
                                        header.value().to_string(),
                                    ));
                                }
                            }
                        }
                        if let Some(phase) = consult_phase {
                            events.push(TestUaEvent::ConsultStateUpdated(
                                id.clone(),
                                phase,
                            ));
                        }
                        events.push(TestUaEvent::CallUpdated(id.clone(), request.method, sdp));
                        // Reply with saved answer SDP if available (for re-INVITE responses)
                        let sdps = self.answer_sdps.lock().await;
                        if let Some(answer_sdp) = sdps.get(&id) {
                            let body = answer_sdp.clone().into_bytes();
                            let headers = vec![rsipstack::sip::Header::ContentType(
                                "application/sdp".into(),
                            )];
                            tx_handle
                                .respond(rsipstack::sip::StatusCode::OK, Some(headers), Some(body))
                                .await
                                .ok();
                        } else {
                            tx_handle.reply(rsipstack::sip::StatusCode::OK).await.ok();
                        }
                    }
                    DialogState::Notify(id, request, tx_handle) => {
                        self.record_in_dialog_request(&request).await;
                        let state = request.headers.iter()
                            .find(|h| h.name().eq_ignore_ascii_case("Subscription-State"))
                            .map(|h| h.value().to_string()).unwrap_or_default();
                        let note = format!(
                            "{:?}: {} / {}", id,
                            String::from_utf8_lossy(request.body()), state);
                        self.notify_log.lock().await.push(note);
                        events.push(TestUaEvent::ReferNotify(id.clone(),
                            String::from_utf8_lossy(request.body()).into_owned(), state));
                        debug!("TestUa: Received Notify state for {}", id);
                        // Reply 200 OK to NOTIFY so the sender can proceed
                        tx_handle.reply(rsipstack::sip::StatusCode::OK).await.ok();
                    }
                    DialogState::Info(id, request, tx_handle) => {
                        self.record_in_dialog_request(&request).await;
                        tx_handle.reply(rsipstack::sip::StatusCode::OK).await.ok();
                        let content_type = request
                            .headers
                            .iter()
                            .find_map(|h| {
                                if let rsipstack::sip::Header::ContentType(ct) = h {
                                    Some(ct.value().to_string())
                                } else {
                                    None
                                }
                            })
                            .unwrap_or_default();
                        let is_dtmf = content_type
                            .to_lowercase()
                            .contains("application/dtmf-relay");
                        if is_dtmf {
                            let body = String::from_utf8_lossy(request.body());
                            for line in body.lines() {
                                let line = line.trim();
                                if line.to_lowercase().starts_with("signal=") {
                                    let digit = line
                                        .trim_start_matches(|c: char| !c.eq_ignore_ascii_case(&'s'))
                                        .trim_start_matches("Signal=")
                                        .trim_start_matches("signal=")
                                        .trim()
                                        .to_string();
                                    if !digit.is_empty() {
                                        debug!(
                                            "TestUa: Received DTMF INFO digit '{}' on {}",
                                            digit, id
                                        );
                                        events.push(TestUaEvent::DtmfInfo(id.clone(), digit));
                                    }
                                }
                            }
                        } else {
                            debug!(
                                "TestUa: Received non-DTMF INFO on {}: ct={} body_len={}",
                                id,
                                content_type,
                                request.body().len()
                            );
                            events.push(TestUaEvent::InfoReceived(
                                id.clone(),
                                content_type,
                                request.body().to_vec(),
                            ));
                        }
                    }
                    DialogState::Refer(id, request, tx_handle) => {
                        self.record_in_dialog_request(&request).await;
                        debug!("TestUa: Received Refer state for {}", id);
                        let mut target = None;
                        for header in request.headers.iter() {
                            if let rsipstack::sip::Header::ReferTo(refer_to) = header {
                                target = Some(refer_to.value().to_string());
                                break;
                            }
                        }
                        if let Some(target) = target {
                            // Accept the REFER (202 Accepted)
                            tx_handle
                                .respond(rsipstack::sip::StatusCode::Accepted, None, None)
                                .await
                                .ok();
                            events.push(TestUaEvent::Referred(id.clone(), target));
                        } else {
                            tx_handle
                                .respond(rsipstack::sip::StatusCode::BadRequest, None, None)
                                .await
                                .ok();
                        }
                    }
                    _ => {}
        }
    }

    pub fn stop(&self) {
        self.cancel_token.cancel();
    }

    async fn process_incoming_request(
        dialog_layer: Arc<DialogLayer>,
        mut incoming: TransactionReceiver,
        state_sender: DialogStateSender,
        contact: rsipstack::sip::Uri,
        cancel_token: CancellationToken,
        received_sdps: Arc<Mutex<HashMap<DialogId, String>>>,
        incoming_from_users: Arc<Mutex<HashMap<DialogId, String>>>,
        incoming_invite_headers: Arc<Mutex<HashMap<DialogId, Vec<(String, String)>>>>,
    ) -> Result<()> {
        loop {
            select! {
                tx_opt = incoming.recv() => {
                    if let Some(mut tx) = tx_opt {
                        debug!(method=%tx.original.method, "TestUa process_incoming_request received request");
                        // Handle existing dialog
                        if tx.original.to_header()?.tag()?.as_ref().is_some() {
                            if let Some(mut d) = dialog_layer.match_dialog(&tx) {
                                debug!(method=%tx.original.method, "TestUa matched dialog for request");
                                rustpbx::utils::spawn(async move {
                                    d.handle(&mut tx).await.ok();
                                });
                                continue;
                            } else {
                                debug!(method=%tx.original.method, "TestUa no matching dialog found");
                            }
                        }

                        // Handle new dialog
                        match tx.original.method {
                            rsipstack::sip::Method::Invite => {
                                // Extract SDP from INVITE body before creating dialog
                                let sdp = if !tx.original.body.is_empty() {
                                    Some(String::from_utf8_lossy(&tx.original.body).to_string())
                                } else {
                                    None
                                };
                                // Capture the presented caller-id.
                                let from_user = tx
                                    .original
                                    .from_header()
                                    .ok()
                                    .and_then(|f| f.uri().ok())
                                    .and_then(|u| u.user().map(|s| s.to_string()));
                                // Capture every header of the initial INVITE
                                // (Call-Info / User-to-User assertions).
                                let invite_headers: Vec<(String, String)> = tx
                                    .original
                                    .headers
                                    .iter()
                                    .map(|h| (h.name().to_string(), h.value().to_string()))
                                    .collect();

                                if let Ok(mut dialog) = dialog_layer.get_or_create_server_invite(
                                    &tx, state_sender.clone(), None, Some(contact.clone())
                                ) {
                                    // Store SDP for later retrieval
                                    if let Some(sdp_str) = sdp {
                                        let dialog_id = dialog.id();
                                        let mut sdps = received_sdps.lock().await;
                                        sdps.insert(dialog_id, sdp_str);
                                    }
                                    if let Some(user) = from_user {
                                        let dialog_id = dialog.id();
                                        let mut users = incoming_from_users.lock().await;
                                        users.insert(dialog_id, user);
                                    }
                                    {
                                        let dialog_id = dialog.id();
                                        let mut headers = incoming_invite_headers.lock().await;
                                        headers.insert(dialog_id, invite_headers);
                                    }
                                    rustpbx::utils::spawn(async move {
                                        dialog.handle(&mut tx).await.ok();
                                    });
                                }
                            }
                            rsipstack::sip::Method::Ack => {
                                if let Ok(mut dialog) = dialog_layer.get_or_create_server_invite(
                                    &tx, state_sender.clone(), None, Some(contact.clone())
                                ) {
                                    rustpbx::utils::spawn(async move {
                                        dialog.handle(&mut tx).await.ok();
                                    });
                                }
                            }
                            _ => {
                                tx.reply(rsipstack::sip::StatusCode::OK).await.ok();
                            }
                        }
                    } else {
                        break;
                    }
                }
                _ = cancel_token.cancelled() => break,
            }
        }
        Ok(())
    }
}

/// Helper function to create test SDP
pub fn create_test_sdp(ip: &str, port: u16, is_private_ip: bool) -> String {
    let connection_ip = if is_private_ip { "192.168.1.100" } else { ip };
    let session_id = chrono::Utc::now().timestamp();
    let session_version = session_id + 1;

    format!(
        "v=0\r\n\
o=testua {} {} IN IP4 {}\r\n\
s=Test Call\r\n\
c=IN IP4 {}\r\n\
t=0 0\r\n\
m=audio {} RTP/AVP 0 8\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:8 PCMA/8000\r\n\
a=sendrecv\r\n",
        session_id, session_version, ip, connection_ip, port
    )
}

/// Helper function to create test SDP answer based on offer
pub fn create_test_sdp_answer(offer: &str, ip: &str, port: u16) -> String {
    // Parse basic info from offer
    let session_id = chrono::Utc::now().timestamp();
    let session_version = session_id + 1;

    // Determine if offer is WebRTC or RTP based
    let is_webrtc = offer.contains("a=ice-ufrag") || offer.contains("a=fingerprint");

    if is_webrtc {
        // Respond to WebRTC with WebRTC
        format!(
            "v=0\r\n\
o=testua {} {} IN IP4 {}\r\n\
s=Test Answer\r\n\
c=IN IP4 {}\r\n\
t=0 0\r\n\
m=audio {} UDP/TLS/RTP/SAVPF 111\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=fingerprint:sha-256 BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA\r\n\
a=setup:active\r\n\
a=ice-ufrag:wxyz\r\n\
a=ice-pwd:abcdefghijklmnopqrstuvw\r\n\
a=sendrecv\r\n",
            session_id, session_version, ip, ip, port
        )
    } else {
        // Respond to RTP with RTP
        format!(
            "v=0\r\n\
o=testua {} {} IN IP4 {}\r\n\
s=Test Answer\r\n\
c=IN IP4 {}\r\n\
t=0 0\r\n\
m=audio {} RTP/AVP 0 8\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:8 PCMA/8000\r\n\
a=sendrecv\r\n",
            session_id, session_version, ip, ip, port
        )
    }
}
