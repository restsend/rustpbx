//! Per-leg media: a PeerConnection that is never replaced, wired to an
//! [`IngressTap`] (plaintext bidirectional observation) and an
//! [`EgressPipeline`] (ptime-paced outbound frames).
//!
//! A [`Leg`] is an independent media endpoint owned by the session. Its lifetime
//! is independent of bridge membership: re-INVITEs update SDP / codec in place (never recreate the
//! PC), which is the root fix for the "restart loses wiring" bug class.
//!
//! [`Leg`] is `Arc<LegInner>` — cheaply cloneable, so callers never hold
//! `Arc<Leg>`.
//!
//! ## Egress dispatch
//!
//! [`LegInner::set_egress_source`] routes [`EgressSource::RewriteRelay`] to the
//! PC's rewrite bridge (transport-level, ICE exclusively owned) and all other
//! sources to the always-alive [`EgressPipeline`].
//!
//! ## Outbound timeline
//!
//! Each of a leg's senders owns one `rustrtc::rtp_timeline::OutboundTimeline`
//! for its SSRC. Relayed peer packets are mapped onto it with a fixed offset
//! (anchored again on a new peer, SSRC or jump); generated packets (the paced
//! pipeline) advance by one `ptime` interval. The sender preserves the start
//! timestamp of telephone events interleaved with generated audio. A relay
//! source arms the peer's rewrite bridge into this leg, and any other source
//! removes it, so the timeline sees one writer at a time.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use audio_codec::CodecType;
use parking_lot::Mutex;
use rustrtc::{
    IceServer, IceTransportPolicy, PeerConnection, RtcConfiguration, RtpCodecParameters, SdpType,
    SessionDescription,
    config::BufferDropStrategy,
    media::MediaKind,
    media::track::{SampleStreamSource, sample_track},
    rtp::{RtpHeader, RtpPacket},
};
use tokio::sync::{broadcast, oneshot};
use tracing::debug;

use crate::egress::{EgressCodec, EgressPipeline, EgressSource};
use crate::inband_dtmf;
use crate::inband_dtmf::InbandDtmfMode;
use crate::pcm_analysis_tap::{AnalysisSinkKind, PcmAnalysisTap, PcmBlockSink};
use crate::ingress_tap::{DtmfEvent, IngressTap, TapStats};
use crate::leg_id::LegId;
use crate::leg_stats::{LegRtcpStats, SrTimeTracker, spawn_rtcp_listener};
use crate::media_recorder::RecorderSender;
use crate::negotiate::{self, CodecInfo, NegotiatedLegProfile, TransportMode, normalize_mux_for_full_ice};

/// Outcome of a [`PlaybackHandle`]'s play.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackResult {
    /// `false` = natural EOF, `true` = interrupted (stop_play / source switch).
    pub interrupted: bool,
}

impl PlaybackResult {
    pub fn completed() -> Self {
        Self { interrupted: false }
    }

    pub fn interrupted() -> Self {
        Self { interrupted: true }
    }
}

/// Handle to playback on an independent media peer
/// on a leg. `done` resolves when playback stops (natural EOF or interrupted).
#[derive(Debug)]
pub struct PlaybackHandle {
    pub done: oneshot::Receiver<PlaybackResult>,
}

impl PlaybackHandle {
    fn new() -> (Self, oneshot::Sender<PlaybackResult>) {
        let (done, rx) = oneshot::channel();
        (Self { done: rx }, done)
    }

    /// Completion channel for a play that is not owned by a media leg —
    /// session-level synthetic plays such as a conference broadcast feed.
    /// The owner resolves `done` with the same contract as a leg play:
    /// natural EOF is [`PlaybackResult::completed`], stop / replacement /
    /// failure is [`PlaybackResult::interrupted`].
    pub fn channel() -> (Self, oneshot::Sender<PlaybackResult>) {
        Self::new()
    }
}

/// RFC 4733 telephone-event duration for a 20 ms event at the given clock
/// rate (e.g. 160 @ 8 kHz, 960 @ 48 kHz).
fn dtmf_event_duration_for_clock(clock_rate: u32) -> u16 {
    ((clock_rate * 20) / 1000) as u16
}

/// Configuration for creating a [`Leg`]'s PeerConnection.
#[derive(Clone)]
pub struct LegConfig {
    pub volume_stats: crate::volume_stats::VolumeStatsConfig,
    pub quality_stats: crate::quality_stats::QualityStatsConfig,
    pub transport: TransportMode,
    /// Codec preference (first entry is offered/used for the egress sender).
    pub codecs: Vec<CodecInfo>,
    /// Video capabilities advertised on this leg's video m-line. Empty when the
    /// leg carries no video (audio-only call).
    pub video_codecs: Vec<rustrtc::config::VideoCapability>,
    pub rtp_port_range: Option<(u16, u16)>,
    /// Public addresses to advertise instead of the local ones (1:1 NAT),
    /// at most one per family (rustrtc `external_ips`).
    pub external_ips: Vec<std::net::IpAddr>,
    /// Local addresses to bind on, one socket each; `::` is one socket for
    /// IPv4 and IPv6 (rustrtc `bind_ips`). Empty: chosen by rustrtc.
    pub bind_ips: Vec<std::net::IpAddr>,
    /// Our offers on RTP and SRTP legs put IPv6 in `c=` when the leg has it
    /// (rustrtc `prefer_ipv6`). Answers follow the offer's family.
    pub prefer_ipv6: bool,
    pub cname: Option<String>,
    /// Emit comfort noise (instead of digital silence) when the leg's egress
    /// has no source. Defaults to true.
    pub comfort_noise: bool,
    /// Comfort-noise level in dBFS. Ignored when `comfort_noise` is false.
    pub comfort_noise_level_db: f32,
    /// ICE servers (STUN/TURN) used for gathering. Empty = use the
    /// process-level default ICE configuration.
    pub ice_servers: Vec<IceServer>,
    /// Advertise (and check) only relay candidates on this leg. Used for
    /// deployments where the host sits behind a NAT that passes a single
    /// STUN binding on its host candidate but cannot sustain the DTLS
    /// handshake (see `dialplan.media.relay_only`). Defaults to false.
    pub relay_only: bool,
    /// Advertise `a=ice-lite` in this leg's offer/answer SDP (rustrtc
    /// `Connectivity::IceLite`). The leg runs as a Controlled ICE-lite agent:
    /// it starts no connectivity checks and answers the remote full-ICE
    /// peer's checks. Applied in `TransportMode::Rtp` and `Srtp` — WebRTC
    /// legs always run full ICE, so `build_rtc_config` forces it off for
    /// them. Defaults to false.
    pub enable_ice_lite: bool,
    /// Enable symmetric-RTP latching on plain RTP/SRTP legs: egress follows
    /// the address the remote peer actually sends from, instead of the
    /// (often private) media address in its SDP. Must be plumbed into
    /// `RtcConfiguration` for the rustrtc `Leg` path — without it NAT'd
    /// softphones that advertise a private `c=` never receive audio.
    pub enable_latching: bool,
    /// Number of inbound RTP packets observed before a latching decision is
    /// committed (probation window). `None` uses the rustrtc default.
    pub probation_max_packets: Option<u8>,
    /// Max wait for a WebRTC leg's ICE+DTLS before degrading the fast-path
    /// relay to transcoding. `None` uses `WEBRTC_RELAY_READY_TIMEOUT` (5s).
    pub relay_ready_timeout: Option<std::time::Duration>,
    /// Correlation label propagated into `RtcConfiguration::label` so rustrtc
    /// media/ICE log lines carry the call id (session id). `None` renders as
    /// "-" in rustrtc logs.
    pub call_id: Option<String>,
    /// In-band audio DTMF detection policy for this leg. `Auto` (default)
    /// runs the Goertzel detector whenever the leg negotiates NO
    /// telephone-event; `on` forces it alongside RFC 2833; `off` disables it.
    pub inband_dtmf: InbandDtmfMode,
    /// Per-leg inbound-RTP stall watcher threshold in seconds (see
    /// `crate::ingress_stall`). When a leg that HAS received media goes
    /// silent this long, the watcher logs a WARN and publishes an
    /// [`crate::ingress_stall::IngressStallEvent`] for the session to report
    /// as `proxy.ingress_stalled`. `0` disables the watcher. Defaults to 10.
    pub ingress_stall_warn_secs: u64,
    /// Logical call root; the local call_id remains independently searchable.
    pub root_session_id: Option<String>,
}

impl LegConfig {
    /// Minimal RTP/PCMU config (handy for tests).
    pub fn rtp_pcmu() -> Self {
        Self {
            transport: TransportMode::Rtp,
            codecs: vec![CodecInfo {
                payload_type: 0,
                codec: CodecType::PCMU,
                clock_rate: 8000,
                channels: 1,
                fmtp: None,
            }],
            video_codecs: Vec::new(),
            rtp_port_range: None,
            external_ips: Vec::new(),
            bind_ips: Vec::new(),
            prefer_ipv6: false,
            cname: None,
            comfort_noise: true,
            comfort_noise_level_db: -35.0,
            ice_servers: Vec::new(),
            relay_only: false,
            enable_ice_lite: false,
            enable_latching: true,
            probation_max_packets: None,
            relay_ready_timeout: None,
            call_id: None,
            inband_dtmf: InbandDtmfMode::Off,
            ingress_stall_warn_secs: crate::ingress_stall::DEFAULT_INGRESS_STALL_WARN_SECS,
            root_session_id: None,
            volume_stats: Default::default(),
            quality_stats: Default::default(),
        }
    }
}

/// Inner (data) half of a [`Leg`]. See the module docs.
pub struct LegInner {
    id: LegId,
    pc: PeerConnection,
    tap: Arc<IngressTap>,
    /// Egress pipeline — always alive; the source is switched via the command
    /// channel. For [`EgressSource::RewriteRelay`] the pacing loop parks.
    egress: EgressPipeline,
    /// Keeps the idle video `RtpSender`'s `SampleStreamTrack` channel open for
    /// the lifetime of the leg so rustrtc's `RtpSender` task stays alive
    /// (emitting periodic RTCP SR/RR and running sender interceptors) while
    /// relayed video bypasses the track on the fast path. Dropped on `stop()`.
    idle_video_source: Mutex<Option<SampleStreamSource>>,
    /// Volume-sampler wiring for the paced egress: (stats config, session id)
    /// captured once by the session/bridge layer; `set_egress_source_with_
    /// ingress` builds the per-call sampler from the input leg on every
    /// source switch.
    ingress_volume_config: std::sync::OnceLock<(crate::quality_stats::QualityStatsConfig, String)>,
    negotiated: Mutex<Option<NegotiatedLegProfile>>,
    /// Audio address this leg advertised in its local SDP (session/media `c=`
    /// + audio m-line port), captured when the local description commits —
    /// the address a remote peer would send media to. Diagnostics: comparing
    /// it with the address the peer actually sends from exposes NAT/firewall
    /// black holes (`caller_rx == 0` class failures).
    advertised_addr: Mutex<Option<String>>,
    /// Audio address the remote peer advertised in its SDP.
    peer_advertised_addr: Mutex<Option<String>>,
    /// Gate: before the remote peer answers (200 OK), relay must not forward.
    /// Set true on construction, flipped to false by [`LegInner::accept`].
    gated: Arc<AtomicBool>,
    /// RTP inactivity timeout state, monitored by the selected media bridge.
    rtp_timeout: Arc<RtpTimeoutState>,
    /// True once the ingress tap has been attached to the (now-created) RTP
    /// transport. The transport does not exist at construction, so the tap is
    /// (re)attached after the first SDP application.
    /// Shared with the attach task so a failed wait can clear the flag and
    /// allow [`Self::refresh_observer`] / a later ensure to retry.
    observer_attached: Arc<AtomicBool>,
    /// Handle of the background observer-attach task, so `stop` can abort it
    /// (prevents a leaked task waiting on a transport that never appears).
    observer_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Handle of the deferred fast-path relay-arming task (spawned when a
    /// WebRTC peer's SRTP transport is not ready yet). Aborted on `stop` /
    /// `Drop` and before re-spawning, so stale arming tasks never pile up
    /// across negotiation churn / leg replacement.
    relay_arm_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The peer whose rewrite bridge currently relays packets onto this leg's
    /// wire (`None` when paced). Ensures this leg's wire has one writer at a time.
    relay_from: Mutex<Option<PeerConnection>>,
    /// Max wait for a WebRTC peer's ICE+DTLS before degrading the relay to
    /// transcoding (from config; falls back to `WEBRTC_RELAY_READY_TIMEOUT`).
    relay_ready_timeout: Option<std::time::Duration>,
    /// RTCP-derived quality (jitter / RTT / fraction lost) plus the remote SR
    /// packet count, updated lock-free by the RTCP listener task(s).
    rtcp_stats: Arc<LegRtcpStats>,
    /// Inbound-RTP stall watcher plumbing: event stream for the session
    /// forwarder, the configured threshold (0 = watcher disabled), the
    /// cancel token tripped by `stop`, and the task handle (aborted on
    /// stop). See `crate::ingress_stall`.
    ingress_stall_tx: broadcast::Sender<crate::ingress_stall::IngressStallEvent>,
    ingress_stall_warn_secs: AtomicU64,
    ingress_stall_cancel: tokio_util::sync::CancellationToken,
    ingress_stall_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Set by the session while inbound silence is EXPECTED on this leg —
    /// currently only while the leg is on hold (we sent a sendonly
    /// re-INVITE, so the peer legitimately stops sending). Distinct from
    /// [`RtpTimeoutState::active`], which merely tracks whether the RTP
    /// inactivity timeout is armed: an un-armed timeout is the NORMAL call
    /// state, and must not suppress stall detection.
    ingress_quiet_expected: Arc<std::sync::atomic::AtomicBool>,
    /// Session-side forwarder arming guard: several call phases may try to
    /// spawn the CDR forwarder for the same leg; this keeps exactly one
    /// subscriber task (and therefore exactly one CDR edge) per leg.
    ingress_stall_forwarder_armed: AtomicBool,
    /// Handles of the per-leg RTCP listener tasks, aborted on `stop` / `Drop`.
    rtcp_listener_tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Outbound DTMF (RFC 2833) send state: the RTP payload type used for
    /// telephone-events and the next sequence number / timestamp. Only valid
    /// after a profile is negotiated (`dtmf_pt` set); until then `send_dtmf`
    /// is a no-op.
    dtmf_send: parking_lot::Mutex<DtmfSendState>,
    /// In-band DTMF policy (`Auto`/`on`/`off`) and sink bookkeeping: the codec
    /// "key" its sink was built for and how many times it was (re)created. The
    /// sink itself lives in the shared analysis tap's registry.
    inband_dtmf: parking_lot::Mutex<InbandDtmfState>,
    /// The leg's ingress-audio analysis tap for in-band DTMF.
    /// Created only while audio analysis is needed.
    analysis: parking_lot::Mutex<AnalysisState>,
    /// Comfort-noise settings, preserved so `update_codec` (re-INVITE codec
    /// switch) rebuilds the egress codec with the same CNG behaviour.
    comfort_noise: bool,
    comfort_noise_level_db: f32,
    pub(crate) packet_diagnostics: Mutex<Option<crate::packet_diagnostics::LegPacketDiagnostics>>,
    /// Fixed diagnostic ownership, independent of selected bridge membership.
    pub(crate) quality_sampler: Mutex<Option<crate::media_bridge::LegQualitySampler>>,
    // Official RTC clears transceivers on close; retain their terminal audio counters.
    terminal_audio_observation: Mutex<Option<(u64, Option<u32>)>>,
}

/// DTMF policy and sink bookkeeping on the shared analysis tap.
#[derive(Default)]
struct InbandDtmfState {
    mode: InbandDtmfMode,
    /// `(audio payload_type, clock_rate)` the DTMF sink was built for
    /// (`None` when the policy does not want detection).
    key: Option<(u8, u32)>,
    /// How many times a DTMF sink was (re)created (diagnostics + tests
    /// observe re-INVITE rebuilds without reaching into the tap itself).
    generation: u64,
}

/// The leg's single shared analysis tap. Exists only while at least one
/// analyser wants ingress audio — legs using RFC 2833 without in-band
/// detection run with no observer and no decode task at all.
#[derive(Default)]
struct AnalysisState {
    tap: Option<crate::pcm_analysis_tap::PcmAnalysisTap>,
    /// `(audio payload_type, clock_rate)` the running tap decodes for.
    key: Option<(u8, u32)>,
    /// Whether the running tap was built with the DTMF sink.
    dtmf_sink: bool,
}

/// Outbound RFC 2833 telephone-event send state.
#[derive(Clone, Copy, Default)]
struct DtmfSendState {
    /// Negotiated telephone-event payload type (e.g. 101), or `None` if the
    /// leg did not negotiate one (or has no profile yet).
    dtmf_pt: Option<u8>,
    /// Negotiated telephone-event clock rate (RFC 4733: the audio codec's
    /// clock rate, e.g. 48000 for opus, 8000 for PCMU/G722). Defaults to
    /// 8000 when no profile is applied yet.
    dtmf_clock_rate: u32,
    /// End of the last injected event, in the negotiated event clock: the
    /// next event starts there (or at the leg's current media timestamp,
    /// whichever is later) so successive digits never collide and an event
    /// never precedes the media already on the wire.
    next_timestamp: Option<u32>,
}

/// Shared RTP inactivity timeout state. The monitor task only polls while a
/// timeout is armed (`armed_at.is_some()`); arming/resuming wakes it via
/// [`RtpTimeoutState::armed`]. The session toggles the fields via
/// [`LegInner::arm_rtp_timeout`] etc.
pub struct RtpTimeoutState {
    /// Whether the timeout is currently armed and counting.
    pub active: AtomicBool,
    /// App-level suppression flag: when set, the monitor never fires even if
    /// `active` is true. Set by the session while an app (IVR/voicemail/queue)
    /// drives the call or during a blind transfer — periods where a leg may
    /// legitimately stay silent. Independent of `active` so `play()`'s
    /// pause/resume (which toggles `active`) cannot re-arm a suppressed timer.
    pub app_paused: AtomicBool,
    /// Timeout duration in milliseconds.
    pub duration_ms: AtomicU64,
    /// When the current countdown started (arm / last packet / resume).
    /// `None` when not armed.
    pub armed_at: Mutex<Option<Instant>>,
    /// Fire channel: sent once when no ingress packets arrive within the
    /// duration. Dropped on disarm → the receiver gets `Err(Canceled)`.
    pub fire_tx: Mutex<Option<oneshot::Sender<()>>>,
    /// Wakes the wire_leg monitor when a timeout is armed/resumed, so it
    /// doesn't poll a 100ms interval for legs that never arm one.
    pub armed: tokio::sync::Notify,
}

impl Default for RtpTimeoutState {
    fn default() -> Self {
        Self {
            active: AtomicBool::new(false),
            app_paused: AtomicBool::new(false),
            duration_ms: AtomicU64::new(0),
            armed_at: Mutex::new(None),
            fire_tx: Mutex::new(None),
            armed: tokio::sync::Notify::new(),
        }
    }
}

/// A single media leg. Cheaply cloneable (`Arc<LegInner>`).
pub type Leg = Arc<LegInner>;

/// Initial recording-capture routing for a leg's tap, chosen at construction.
/// Dynamic retargeting later (hold, recording start/stop) goes through
/// [`Leg::ingress_tap`] → [`crate::ingress_tap::IngressTap::set_capture_route`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureRoute {
    /// Classic caller layout: ingress→Caller, egress→Callee. With no recorder
    /// sender installed, capture stays off regardless of the route.
    Classic,
    /// Starts fully off. Used for non-owner legs (callee/B, consult peers):
    /// while bridged the caller leg's egress owns the B channel, and a second
    /// live source would interleave into garbage. Hold routing flips the
    /// ingress channel on for as long as the leg is the held peer.
    Deferred,
}

impl LegInner {
    /// Create a leg from a pre-built [`RtcConfiguration`] (so callers can
    /// reuse their existing dialplan/transport config logic verbatim) and the
    /// codec list for the egress sender. Installs the ingress tap as an
    /// observer and starts the egress pipeline in silence.
    pub fn from_rtc_config(
        id: impl Into<String>,
        mut rtc_config: RtcConfiguration,
        codecs: Vec<CodecInfo>,
        comfort_noise: bool,
        comfort_noise_level_db: f32,
        relay_ready_timeout: Option<std::time::Duration>,
        recorder_sender: Option<RecorderSender>,
    ) -> Result<Leg> {
        let first_codec = codecs
            .first()
            .ok_or(negotiate::MediaNegotiationError::NoCompatibleCodecs)?;

        // Stamp the correlation label (e.g. rustpbx's `{session_id}-{leg}`) on
        // the RtcConfiguration so rustrtc's per-PC tracing span carries it —
        // this is what groups every rustrtc log for this leg's connection.
        let label: String = id.into();
        if rtc_config.label.is_none() {
            rtc_config.label = Some(label.clone());
        }

        // Video capabilities advertised on this leg's video m-line (empty when
        // the leg carries no video). Read before `rtc_config` is moved into
        // `PeerConnection::new`.
        let video_caps = rtc_config
            .media_capabilities
            .as_ref()
            .map(|caps| caps.video.clone())
            .unwrap_or_default();

        // RTCP stats plumbing: track SR send times (for RTT) by injecting a
        // sender interceptor, then subscribe the audio/video senders' RTCP to
        // extract jitter / fraction lost / remote SR packet count.
        let sr_times = SrTimeTracker::new();
        rtc_config
            .recorder_interceptors
            .senders
            .push(sr_times.clone());
        let rtcp_stats = LegRtcpStats::new();

        // rustrtc spawns the peer's socket / sender / receiver tasks during
        // construction: bind them to the media runtime (when the process
        // configured one) so RTP load never lands on the SIP runtime.
        let worker = crate::runtime::bind_peer(&mut rtc_config);
        let _media_context = worker.as_ref().map(|handle| handle.enter());
        let pc = {
            let span = tracing::info_span!("media_leg", session_id = rtc_config.label.as_deref(), leg_id = %label);
            span.in_scope(|| PeerConnection::new(rtc_config))
        };

        // Egress audio track: create the push/source pair and add the track to
        // the PC so it appears in the SDP.
        //
        // Capacity must absorb RtpSender stalls (SRTP/RTCP on the same task,
        // scheduling jitter). Depth 8 (160 ms) was too shallow: when
        // `try_send` failed, older code still advanced RTP ts/seq → wire holes
        // → Chrome PLC pops on app/IVR (p2p RewriteRelay parks egress). 64 ≈
        // 1.28 s headroom; rustrtc assigns numbering only after dequeue.
        // (500 was ~95 KB/leg × 1600 ≈ 150 MB reserved — too large.)
        let (sender, track, _feedback) = sample_track(MediaKind::Audio, 64);
        let params = RtpCodecParameters {
            payload_type: first_codec.payload_type,
            name: first_codec.codec_name().to_string(),
            clock_rate: first_codec.clock_rate,
            channels: first_codec.channels as u8,
        };
        let _ = pc.add_track(track, params);

        // Egress video track: add ONE video sender when the config advertises
        // video capabilities. Its presence makes rustrtc emit `a=ssrc` on the
        // video m-line (fixing the browser's 2–3 s unsignaled-SSRC demux delay)
        // and provides the video sender SSRC used as the relay destination.
        // The sender's source stays idle (relayed video bypasses it), and we
        // hold `video_source` on `LegInner` until `stop()` so `RtpSender`'s
        // transport loop stays alive to send periodic RTCP SR/RR and run
        // sender interceptors instead of exiting on `MediaError::Closed`.
        let mut idle_video_source = None;
        if let Some(first_video) = video_caps.first() {
            let (video_source, video_track, _) = sample_track(MediaKind::Video, 8);
            let video_params = RtpCodecParameters {
                payload_type: first_video.payload_type,
                name: first_video.codec_name.clone(),
                clock_rate: first_video.clock_rate,
                channels: 0,
            };
            if pc.add_track(video_track, video_params).is_ok() {
                idle_video_source = Some(video_source);
            }
        }

        let audio_payload_types = codecs
            .iter()
            .filter(|codec| !codec.is_dtmf())
            .map(|codec| codec.payload_type)
            .collect();

        // Plaintext bidirectional observer (stats / DTMF / recording).
        // 8 DTMF-event slots is plenty: digits are rare and lagged receivers
        // are dropped, never blocking the hot path.
        let tap = IngressTap::new(8, audio_payload_types, recorder_sender);

        // Gate: closed until the call is answered (`accept`). The egress
        // pipeline parks on it so the leg never emits audio (even silence) to
        // its remote peer before the answer; early-media playback switches the
        // source to Media which still produces frames.
        let gated = Arc::new(AtomicBool::new(true));

        // Egress pipeline: ptime-paced push into the sender. Silence until the
        // caller switches the source (e.g. via play/hold).
        let dtmf_payload_type = codecs
            .iter()
            .find(|codec| {
                codec.codec == CodecType::TelephoneEvent
                    && codec.clock_rate == first_codec.clock_rate
            })
            .map(|codec| codec.payload_type);
        let egress_codec = EgressCodec {
            codec: first_codec.codec,
            payload_type: first_codec.payload_type,
            clock_rate: first_codec.clock_rate,
            dtmf_payload_type,
            comfort_noise,
            comfort_noise_level_db,
        };
        let egress = EgressPipeline::start_with_gate(
            sender,
            egress_codec,
            EgressSource::Silence,
            None,
            Some(gated.clone()),
            Some(label.clone().into()),
        );

        // Subscribe audio (and video, when present) senders' RTCP broadcast for
        // quality extraction. Senders exist once the tracks were added above.
        let mut rtcp_listener_tasks = Vec::new();
        for kind in [rustrtc::MediaKind::Audio, rustrtc::MediaKind::Video] {
            let sender = pc
                .get_transceivers()
                .into_iter()
                .find(|t| t.kind() == kind)
                .and_then(|t| t.sender());
            if let Some(sender) = sender {
                rtcp_listener_tasks.push(spawn_rtcp_listener(
                    sender,
                    Arc::clone(&rtcp_stats),
                    Arc::clone(&sr_times.times),
                    first_codec.clock_rate,
                ));
            }
        }

        Ok(Arc::new(LegInner {
            id: LegId::from(label),
            pc,
            tap,
            egress,
            idle_video_source: Mutex::new(idle_video_source),
            ingress_volume_config: std::sync::OnceLock::new(),
            negotiated: Mutex::new(None),
            advertised_addr: Mutex::new(None),
            peer_advertised_addr: Mutex::new(None),
            gated,
            rtp_timeout: Arc::new(RtpTimeoutState::default()),
            observer_attached: Arc::new(AtomicBool::new(false)),
            observer_task: Mutex::new(None),
            relay_arm_task: Mutex::new(None),
            relay_from: Mutex::new(None),
            relay_ready_timeout,
            rtcp_stats,
            ingress_stall_tx: broadcast::channel(8).0,
            ingress_stall_warn_secs: std::sync::atomic::AtomicU64::new(0),
            ingress_stall_cancel: tokio_util::sync::CancellationToken::new(),
            ingress_stall_task: Mutex::new(None),
            ingress_stall_forwarder_armed: std::sync::atomic::AtomicBool::new(false),
            ingress_quiet_expected: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            packet_diagnostics: Mutex::new(None),
            quality_sampler: Mutex::new(None),
            terminal_audio_observation: Mutex::new(None),
            rtcp_listener_tasks: Mutex::new(rtcp_listener_tasks),
            dtmf_send: parking_lot::Mutex::new(DtmfSendState::default()),
            inband_dtmf: parking_lot::Mutex::new(InbandDtmfState::default()),
            analysis: parking_lot::Mutex::new(AnalysisState::default()),
            comfort_noise,
            comfort_noise_level_db,
        }))
    }

    /// Attach the ingress tap observer to the RTP transport(s). With
    /// rustrtc's PC-level observer registry the tap can be registered before
    /// any transport exists: transports created later (WebRTC after ICE
    /// selects a pair, direct RTP during SDP application) re-attach it
    /// automatically, so no inbound packet — including the very first
    /// telephone-event (DTMF) — can slip through a late-attach window.
    fn ensure_observer(&self) {
        if self.observer_attached.swap(true, Ordering::SeqCst) {
            return;
        }
        self.pc.add_observer(self.tap.clone());
    }

    /// Ensure an idle video sender exists for a video m-line introduced by a
    /// re-INVITE, keeping its `SampleStreamSource` alive on this leg until
    /// [`Self::stop`] so rustrtc's `RtpSender` loop continues emitting periodic
    /// RTCP SR/RR and running sender interceptors.
    pub fn ensure_video_sender(&self, capability: &rustrtc::config::VideoCapability) -> Result<()> {
        if let Some(source) = ensure_video_sender_for_pc_with_source(&self.pc, capability)? {
            *self.idle_video_source.lock() = Some(source);
        }
        Ok(())
    }

    /// Attach the existing ingress observer to transports created by a later
    /// SDP update (notably a non-BUNDLE video transport added to an initially
    /// audio-only call). `RtpTransport::add_observer` is idempotent for the
    /// same observer, so transports that already existed are left with one
    /// registration while the new video transport starts feeding SSRC/PT
    /// tracking, recording, and statistics.
    pub fn refresh_observer(&self) {
        if self.observer_attached.load(Ordering::Acquire) {
            self.pc.add_observer(self.tap.clone());
        } else {
            self.ensure_observer();
        }
    }

    /// Create a leg from a simplified [`LegConfig`] (builds the
    /// [`RtcConfiguration`] internally). Prefer [`Self::from_rtc_config`] when
    /// you already have a fully-configured `RtcConfiguration`.
    pub fn new(
        id: impl Into<String>,
        cfg: &LegConfig,
        recorder_sender: Option<RecorderSender>,
    ) -> Result<Leg> {
        let leg = Self::from_rtc_config(
            id,
            build_rtc_config(cfg),
            cfg.codecs.clone(),
            cfg.comfort_noise,
            cfg.comfort_noise_level_db,
            cfg.relay_ready_timeout,
            recorder_sender,
        )?;
        leg.inband_dtmf.lock().mode = cfg.inband_dtmf;
        if cfg.quality_stats.enabled {
            leg.tap.enable_audio_packet_samples();
        }
        if cfg.volume_stats.enabled && let Some(session) = &cfg.call_id {
            leg.ingress_volume_config
                .get_or_init(|| (cfg.quality_stats.clone(), session.clone()));
        }
        leg.egress.set_volume_stats(
            cfg.volume_stats.enabled,
            cfg.quality_stats.clone(),
            cfg.call_id.as_ref().map(|session_id| (session_id.clone(), leg.id().to_string())),
        )?;
        // Inbound-RTP stall watcher: threshold arrives via LegConfig (0 =
        // disabled). Spawning here — after the tap/PC exist — keeps the
        // whole watcher lifecycle inside the leg (aborted on `stop`), and
        // `from_rtc_config` callers (existing tests) keep the watcher off.
        leg.ingress_stall_warn_secs.store(
            cfg.ingress_stall_warn_secs,
            std::sync::atomic::Ordering::Release,
        );
        if cfg.ingress_stall_warn_secs > 0 {
            let handle = crate::ingress_stall::spawn_ingress_watch(
                leg.id.to_string(),
                cfg.call_id.clone(),
                leg.pc.clone(),
                Arc::clone(&leg.tap),
                Arc::clone(&leg.rtcp_stats),
                leg.ingress_stall_tx.clone(),
                Duration::from_secs(cfg.ingress_stall_warn_secs),
                leg.ingress_stall_cancel.clone(),
                Arc::clone(&leg.rtp_timeout),
                Arc::clone(&leg.ingress_quiet_expected),
            );
            *leg.ingress_stall_task.lock() = Some(handle);
        }
        if cfg.quality_stats.enabled
            && let Some(session_id) = cfg.call_id.as_ref().filter(|id| !id.trim().is_empty())
        {
            *leg.quality_sampler.lock() = Some(crate::media_bridge::LegQualitySampler::start(
                &leg,
                session_id.clone(),
                cfg.quality_stats.clone(),
            ));
        }
        Self::start_packet_diagnostics(&leg, cfg);
        Ok(leg)
    }

    /// Subscribe to inbound-RTP stall edges (`stalled` / `resumed`) for this
    /// leg. The session forwards `stalled` edges to the CDR/RWI error path
    /// as `proxy.ingress_stalled` (once per leg).
    pub fn subscribe_ingress_stall(
        &self,
    ) -> broadcast::Receiver<crate::ingress_stall::IngressStallEvent> {
        self.ingress_stall_tx.subscribe()
    }

    /// Arm the session-side CDR forwarder for this leg. Returns `false` when
    /// a forwarder was already armed (multiple call phases call this); the
    /// loser skips spawning so each leg produces exactly one CDR edge.
    pub fn arm_ingress_stall_forwarder(&self) -> bool {
        !self
            .ingress_stall_forwarder_armed
            .swap(true, Ordering::AcqRel)
    }

    /// Tell the stall watcher that inbound silence is expected on this leg
    /// (hold) — see [`LegInner::ingress_quiet_expected`].
    pub fn set_ingress_quiet_expected(&self, expected: bool) {
        self.ingress_quiet_expected
            .store(expected, Ordering::Release);
    }

    pub fn id(&self) -> &LegId {
        &self.id
    }

    pub fn pc(&self) -> &PeerConnection {
        &self.pc
    }

    pub(crate) fn relay_ready_timeout(&self) -> Duration {
        self.relay_ready_timeout
            .unwrap_or(WEBRTC_RELAY_READY_TIMEOUT)
    }

    pub fn ingress_tap(&self) -> &Arc<IngressTap> {
        &self.tap
    }

    /// The negotiated leg profile, populated after the first successful SDP
    /// answer is applied.
    pub fn negotiated(&self) -> Option<NegotiatedLegProfile> {
        self.negotiated.lock().clone()
    }

    /// Audio `(payload_type -> CodecType)` map from this leg's SDP offer.
    /// Available as soon as an offer is created or received (before answer).
    pub fn offered_audio_pt_map(&self) -> std::collections::BTreeMap<u8, CodecType> {
        let Some(offer) = self.offer_description() else {
            return std::collections::BTreeMap::new();
        };
        offer
            .media_sections
            .iter()
            .filter(|section| section.kind == rustrtc::MediaKind::Audio)
            .flat_map(negotiate::MediaNegotiator::parse_rtp_map_from_section)
            .filter_map(|(pt, (codec, _, _))| codec.is_audio().then_some((pt, codec)))
            .collect()
    }

    /// Build a local description for hold/resume without re-offering unused audio codecs.
    pub fn negotiated_local_sdp(&self) -> Option<SessionDescription> {
        let mut local = self.pc.local_description()?;
        if let Some(profile) = self.negotiated()
            && let Some(codec) = &profile.audio
            && let Some(audio) = local.media_sections.iter_mut()
                .find(|section| section.kind == rustrtc::MediaKind::Audio && section.port != 0)
        {
            let mut payloads = profile.dtmf_pts();
            payloads.insert(codec.payload_type);
            audio.formats.retain(|pt| pt.parse::<u8>().is_ok_and(|pt| payloads.contains(&pt)));
            audio.attributes.retain(|attr| {
                if matches!(attr.key.as_str(), "rtpmap" | "fmtp" | "rtcp-fb")
                    && let Some(pt) = attr.value.as_deref().and_then(|v| v.split_whitespace().next())
                {
                    return pt == "*" || audio.formats.iter().any(|format| format == pt);
                }
                true
            });
        }
        Some(local)
    }

    /// Audio address this leg advertised in its local SDP (`addr:port` a
    /// remote peer would send media to), captured when the local description
    /// commits. Diagnostics anchor for media black-hole analysis.
    pub fn advertised_addr(&self) -> Option<String> {
        self.advertised_addr.lock().clone()
    }

    /// Audio address the remote peer advertised in its SDP (`addr:port`).
    pub fn peer_advertised_addr(&self) -> Option<String> {
        self.peer_advertised_addr.lock().clone()
    }

    /// Audio address egress is actually sent to. Direct RTP/SDES legs read
    /// the transport's live destination, which latching moves off the SDP
    /// address; WebRTC legs use the ICE selected pair.
    pub fn remote_media_addr(&self) -> Option<String> {
        match self.direct_audio_transport() {
            Some(transport) => Some(transport.ice_conn().remote_addr.read().to_string()),
            None => self
                .pc
                .ice_transport()
                .get_selected_pair()
                .map(|pair| pair.remote.address.to_string()),
        }
    }

    /// Plain RTP or SDES: direct UDP, where egress follows the latch.
    pub fn is_direct_rtp(&self) -> bool {
        matches!(
            TransportMode::of(self.pc.config()),
            TransportMode::Rtp | TransportMode::Srtp
        )
    }

    fn direct_audio_transport(&self) -> Option<Arc<rustrtc::transports::rtp::RtpTransport>> {
        if !self.is_direct_rtp() {
            return None;
        }
        rtp_transport_for_kind(&self.pc, rustrtc::MediaKind::Audio)
    }

    pub(crate) fn stats(&self) -> TapStats {
        self.tap.stats()
    }

    /// PCM already observed before encoding on this leg's egress.
    pub(crate) fn volume_summary(
        &self,
        window: Duration,
    ) -> Option<crate::volume_stats::VolumeSummary> {
        self.egress.volume_summary(window)
    }

    /// RTCP-derived quality (jitter / RTT / fraction lost) for this leg.
    pub(crate) fn rtcp_stats(&self) -> Arc<LegRtcpStats> {
        Arc::clone(&self.rtcp_stats)
    }

    pub fn subscribe_dtmf(&self) -> broadcast::Receiver<DtmfEvent> {
        self.tap.subscribe_dtmf()
    }

    /// Mark the leg as answered (remote peer accepted the call). Opens the
    /// relay gate so [`MediaBridge`] can activate the rewrite bridge.
    pub fn accept(&self) {
        self.gated.store(false, Ordering::Release);
    }

    /// Whether the leg has been answered yet.
    pub fn is_gated(&self) -> bool {
        self.gated.load(Ordering::Acquire)
    }

    // ── SDP ──────────────────────────────────────────────────────────────

    /// Prepare an offer without committing it as the local description.
    /// This lets SIP signaling obtain the peer's answer before moving the
    /// PeerConnection out of `Stable`.
    pub async fn prepare_offer(&self) -> Result<SessionDescription> {
        // rustrtc gathering pattern: first create_offer primes ICE gathering,
        // wait for candidates, then the second call includes them in the SDP.
        // RTP mode returns instantly; WebRTC/SRTP need the wait.
        let _ = self.pc.create_offer().await?;
        self.pc.wait_for_gathering_complete().await;
        let offer = self.pc.create_offer().await?;
        Ok(offer)
    }

    /// Create and commit an offer SDP (as UAC).
    pub async fn create_offer(&self) -> Result<String> {
        let offer = self.prepare_offer().await?;
        let mut sdp = offer.to_sdp_string();
        // rustrtc renders freshly added video transceivers as `m=video 0`
        // without `a=rtcp-mux` even under `RtcpMuxPolicy::Require` — while
        // BUNDLE groups the video m-line with a muxed audio one. Browser
        // peers reject such an answer (`rtcp-mux must be enabled when BUNDLE
        // is enabled`) → JsSIP replies 500. When this leg advertises video,
        // finalize the m-line through the same renegotiation seam the rest
        // of the session uses (port placeholder + mux posture restore).
        if let Some(caps) = self
            .pc
            .config()
            .media_capabilities
            .as_ref()
            .map(|caps| caps.video.as_slice())
            .filter(|caps| !caps.is_empty())
        {
            sdp = negotiate::MediaNegotiator::rewrite_video_capabilities(
                SdpType::Offer,
                &sdp,
                caps,
            )?;
        }
        let offer = SessionDescription::parse(SdpType::Offer, &sdp)?;
        let sdp = set_local(&self.pc, offer)?;
        if let Some(desc) = self.pc.local_description()
            && let Some(addr) = advertised_audio_addr(&desc)
        {
            *self.advertised_addr.lock() = Some(addr);
        }
        debug!(
            session_id = %self.pc.config().label.as_deref().unwrap_or_default(),
            leg = %self.id,
            sdp_bytes = sdp.len(),
            transport = ?TransportMode::of(self.pc.config()),
            "leg SDP offer created",
        );
        Ok(sdp)
    }

    /// Apply the peer's SDP. Answers update the negotiated RTP profile.
    /// Offers leave the local answer to prepare_answer and commit_local_answer.
    pub async fn apply_remote_sdp(&self, remote: &str, sdp_type: SdpType) -> Result<()> {
        let video_mline = SessionDescription::parse(sdp_type, remote).ok().and_then(|desc| {
            desc.media_sections
                .iter()
                .find(|section| section.kind == rustrtc::MediaKind::Video)
                .map(|section| {
                    format!(
                        "port={} dir={:?} fmts={:?}",
                        section.port, section.direction, section.formats
                    )
                })
        });
        debug!(
            session_id = %self.pc.config().label.as_deref().unwrap_or_default(),
            leg = %self.id,
            sdp_type = ?sdp_type,
            sdp_bytes = remote.len(),
            transport = ?TransportMode::of(self.pc.config()),
            video_mline = ?video_mline,
            "leg SDP applied",
        );
        // RFC 9429 §9.3 shim: legacy full-ICE offers without `a=rtcp-mux`
        // are normalized before validation (see negotiate::normalize_mux_for_full_ice).
        let remote = normalize_mux_for_full_ice(remote);
        let desc = SessionDescription::parse(sdp_type, &remote)?;
        if let Some(addr) = advertised_audio_addr(&desc) {
            *self.peer_advertised_addr.lock() = Some(addr);
        }
        // Keep rustrtc's large negotiation future off the nested SIP call stack.
        Box::pin(self.pc.set_remote_description(desc)).await?;
        // Direct RTP has a transport now; WebRTC may still be waiting for ICE.
        // Attach immediately when the transport object becomes available.
        self.ensure_observer();

        // RTP-mode transports bind to the SDP-declared media address, which a
        // NAT'd peer cannot receive on (its SDP carries a private/reflexive
        // address). Honor the leg's latching config so egress follows the
        // observed packet source instead (symmetric RTP) — SDES legs are
        // direct UDP like plain RTP and their SRTP packets keep the clear
        // RTP header, so latching works identically there. WebRTC legs
        // resolve their address via ICE and are excluded.
        if TransportMode::of(self.pc.config()) != TransportMode::WebRtc
            && self.pc.config().enable_latching
        {
            for transceiver in self.pc.get_transceivers() {
                if let Some(sender) = transceiver.sender()
                    && let Some(transport) = sender.transport()
                {
                    transport.ice_conn().enable_latch_on_rtp();
                }
            }
        }

        if sdp_type != SdpType::Offer {
            self.sync_answer_profile(&remote, &remote).await?;
        }
        Ok(())
    }

    /// Build a draft answer to the applied remote offer, ready for editing.
    pub async fn prepare_answer(&self) -> Result<SessionDescription> {
        // The first create_answer starts ICE gathering. The second includes its candidates.
        let _ = self.pc.create_answer().await?;
        self.pc.wait_for_gathering_complete().await;
        Ok(self.pc.create_answer().await?)
    }

    fn offer_description(&self) -> Option<SessionDescription> {
        self.pc
            .local_description()
            .filter(|description| description.sdp_type == SdpType::Offer)
            .or_else(|| {
                self.pc
                    .remote_description()
                    .filter(|description| description.sdp_type == SdpType::Offer)
            })
    }

    /// Sync the sender's codec/PT to the negotiated answer. The profile is
    /// extracted from the answer SDP: the local answer we just produced
    /// (as UAS), or the remote answer we applied (as UAC).
    async fn sync_answer_profile(&self, answer: &str, remote: &str) -> Result<()> {
        let profile = negotiate::MediaNegotiator::extract_leg_profile_with_offer(
            answer,
            self.offer_description().as_ref(),
        );

        self.sync_negotiated_profile(&profile).await?;

        let remote_dtmf_pts: Vec<u8> = negotiate::MediaNegotiator::extract_dtmf_codecs(&remote)
            .iter()
            .map(|c| c.payload_type)
            .collect();
        if !remote_dtmf_pts.is_empty() {
            let mut all_pts: Vec<u8> = profile.dtmf_pts().into_iter().collect();
            all_pts.extend(remote_dtmf_pts);
            all_pts.sort();
            all_pts.dedup();
            self.tap.set_dtmf_payload_types(all_pts);
        }

        Ok(())
    }

    /// Convenience: apply a remote offer and produce an answer.
    pub async fn answer(&self, remote_offer: &str) -> Result<String> {
        self.apply_remote_sdp(remote_offer, SdpType::Offer).await?;
        let answer = self.prepare_answer().await?;
        self.commit_local_answer(&answer.to_sdp_string(), SdpType::Answer).await
    }

    async fn sync_negotiated_profile(&self, profile: &NegotiatedLegProfile) -> Result<()> {
        // Keep the destination audio and telephone-event payload types in sync
        // with the negotiated answer. The DTMF clock follows the audio clock.
        if let Some(audio) = &profile.audio {
            let dtmf_payload_type = profile.dtmf.as_ref().map(|dtmf| dtmf.payload_type);
            let previous = self.negotiated.lock().as_ref().and_then(|profile| {
                profile.audio.as_ref().map(|audio| {
                    (
                        audio.codec,
                        audio.payload_type,
                        audio.clock_rate,
                        profile.dtmf.as_ref().map(|dtmf| dtmf.payload_type),
                    )
                })
            });
            let next = (
                audio.codec,
                audio.payload_type,
                audio.clock_rate,
                dtmf_payload_type,
            );
            if previous != Some(next) {
                self.egress
                    .update_codec(EgressCodec {
                        codec: audio.codec,
                        payload_type: audio.payload_type,
                        clock_rate: audio.clock_rate,
                        dtmf_payload_type,
                        comfort_noise: self.comfort_noise,
                        comfort_noise_level_db: self.comfort_noise_level_db,
                    })
                    .await?;
            }
            sync_sender_codec(
                &self.pc,
                audio.payload_type,
                audio.to_codec_info().codec_name(),
                audio.clock_rate,
                audio.channels,
            );
        }

        *self.negotiated.lock() = Some(profile.clone());
        self.tap.set_recording_profile(profile.clone());
        // DTMF telephone-event payload types → tap. Listen on ALL negotiated
        // telephone-event PTs (a WebRTC peer may send DTMF on any of them, e.g.
        // the 8 kHz PT for browsers), not just the single preferred `dtmf`.
        let dtmf_pts: Vec<u8> = profile.dtmf_pts().into_iter().collect();
        self.tap.set_dtmf_payload_types(dtmf_pts);
        // Recording audio allowlist → tap. A re-INVITE that changes the codec
        // changes the payload type on the wire; without re-syncing the tap's
        // allowlist every post-renegotiation audio packet would be excluded
        // from the call recording (both directions).
        //
        // Never replace a populated allowlist with an empty one: an SDP answer
        // that fails audio codec extraction would otherwise wipe the offer-time
        // PTs and silently drop every packet from the recorder (empty WAV).
        let mut audio_pts: Vec<u8> = profile.audio.iter().map(|a| a.payload_type).collect();
        audio_pts.retain(|pt| !profile.dtmf_pts().contains(pt));
        if audio_pts.is_empty() {
            tracing::warn!(
                leg = %self.id,
                "negotiated profile has no audio PTs; keeping prior recording allowlist"
            );
        } else {
            self.tap.set_audio_payload_types(audio_pts);
        }
        // Sync the outbound DTMF send state so RFC 2833 packets use the
        // negotiated telephone-event payload type and clock rate.
        let mut dtmf = self.dtmf_send.lock();
        dtmf.dtmf_pt = profile.dtmf.as_ref().map(|d| d.payload_type);
        dtmf.dtmf_clock_rate = profile.dtmf.as_ref().map(|d| d.clock_rate).unwrap_or(8000);
        drop(dtmf);
        // Shared analysis tap policy: start/stop/swap the audio analysers
        // (in-band DTMF) for this profile (every SDP apply — including
        // re-INVITEs — lands here).
        self.apply_analysis_policy(profile);
        Ok(())
    }

    /// Update the leg's in-band DTMF policy (e.g. arming once the call is
    /// accepted) and re-evaluate the analysis tap against the current
    /// negotiated profile, if any.
    pub fn set_inband_dtmf_mode(&self, mode: InbandDtmfMode) {
        self.inband_dtmf.lock().mode = mode;
        if let Some(profile) = self.negotiated() {
            self.apply_analysis_policy(&profile);
        }
    }

    /// Resolve the leg's shared analysis tap against the freshly negotiated
    /// profile. The tap exists only while at least one analyser wants ingress
    /// audio — a leg using RFC 2833 without in-band detection runs with no
    /// observer and no decode task at all:
    ///
    /// - **in-band DTMF** (`Auto`/`on`/`off` policy): `Auto` wants detection
    ///   exactly when NO telephone-event was negotiated; `on` always (with
    ///   audio); `off` never.
    ///
    /// A codec change (PT or clock) rebuilds the tap: the DTMF sink restarts
    /// (same as the old dedicated-tap behaviour). An unwanted tap
    /// is dropped synchronously (`Drop` deactivates its observer and cancels
    /// the decode task).
    fn apply_analysis_policy(&self, profile: &NegotiatedLegProfile) {
        let codec_key = profile
            .audio
            .as_ref()
            .map(|a| (a.payload_type, a.clock_rate));
        let session_id = self.pc.config().label.as_deref().unwrap_or_default();

        // Lock order everywhere: analysis → inband_dtmf.
        let mut analysis = self.analysis.lock();
        let mut dtmf_state = self.inband_dtmf.lock();
        let mode = dtmf_state.mode;
        let want_dtmf = match mode {
            InbandDtmfMode::Off => false,
            InbandDtmfMode::Auto => {
                profile.audio.is_some() && profile.dtmf_pts().is_empty()
            }
            InbandDtmfMode::AlwaysOn => profile.audio.is_some(),
        };

        // Same codec as the running tap: preserve DTMF state unless its
        // detection policy changed.
        if analysis.tap.is_some() && codec_key.is_some() && analysis.key == codec_key {
            let dtmf_changed = analysis.dtmf_sink != want_dtmf;
            {
                let tap = analysis.tap.as_ref().expect("tap checked above");
                if dtmf_changed {
                    if want_dtmf {
                        let audio = profile.audio.as_ref().expect("want_dtmf implies audio");
                        tap.add_sink(inband_dtmf::make_sink(
                            audio.codec.samplerate(),
                            self.tap.dtmf_event_sender(),
                            self.id.clone(),
                        ));
                        dtmf_state.generation += 1;
                        dtmf_state.key = codec_key;
                        debug!(
                            session_id = %session_id,
                            leg = %self.id, mode = ?mode,
                            "in-band DTMF detection started",
                        );
                    } else {
                        tap.remove_sink(AnalysisSinkKind::InbandDtmf);
                        dtmf_state.key = None;
                        debug!(
                            session_id = %session_id,
                            leg = %self.id, mode = ?mode,
                            "in-band DTMF detection stopped",
                        );
                    }
                }
            }
            analysis.dtmf_sink = want_dtmf;
            if analysis.dtmf_sink {
                return;
            }
            // Last sink gone → tear the tap down entirely.
            analysis.tap.take();
            analysis.key = None;
            return;
        }

        // Codec changed (or no tap yet): full rebuild with the wanted sinks.
        let mut sinks: Vec<(AnalysisSinkKind, Box<dyn PcmBlockSink>)> = Vec::new();
        if want_dtmf {
            let audio = profile.audio.as_ref().expect("want_dtmf implies audio");
            sinks.push(inband_dtmf::make_sink(
                audio.codec.samplerate(),
                self.tap.dtmf_event_sender(),
                self.id.clone(),
            ));
        }
        if sinks.is_empty() {
            if analysis.tap.take().is_some() {
                debug!(
                    session_id = %session_id,
                    leg = %self.id, mode = ?mode,
                    "audio analysis tap stopped",
                );
            }
            analysis.key = None;
            analysis.dtmf_sink = false;
            dtmf_state.key = None;
            return;
        }

        let Some(audio) = profile.audio.as_ref() else {
            return;
        };
        match PcmAnalysisTap::attach(&self.pc, profile, self.id.clone(), sinks) {
            Ok(tap) => {
                debug!(
                    session_id = %session_id,
                    leg = %self.id,
                    codec = ?audio.codec,
                    payload_type = audio.payload_type,
                    clock_rate = audio.clock_rate,
                    dtmf = want_dtmf,
                    "audio analysis tap started",
                );
                if want_dtmf {
                    dtmf_state.generation += 1;
                }
                dtmf_state.key = if want_dtmf { codec_key } else { None };
                analysis.key = codec_key;
                analysis.dtmf_sink = want_dtmf;
                analysis.tap = Some(tap);
            }
            Err(error) => {
                // Drop the stale tap too: it would decode the new codec's
                // packets with the old decoder (garbage → phantom digits).
                analysis.tap.take();
                analysis.key = None;
                analysis.dtmf_sink = false;
                dtmf_state.key = None;
                tracing::warn!(
                    session_id = %session_id,
                    leg = %self.id, %error,
                    "audio analysis tap attach failed",
                );
            }
        }
    }

    /// Whether the in-band audio DTMF detector is currently running on this
    /// leg (diagnostics / tests).
    pub fn inband_dtmf_active(&self) -> bool {
        self.analysis.lock().dtmf_sink
    }

    /// How many times the in-band DTMF sink was (re)created on this leg.
    /// Increments on every codec change; a stable value across re-INVITEs
    /// means the same sink kept running.
    pub fn inband_dtmf_generation(&self) -> u64 {
        self.inband_dtmf.lock().generation
    }

    /// Commit the SIP answer after codec and direction selection, then use it for RTP.
    pub async fn commit_local_answer(&self, sdp: &str, kind: SdpType) -> Result<String> {
        let answer = set_local(&self.pc, SessionDescription::parse(kind, sdp)?)?;
        if let Some(desc) = self.pc.local_description()
            && let Some(addr) = advertised_audio_addr(&desc)
        {
            *self.advertised_addr.lock() = Some(addr);
        }
        self.refresh_observer();
        let remote = self.pc.remote_description().map(|desc| desc.to_sdp_string()).unwrap_or_default();
        self.sync_answer_profile(&answer, &remote).await?;
        Ok(answer)
    }

    /// Update the leg's negotiated profile and sender from an SDP built outside
    /// [`Self::answer`], including peer-selected initial answers and
    /// re-INVITEs. Keeps `MediaBridge::bridge()` and egress in sync with the
    /// SDP returned to the remote peer.
    pub async fn apply_profile_from_sdp(&self, sdp: &str) -> Result<()> {
        let profile = negotiate::MediaNegotiator::extract_leg_profile_with_offer(
            sdp,
            self.offer_description().as_ref(),
        );
        self.sync_negotiated_profile(&profile).await
    }

    /// Stable sender SSRC shared by playback, transcoding, and relay.
    pub fn outbound_audio_ssrc(&self) -> u32 {
        sender_ssrc_for_kind(&self.pc, rustrtc::MediaKind::Audio)
    }

    // ── Egress control ───────────────────────────────────────────────────

    /// Whether the leg's egress source is the fast-path relay (vs the paced
    /// egress pipeline: silence / media / transcode).
    pub fn egress_is_relay(&self) -> bool {
        self.relay_from.lock().is_some()
    }

    /// Switch the egress source. [`EgressSource::RewriteRelay`] is routed to
    /// the PC's rewrite bridge (transport-level, ICE exclusively owned); all
    /// other sources go to the always-alive [`EgressPipeline`].
    pub async fn set_egress_source(&self, source: EgressSource) -> Result<()> {
        self.set_egress_source_with_ingress(source, None).await
    }

    pub(crate) async fn set_egress_source_with_ingress(
        &self,
        source: EgressSource,
        input_leg: Option<&LegInner>,
    ) -> Result<()> {
        let kind = match &source {
            EgressSource::RewriteRelay { .. } => "relay",
            EgressSource::Silence => "silence",
            EgressSource::Media { .. } => "media",
            EgressSource::TranscodePeer { .. } => "transcode_peer",
            EgressSource::Inject { .. } => "inject",
        };
        tracing::debug!(
            session_id = %self.pc.config().label.as_deref().unwrap_or_default(),
            leg = %self.id, source = kind, "leg egress source switch"
        );
        if let Some(previous) = self.relay_arm_task.lock().take() {
            previous.abort();
        }
        // Release the relay when changing its peer or switching to paced
        // output. A same-peer rearm keeps the old route until the replacement
        // transports are ready. Clones share their PeerConnection's config.
        {
            let mut relay_from = self.relay_from.lock();
            if let Some(peer) = relay_from.take()
                && !matches!(&source, EgressSource::RewriteRelay { peer_pc, .. }
                    if std::ptr::eq(peer.config(), peer_pc.config()))
            {
                peer.clear_rtp_rewrite_bridge_into(&self.pc);
            }
            if let EgressSource::RewriteRelay { peer_pc, .. } = &source {
                *relay_from = Some(peer_pc.clone());
            }
        }

        match source {
            // Switching TO RewriteRelay: arm the peer's rewrite bridge onto
            // this leg's wire (the peer's ingress relayed to this PC).
            EgressSource::RewriteRelay {
                peer_pc,
                options,
                routes,
                on_arm_failed,
            } => {
                // The rewrite bridge needs the exact per-kind sender
                // transports, not merely PeerConnection's primary transport.
                // In WebRTC mode the primary transport is created by
                // start_dtls(), while sender.transport() is assigned later by
                // setup_srtp() after DTLS/SRTP completes.
                //
                // Exception: a WebRTC peer's SRTP transport only exists after
                // the remote has received our answer (200 OK) and completed
                // DTLS. Waiting on it here synchronously deadlocks call setup
                // (the 200 OK is sent only after this function returns), so
                // defer the arming to a background task and return
                // immediately. Direct RTP/SDES sockets are already bound after
                // SDP application, so awaiting `wait_for_connected()` only
                // yields until rustrtc's transport loop finishes attaching the
                // keyed sender transport.
                // Park and clear paced output before enabling the direct relay.
                self.egress
                    .set_source(EgressSource::RewriteRelay {
                        peer_pc: peer_pc.clone(),
                        options,
                        routes: routes.clone(),
                        on_arm_failed: on_arm_failed.clone(),
                    })
                    .await?;
                let timelines = own_timelines(&self.pc);
                let has_webrtc_peer = TransportMode::of(self.pc.config()) == TransportMode::WebRtc
                    || TransportMode::of(peer_pc.config()) == TransportMode::WebRtc;
                let ready_timeout = self.relay_ready_timeout();
                if has_webrtc_peer {
                    let pc = self.pc.clone();
                    let leg_id = self.id.clone();
                    let handle = crate::spawn_inherited(async move {
                        if let Err(error) = wait_and_arm_rewrite_relay(
                            &leg_id,
                            ready_timeout,
                            &peer_pc,
                            &pc,
                            options,
                            &routes,
                            timelines,
                        )
                        .await
                        {
                            tracing::warn!(
                                session_id = %pc.config().label.as_deref().unwrap_or_default(),
                                leg = %leg_id, %error, "fast-path relay arming failed"
                            );
                            if let Some(cb) = on_arm_failed.as_ref() {
                                cb();
                            }
                        }
                    });
                    *self.relay_arm_task.lock() = Some(handle);
                } else {
                    wait_and_arm_rewrite_relay(
                        &self.id,
                        ready_timeout.min(DIRECT_RELAY_READY_TIMEOUT),
                        &peer_pc,
                        &self.pc,
                        options,
                        &routes,
                        timelines,
                    )
                    .await?;
                }
                Ok(())
            }
            // Paced source: the relay into this leg was removed above (the
            // peer's packets go back to its own receivers, e.g. for
            // transcoding), and the paced output continues this leg's
            // outbound timeline. This leg's audio relayed to the peer is the
            // peer's source, left alone: the peer keeps hearing this leg.
            source => {
                // Forward to the pipeline. For RewriteRelay the pacing loop
                // parks (tick skipped); for everything else it produces
                // frames. The input leg's ingress volume sampler rides along
                // so the paced PCM window observes the ingressing audio.
                let ingress = input_leg.and_then(|leg| {
                    let (config, session) = leg.ingress_volume_config.get()?;
                    Some(crate::volume_stats::VolumeSampler::ingress(
                        config.clone(),
                        (session.clone(), leg.id.to_string()),
                    ))
                });
                self.egress
                    .set_source_with_ingress(source, ingress)
                    .await
            }
        }
    }

    /// Subscribe to decoded ingress audio without depending on bridge slots.
    pub fn pcm_stream(&self, cancel: tokio_util::sync::CancellationToken) -> Result<crate::app_ingress::LegPcmStream> {
        let profile = self.negotiated().ok_or_else(|| anyhow!("Leg {} has no negotiated profile", self.id))?;
        crate::app_ingress::LegPcmStream::attach(self.pc(), profile, self.id.clone(), cancel)
    }

    /// Snapshot endpoint quality independently of bridge membership.
    pub fn quality_report(&self, side: &'static str) -> crate::leg_stats::LegQualityReport {
        let tap = self.stats();
        let rtcp = self.rtcp_stats().snapshot();
        let remote_addr = self.remote_media_addr();
        crate::leg_stats::LegQualityReport {
            side,
            leg_id: self.id.to_string(),
            egress_mode: Some(if self.egress_is_relay() {
                crate::media_health::MediaEgressMode::DirectRtpForwarding
            } else {
                crate::media_health::MediaEgressMode::PcmPacing
            }),
            packet_diagnostics: self.packet_diagnostic_snapshot(),
            pcm_egress: self.egress.recorded_volume().map(|volume| crate::leg_stats::PcmEgressWindow {
                leg_id: self.id.to_string(),
                egress_mode: crate::media_health::MediaEgressMode::PcmPacing,
                volume,
            }),
            codec: self.negotiated().and_then(|p| p.audio.map(|c| format!("{:?}", c.codec))),
            ingress_packets: tap.ingress_packets,
            egress_packets: tap.egress_packets,
            unknown_pt_packets: (tap.unknown_pt_packets > 0).then_some(tap.unknown_pt_packets),
            unknown_pt: (tap.unknown_pt > 0).then_some(tap.unknown_pt),
            unknown_pt_ssrc: (tap.unknown_pt_ssrc != 0).then_some(tap.unknown_pt_ssrc as u32),
            negotiated_pts: (!tap.negotiated_pts.is_empty()).then_some(tap.negotiated_pts.clone()),
            transport_rx_packets: self.pc().received_rtp_packets(),
            jitter_us: rtcp.jitter_us,
            rtt_us: rtcp.rtt_us,
            loss_pct: rtcp.loss_pct(),
            // Receiver-reported cumulative lost: the remote's own account of
            // our transmitted stream. Filled cross-leg by the session's
            // record_snapshot.
            rtcp_packets_lost: rtcp.packets_lost,
            relay_drop: None,
            advertised_addr: self.advertised_addr(),
            peer_advertised_addr: self.peer_advertised_addr(),
            remote_addr,
        }
    }

    /// Play a media source (IVR greeting / hold music / announcement).
    /// `on_end` fires when playback stops: `false` on natural EOF (after a
    /// short silence tail that lets in-flight frames reach the remote), `true`
    /// when interrupted (source switched away or leg stopped).
    pub async fn play(
        &self,
        audio: Box<dyn crate::audio_source::AudioSource>,
        loop_playback: bool,
        on_end: Option<crate::egress::EgressEndCallback>,
    ) -> Result<()> {
        self.set_egress_source(EgressSource::Media {
            audio,
            loop_playback,
            on_end,
        })
        .await
    }

    /// Play independently of bridge membership, with completion notification.
    pub async fn play_media(
        self: &Arc<Self>,
        audio: Box<dyn crate::audio_source::AudioSource>,
        loop_playback: bool,
    ) -> Result<PlaybackHandle> {
        self.pause_rtp_timeout();
        let peer = Arc::downgrade(self);
        let (handle, done_tx) = PlaybackHandle::new();
        let done_tx = Mutex::new(Some(done_tx));
        let on_end = Arc::new(move |interrupted| {
            if let Some(peer) = peer.upgrade() { peer.resume_rtp_timeout(); }
            if let Some(tx) = done_tx.lock().take() {
                let _ = tx.send(PlaybackResult { interrupted });
            }
        });
        if let Err(error) = self.play(audio, loop_playback, Some(on_end.clone())).await {
            on_end(true);
            return Err(error);
        }
        Ok(handle)
    }

    /// Replace the current egress source with silence, reporting any active
    /// playback as interrupted. Do not call before selecting another source
    /// or bridging: the replacement itself already stops playback.
    pub async fn stop_playback(&self) -> Result<()> {
        self.set_egress_source(EgressSource::Silence).await
    }

    /// Put the leg on hold: play hold music (looping) or silence.
    /// Send RTP DTMF digits (RFC 2833 / RFC 4733 telephone-event) to the leg's
    /// remote peer via the egress sender.
    ///
    /// Each digit is sent as a start packet (E bit clear, duration 0) followed
    /// by an end packet (E bit set, duration 160 = 20 ms @ 8 kHz). The packets
    /// are stamped with the negotiated telephone-event payload type (not the
    /// audio codec PT) and use the leg's audio sender SSRC so the remote maps
    /// them onto the correct stream.
    ///
    /// The packets are control packets on the leg's outbound timeline: the
    /// timeline assigns their wire sequence numbers, so an event injected
    /// while peer audio is being relayed (or a prompt is playing) continues
    /// the SAME sequence space the receiver already follows instead of
    /// restarting at 0 next to the relayed stream, and the relay re-anchors
    /// after it rather than reusing those numbers. The timestamp follows the
    /// last injected event or the leg's current media timestamp, whichever is
    /// later. Digits that are not valid DTMF characters are skipped. A no-op
    /// (Ok) before the leg has negotiated a telephone-event codec.
    pub async fn send_dtmf(&self, digits: &str) -> Result<()> {
        let Some(sender) = audio_rtp_sender(&self.pc) else {
            return Err(anyhow!("leg {} has no audio sender yet", self.id));
        };
        let Some(dtmf_pt) = self.dtmf_send.lock().dtmf_pt else {
            return Ok(()); // no negotiated telephone-event codec
        };
        let timeline = sender.timeline();
        let ssrc = sender.ssrc();

        let mut digits_sent = 0usize;
        for c in digits.chars() {
            let Some(code) = crate::telephone_event::dtmf_char_to_code(c) else {
                continue;
            };
            let (ts, duration) = {
                let mut state = self.dtmf_send.lock();
                let media = timeline.timestamp();
                // Keep the end of the last injected event unless the leg's
                // media has already moved past it.
                let ts = state
                    .next_timestamp
                    .filter(|event| event.wrapping_sub(media) < 0x8000_0000)
                    .unwrap_or(media);
                let duration = dtmf_event_duration_for_clock(state.dtmf_clock_rate);
                state.next_timestamp = Some(ts.wrapping_add(u32::from(duration)));
                (ts, duration)
            };

            // Start packet: E=0, duration=0.
            let start = RtpPacket::new(
                RtpHeader::new(dtmf_pt, 0, ts, ssrc),
                crate::telephone_event::telephone_event_payload(code, false, 0),
            );
            crate::egress::send_control_packet(&sender, start).await?;
            // End packet: E=1, duration = total event length (20 ms in the
            // negotiated telephone-event clock units).
            let end = RtpPacket::new(
                RtpHeader::new(dtmf_pt, 0, ts, ssrc),
                crate::telephone_event::telephone_event_payload(code, true, duration),
            );
            crate::egress::send_control_packet(&sender, end).await?;
            digits_sent += 1;
        }
        debug!(leg = %self.id, digits_sent, "send_dtmf: RFC 2833 telephone-events sent");
        Ok(())
    }

    // ── RTP inactivity timeout ────────────────────────────────────────────

    /// Shared timeout state for media monitoring and diagnostics.
    pub fn rtp_timeout_state(&self) -> Arc<RtpTimeoutState> {
        self.rtp_timeout.clone()
    }

    /// Arm the RTP inactivity timeout. Returns a `oneshot::Receiver` that fires
    /// (`Ok(())`) when no ingress packet arrives within `duration`. Disarming
    /// drops the sender → the receiver gets `Err(Canceled)`.
    ///
    /// The caller should re-arm (with a fresh receiver) on resume to restart
    /// the countdown. Idempotent.
    pub fn arm_rtp_timeout(&self, duration: Duration) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        let state = &self.rtp_timeout;
        state.active.store(true, Ordering::Release);
        state
            .duration_ms
            .store(duration.as_millis() as u64, Ordering::Relaxed);
        *state.armed_at.lock() = Some(Instant::now());
        *state.fire_tx.lock() = Some(tx);
        state.armed.notify_one();
        rx
    }

    /// Pause the timeout (e.g. during hold). The monitor task keeps ticking but
    /// does not fire while paused.
    pub fn pause_rtp_timeout(&self) {
        self.rtp_timeout.active.store(false, Ordering::Release);
    }

    /// Resume the timeout. Restarts the countdown from now.
    pub fn resume_rtp_timeout(&self) {
        let state = &self.rtp_timeout;
        state.active.store(true, Ordering::Release);
        *state.armed_at.lock() = Some(Instant::now());
        state.armed.notify_one();
    }

    /// Set the app-level suppression flag. When `true` the monitor never fires
    /// regardless of `active`; used while an app drives the session or during a
    /// blind transfer (both periods where a leg may legitimately stay silent).
    pub fn set_app_paused(&self, paused: bool) {
        self.rtp_timeout.app_paused.store(paused, Ordering::Release);
    }

    /// Disarm the timeout. Drops the fire sender → a pending receiver gets
    /// `Err(Canceled)`.
    pub fn disarm_rtp_timeout(&self) {
        let state = &self.rtp_timeout;
        state.active.store(false, Ordering::Release);
        *state.armed_at.lock() = None;
        *state.fire_tx.lock() = None;
    }

    /// Report expiry from the bridge's RTP monitor.
    pub(crate) fn fire_rtp_timeout(&self) {
        let state = &self.rtp_timeout;
        state.active.store(false, Ordering::Release);
        *state.armed_at.lock() = None;
        if let Some(tx) = state.fire_tx.lock().take() { let _ = tx.send(()); }
    }

    /// Archive actual PCM through the terminal call boundary before its CDR is read.
    pub async fn finalize_volume(&self) -> Result<()> {
        self.egress.finalize_volume().await
    }

    pub(crate) fn audio_transport_observation(&self) -> (u64, Option<u32>) {
        if let Some(observation) = *self.terminal_audio_observation.lock() {
            return observation;
        }
        let transceivers = self.pc.get_transceivers();
        let sent = transceivers.iter()
            .filter(|t| t.kind() == rustrtc::MediaKind::Audio)
            .filter_map(|t| t.sender())
            .map(|sender| sender.packets_sent() as u64)
            .sum();
        let received_ssrc = transceivers.iter()
            .find(|t| t.kind() == rustrtc::MediaKind::Audio)
            .and_then(|t| t.receiver())
            .map(|receiver| receiver.ssrc());
        (sent, received_ssrc)
    }

    pub(crate) fn owns_quality_sampler(&self) -> bool {
        self.quality_sampler.lock().is_some()
    }

    /// Stop the leg: cancel the egress pipeline and close the PeerConnection.
    /// Synchronous — safe to call from `Drop` (rustrtc close path has no
    /// tokio::spawn).
    pub fn stop(&self) {
        let observation = self.audio_transport_observation();
        self.terminal_audio_observation.lock().get_or_insert(observation);
        if let Some(owner) = self.quality_sampler.lock().as_mut() {
            owner.finish(self);
        }
        if let Some(state) = self.packet_diagnostics.lock().as_mut() {
            state.finish(self);
        }
        self.disarm_rtp_timeout();
        self.egress.stop();
        self.idle_video_source.lock().take();
        // Tear the shared analysis tap down synchronously (Drop cancels its
        // decode task and deactivates the packet observer).
        {
            let mut analysis = self.analysis.lock();
            analysis.tap.take();
            analysis.key = None;
            analysis.dtmf_sink = false;
            self.inband_dtmf.lock().key = None;
        }
        self.ingress_stall_cancel.cancel();
        if let Some(handle) = self.ingress_stall_task.lock().take() {
            handle.abort();
        }
        if let Some(handle) = self.observer_task.lock().take() {
            handle.abort();
        }
        if let Some(handle) = self.relay_arm_task.lock().take() {
            handle.abort();
        }
        if let Some(peer) = self.relay_from.lock().take() {
            peer.clear_rtp_rewrite_bridge_into(&self.pc);
        }
        for handle in self.rtcp_listener_tasks.lock().drain(..) {
            handle.abort();
        }
        // Break the cross-leg RTP rewrite-bridge cycle BEFORE closing: in the
        // relay fastpath, leg A's transport holds a RewriteBridge whose
        // `target` is leg B's RtpTransport (and vice versa). rustrtc's
        // `PeerConnection::close` does not clear the bridge, so without this
        // the two `Arc<RtpTransport>`s keep each other alive forever and both
        // PeerConnections leak (~16KB per call in the mediaproxy=all path).
        self.pc.clear_rtp_rewrite_bridge();
        self.pc.close();
    }
}

impl Drop for LegInner {
    fn drop(&mut self) {
        self.stop();
    }
}

// ── helpers ──────────────────────────────────────────────────────────────

fn rtp_transport_for_kind(
    pc: &PeerConnection,
    kind: rustrtc::MediaKind,
) -> Option<Arc<rustrtc::transports::rtp::RtpTransport>> {
    pc.get_transceivers()
        .into_iter()
        .filter(|transceiver| transceiver.kind() == kind)
        .find_map(|transceiver| transceiver.sender().and_then(|sender| sender.transport()))
}

fn has_sender_for_kind(pc: &PeerConnection, kind: rustrtc::MediaKind) -> bool {
    pc.get_transceivers()
        .into_iter()
        .any(|transceiver| transceiver.kind() == kind && transceiver.sender().is_some())
}

/// A leg's outbound timelines (one per sender SSRC), handed to the relay
/// writing into it so relayed packets continue the same sequence/timestamp
/// space as the leg's own output.
fn own_timelines(pc: &PeerConnection) -> Vec<Arc<rustrtc::rtp_timeline::OutboundTimeline>> {
    pc.get_transceivers()
        .into_iter()
        .filter_map(|transceiver| transceiver.sender())
        .map(|sender| sender.timeline())
        .collect()
}

/// Default max wait for a WebRTC peer's ICE+DTLS before degrading the fast-path
/// relay to transcoding. Overridable per-call via `[media]
/// relay_ready_timeout_secs` (`RtpConfig::relay_ready_timeout_secs`).
const WEBRTC_RELAY_READY_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound for the synchronous direct-RTP/SDES transport wait so raising
/// WebRTC's `relay_ready_timeout_secs` (e.g. 25s) never stalls a SIP session
/// task on a broken non-WebRTC leg.
const DIRECT_RELAY_READY_TIMEOUT: Duration = Duration::from_secs(2);

async fn wait_and_arm_rewrite_relay(
    leg: &LegId,
    ready_timeout: Duration,
    source_pc: &PeerConnection,
    destination_pc: &PeerConnection,
    options: rustrtc::RtpRewriteBridgeOptions,
    routes: &[(rustrtc::MediaKind, Vec<rustrtc::RtpRewriteRule>)],
    timelines: Vec<Arc<rustrtc::rtp_timeline::OutboundTimeline>>,
) -> Result<()> {
    let arm_started = std::time::Instant::now();

    // Upfront fail-fast: never wait if either leg has no sender configured for
    // a requested route.
    for (kind, _) in routes {
        if !has_sender_for_kind(source_pc, *kind) {
            return Err(anyhow!("source {:?} sender missing", kind));
        }
        if !has_sender_for_kind(destination_pc, *kind) {
            return Err(anyhow!("destination {:?} sender missing", kind));
        }
    }

    // Wait in parallel for both legs to reach `PeerConnectionState::Connected`
    // (returns immediately when already connected, fails fast on Failed/Closed;
    // `rustrtc` attaches all keyed sender transports before `Connected`).
    let wait_started = std::time::Instant::now();
    tokio::time::timeout(ready_timeout, async {
        tokio::try_join!(
            async {
                source_pc
                    .wait_for_connected()
                    .await
                    .map_err(|e| anyhow!("source peer connection not ready: {e}"))
            },
            async {
                destination_pc
                    .wait_for_connected()
                    .await
                    .map_err(|e| anyhow!("destination peer connection not ready: {e}"))
            },
        )
        .map(|_| ())
    })
    .await
    .map_err(|_| {
        anyhow!(
            "timed out waiting for peer transport ready after {}ms",
            ready_timeout.as_millis()
        )
    })??;
    let wait_ms = wait_started.elapsed().as_millis() as u64;

    // Resolve every route's source/target transports before clearing the old
    // bridges so a missing late video transport never tears down existing audio.
    let mut resolved = Vec::with_capacity(routes.len());
    for (kind, rules) in routes {
        let source = rtp_transport_for_kind(source_pc, *kind)
            .ok_or_else(|| anyhow!("source {:?} RTP transport missing after connected", kind))?;
        let target = rtp_transport_for_kind(destination_pc, *kind).ok_or_else(|| {
            anyhow!("destination {:?} RTP transport missing after connected", kind)
        })?;
        resolved.push((*kind, source, target, rules.clone()));
    }

    source_pc.clear_rtp_rewrite_bridge();

    for (kind, source, target, rules) in resolved {
        source.bridge_media_rewrite_rules(kind, target, options, rules, timelines.clone());
    }

    debug!(
        session_id = %source_pc.config().label.as_deref().unwrap_or_default(),
        leg = %leg,
        routes = routes.len(),
        wait_ms,
        arm_ms = arm_started.elapsed().as_millis() as u64,
        "fast-path relay armed"
    );
    Ok(())
}

fn build_rtc_config(cfg: &LegConfig) -> RtcConfiguration {
    let (rtp_start_port, rtp_end_port) = cfg
        .rtp_port_range
        .map(|(start, end)| (Some(start), Some(end)))
        .unwrap_or((None, None));
    RtcConfiguration {
        rtp_start_port,
        rtp_end_port,
        external_ips: cfg.external_ips.clone(),
        bind_ips: cfg.bind_ips.clone(),
        prefer_ipv6: cfg.prefer_ipv6,
        // Relay-only: advertise (and check) only TURN relay candidates. See
        // `LegConfig::relay_only` for when an operator wants this.
        ice_servers: cfg.ice_servers.clone(),
        ice_transport_policy: if cfg.relay_only {
            IceTransportPolicy::Relay
        } else {
            IceTransportPolicy::All
        },
        cname: cfg.cname.clone(),
        buffer_drop_strategy: BufferDropStrategy::DropOldest,
        // Symmetric-RTP latching for plain RTP/SRTP legs. Without this the
        // rustrtc default (`false`) applies and the leg keeps sending to the
        // SDP media address — unusable when the peer is behind NAT and its
        // SDP carries a private `c=` (e.g. Linphone without STUN).
        enable_latching: cfg.enable_latching,
        probation_max_packets: cfg.probation_max_packets,
        // ICE pre-ready buffering: packets are buffered only until the RTP
        // transport is set up, and DropOldest means depth stays tiny in steady
        // state. 500 reserved ~5x the rustrtc default (100) and is almost never
        // reached, so restore the default to cut per-leg reserved memory.
        rtp_buffer_capacity: 100,
        // Correlate rustrtc media/ICE logs with the call (see LegConfig::call_id).
        label: cfg.call_id.clone(),
        runtime_handle: crate::runtime::media_runtime_handle(),
        media_capabilities: Some(rustrtc::config::MediaCapabilities {
            audio: cfg.codecs.iter().map(audio_capability_from_codec).collect(),
            video: cfg.video_codecs.clone(),
            // Match `RtpTrackBuilder`: plain SIP peers reject datachannel
            // `m=application` sections with 488 Not Acceptable Here.
            application: None,
            image: vec![],
        }),
        // RTP and SDES-SRTP legs: `RtcConfiguration::sip()`, a port per kind
        // of media for peers without BUNDLE, RTCP multiplexing only when the
        // peer offers or accepts it. ICE-lite applies to these legs only;
        // WebRTC legs keep full ICE (browsers need connectivity checks).
        ..cfg.transport.rtc_configuration(cfg.enable_ice_lite)
    }
}

fn audio_capability_from_codec(c: &CodecInfo) -> rustrtc::config::AudioCapability {
    rustrtc::config::AudioCapability {
        payload_type: c.payload_type,
        codec_name: c.codec_name().to_string(),
        clock_rate: c.clock_rate,
        channels: c.channels as u8,
        fmtp: c.fmtp.clone(),
        rtcp_fbs: vec![],
    }
}

/// Extract the audio media address from a parsed SDP description in
/// `addr:port` form: the audio m-line's connection (falling back to the
/// session-level `c=`) plus the m-line port. This is the address a remote
/// peer sends media to; comparing it with the address packets actually
/// arrive from (ICE selected pair / RTP latch) is the primary diagnostic for
/// media black holes (firewall / mis-advertised address).
fn advertised_audio_addr(desc: &SessionDescription) -> Option<String> {
    let audio = desc
        .media_sections
        .iter()
        .find(|m| m.kind == rustrtc::MediaKind::Audio)?;
    let conn = audio
        .connection
        .as_deref()
        .or(desc.session.connection.as_deref())?;
    // `c=IN IP4 1.2.3.4` → take the last token (the address).
    let host = conn.split_whitespace().next_back()?;
    match host.parse::<std::net::IpAddr>() {
        // `[2001:db8::1]:4000` for IPv6.
        Ok(ip) => Some(std::net::SocketAddr::new(ip, audio.port).to_string()),
        Err(_) => Some(format!("{host}:{}", audio.port)),
    }
}

pub(crate) fn set_local(pc: &PeerConnection, desc: SessionDescription) -> Result<String> {
    pc.set_local_description(desc)?;
    let desc = pc
        .local_description()
        .ok_or_else(|| anyhow!("missing local description after set_local"))?;
    Ok(desc.to_sdp_string())
}

/// R1: update the sender's params so it stamps the negotiated PT. rustrtc's
/// `handle_reinvite` (>= 0.3.111) does this internally, but for an answer that
/// changes the send codec we re-assert it to be safe across versions.
fn sync_sender_codec(
    pc: &PeerConnection,
    payload_type: u8,
    codec_name: &str,
    clock_rate: u32,
    channels: u16,
) {
    for t in pc.get_transceivers() {
        // Only the audio sender carries audio params; setting them on a video
        // sender would clobber the video PT/clock rustrtc negotiated (used for
        // RTX / SDP). Video is relayed at the transport level and never uses
        // these params.
        if t.kind() == rustrtc::MediaKind::Audio
            && let Some(sender) = t.sender()
        {
            sender.set_params(RtpCodecParameters {
                payload_type,
                name: codec_name.to_string(),
                clock_rate,
                channels: channels as u8,
            });
        }
    }
}

/// The sender SSRC of a PC for the given media kind — the SSRC the remote peer
/// expects in RTP packets from this leg (advertised in the local SDP
/// `a=ssrc` attribute).
pub fn sender_ssrc_for_kind(pc: &PeerConnection, kind: rustrtc::MediaKind) -> u32 {
    pc.get_transceivers()
        .into_iter()
        .find(|t| t.kind() == kind)
        .and_then(|t| t.sender())
        .map(|s| s.ssrc())
        .unwrap_or(0)
}

/// Ensure an idle video sender exists for a video m-line introduced by a
/// re-INVITE. Audio-only legs have no video transceiver/sender at call setup;
/// after the remote offer creates the receiver transceiver, adding this dummy
/// sender reuses it, allocates the SSRC advertised in the answer, and gives the
/// fast-path relay a destination transport. The track itself remains idle —
/// relayed RTP bypasses it. Transceiver direction remains owned by SDP
/// negotiation in `PeerConnection`.
pub fn ensure_video_sender_for_pc(
    pc: &PeerConnection,
    capability: &rustrtc::config::VideoCapability,
) -> Result<()> {
    let _ = ensure_video_sender_for_pc_with_source(pc, capability)?;
    Ok(())
}

fn ensure_video_sender_for_pc_with_source(
    pc: &PeerConnection,
    capability: &rustrtc::config::VideoCapability,
) -> Result<Option<SampleStreamSource>> {
    let params = RtpCodecParameters {
        payload_type: capability.payload_type,
        name: capability.codec_name.clone(),
        clock_rate: capability.clock_rate,
        channels: 0,
    };

    if let Some(transceiver) = pc
        .get_transceivers()
        .into_iter()
        .find(|transceiver| transceiver.kind() == rustrtc::MediaKind::Video)
    {
        if let Some(sender) = transceiver.sender() {
            sender.set_params(params);
            return Ok(None);
        }
    }

    let (video_source, video_track, _) = sample_track(MediaKind::Video, 8);
    pc.add_track(video_track, params)?;
    Ok(Some(video_source))
}

/// The audio sender SSRC of a PC.
/// The leg's audio RTP sender (the owner of the outbound audio timeline).
fn audio_rtp_sender(pc: &PeerConnection) -> Option<Arc<rustrtc::RtpSender>> {
    pc.get_transceivers()
        .into_iter()
        .find(|t| t.kind() == rustrtc::MediaKind::Audio)
        .and_then(|t| t.sender())
}

#[cfg(test)]
mod relay_policy_tests {
    use super::*;

    fn webrtc_cfg(relay_only: bool, ice_servers: Vec<IceServer>) -> LegConfig {
        LegConfig {
            volume_stats: Default::default(),
            quality_stats: Default::default(),
            call_id: None,
            root_session_id: None,
            transport: TransportMode::WebRtc,
            codecs: vec![CodecInfo {
                payload_type: 111,
                codec: CodecType::Opus,
                clock_rate: 48000,
                channels: 2,
                fmtp: None,
            }],
            video_codecs: Vec::new(),
            rtp_port_range: None,
            external_ips: Vec::new(),
            bind_ips: Vec::new(),
            prefer_ipv6: false,
            cname: None,
            comfort_noise: true,
            comfort_noise_level_db: -35.0,
            enable_latching: true,
            probation_max_packets: None,
            inband_dtmf: Default::default(),
            relay_ready_timeout: None,
            ice_servers,
            relay_only,
            enable_ice_lite: false,
            ingress_stall_warn_secs: 0,
        }
    }

    #[test]
    fn relay_only_maps_to_relay_ice_policy() {
        let turn = IceServer {
            urls: vec!["turn:192.0.2.130:3478".to_string()],
            username: Some("u".to_string()),
            credential: Some("c".to_string()),
            ..Default::default()
        };
        let cfg = webrtc_cfg(true, vec![turn.clone()]);
        let rtc = build_rtc_config(&cfg);
        assert_eq!(
            rtc.ice_transport_policy,
            IceTransportPolicy::Relay,
            "relay_only must force the relay ICE policy"
        );
        assert_eq!(rtc.ice_servers, vec![turn], "ice servers must reach the PC");
    }

    #[test]
    fn default_leg_keeps_all_ice_policy() {
        let rtc = build_rtc_config(&webrtc_cfg(false, Vec::new()));
        assert_eq!(
            rtc.ice_transport_policy,
            IceTransportPolicy::All,
            "default (relay_only=false) must keep standard RFC 5245 behavior"
        );
        assert!(rtc.ice_servers.is_empty());
    }

    /// Plain RTP/SRTP legs must carry the dialplan latching settings into the
    /// `RtcConfiguration`; dropping them let the rustrtc default (`false`)
    /// apply, so NAT'd peers that advertise a private `c=` never received
    /// audio while the bridge counters still looked healthy.
    #[test]
    fn latching_config_is_plumbed_into_rtc_config() {
        let mut cfg = webrtc_cfg(false, Vec::new());
        cfg.transport = TransportMode::Rtp;

        cfg.enable_latching = true;
        cfg.probation_max_packets = Some(6);
        let rtc = build_rtc_config(&cfg);
        assert!(
            rtc.enable_latching,
            "enable_latching must reach the rustrtc PeerConnection config"
        );
        assert_eq!(rtc.probation_max_packets, Some(6));

        cfg.enable_latching = false;
        cfg.probation_max_packets = None;
        let rtc = build_rtc_config(&cfg);
        assert!(!rtc.enable_latching);
        assert_eq!(rtc.probation_max_packets, None);
    }

    #[test]
    fn plain_rtp_pcmu_helper_enables_latching() {
        let rtc = build_rtc_config(&LegConfig::rtp_pcmu());
        assert!(
            rtc.enable_latching,
            "production default must latch plain RTP legs"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_rtp_transport() -> Arc<rustrtc::transports::rtp::RtpTransport> {
        use rustrtc::transports::ice::IceSocketWrapper;
        use rustrtc::transports::ice::conn::IceConn;
        use tokio::net::UdpSocket;
        use tokio::sync::watch;

        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind UDP"));
        let (_socket_tx, socket_rx) = watch::channel(Some(IceSocketWrapper::Udp(socket)));
        let connection = IceConn::new(
            socket_rx,
            "127.0.0.1:9".parse().expect("remote address"),
            None,
        );
        Arc::new(rustrtc::transports::rtp::RtpTransport::new(
            connection, false,
        ))
    }

    fn set_test_sender_transport(
        pc: &PeerConnection,
        kind: rustrtc::MediaKind,
        transport: Arc<rustrtc::transports::rtp::RtpTransport>,
    ) {
        pc.get_transceivers()
            .into_iter()
            .find(|transceiver| transceiver.kind() == kind)
            .and_then(|transceiver| transceiver.sender())
            .expect("sender for media kind")
            .set_transport(transport);
    }

    fn audio_ssrc_suffixes(sdp: &str, ssrc: u32) -> Vec<String> {
        let desc = SessionDescription::parse(SdpType::Offer, sdp).expect("parse local SDP");
        let prefix = format!("{} ", ssrc);
        desc.media_sections
            .iter()
            .find(|section| section.kind == rustrtc::sdp::MediaKind::Audio)
            .expect("audio m-line")
            .attributes
            .iter()
            .filter(|attribute| attribute.key == "ssrc")
            .filter_map(|attribute| attribute.value.as_deref())
            .filter_map(|value| value.strip_prefix(&prefix))
            .map(str::to_string)
            .collect()
    }

    #[tokio::test]
    async fn idle_video_source_stays_open_until_stop() {
        let mut with_video = LegConfig::rtp_pcmu();
        with_video.video_codecs = vec![rustrtc::config::VideoCapability::default()];
        let initial_leg = LegInner::new("initial-video", &with_video, None).expect("leg");
        assert!(
            initial_leg.idle_video_source.lock().is_some(),
            "initial video leg must retain its idle video source so RtpSender RTCP stays alive"
        );
        initial_leg.stop();
        assert!(
            initial_leg.idle_video_source.lock().is_none(),
            "stop() must release the idle video source"
        );

        let added_leg = LegInner::new("added-video", &LegConfig::rtp_pcmu(), None).expect("leg");
        assert!(added_leg.idle_video_source.lock().is_none());
        added_leg
            .ensure_video_sender(&rustrtc::config::VideoCapability::default())
            .expect("ensure_video_sender");
        assert!(
            added_leg.idle_video_source.lock().is_some(),
            "mid-call ensure_video_sender must retain its idle video source"
        );
        added_leg.stop();
        assert!(added_leg.idle_video_source.lock().is_none());
    }

    #[tokio::test]
    async fn remote_media_addr_follows_rtp_latch() {
        let leg = LegInner::new("latch", &LegConfig::rtp_pcmu(), None).expect("leg");
        let audio = test_rtp_transport().await;
        set_test_sender_transport(leg.pc(), rustrtc::MediaKind::Audio, audio.clone());
        assert_eq!(leg.remote_media_addr().as_deref(), Some("127.0.0.1:9"));

        // What rustrtc's commit_latch does once the NAT'd source wins.
        *audio.ice_conn().remote_addr.write() = "203.0.113.7:40000".parse().unwrap();
        assert_eq!(leg.remote_media_addr().as_deref(), Some("203.0.113.7:40000"));
    }

    #[tokio::test]
    async fn relay_arming_requires_both_video_transports() {
        let mut config = LegConfig::rtp_pcmu();
        config.bind_ips = vec!["127.0.0.1".parse().unwrap()];
        let source = LegInner::new("relay-source", &config, None).expect("source leg");
        let target = LegInner::new("relay-target", &config, None).expect("target leg");
        let peer_a = LegInner::new("relay-peer-a", &config, None).expect("peer a");
        let peer_b = LegInner::new("relay-peer-b", &config, None).expect("peer b");

        // Negotiate audio-only first so both legs reach `Connected` with audio
        // transports attached, then add idle video senders without transports.
        let offer_a = source.create_offer().await.expect("offer a");
        let answer_a = peer_a.answer(&offer_a).await.expect("answer a");
        source
            .apply_remote_sdp(&answer_a, SdpType::Answer)
            .await
            .expect("apply answer a");
        let offer_b = target.create_offer().await.expect("offer b");
        let answer_b = peer_b.answer(&offer_b).await.expect("answer b");
        target
            .apply_remote_sdp(&answer_b, SdpType::Answer)
            .await
            .expect("apply answer b");

        source.pc().wait_for_connected().await.expect("source connected");
        target.pc().wait_for_connected().await.expect("target connected");

        let video_cap = rustrtc::config::VideoCapability::default();
        ensure_video_sender_for_pc(source.pc(), &video_cap).expect("source video sender");
        ensure_video_sender_for_pc(target.pc(), &video_cap).expect("target video sender");

        let av_routes = [
            (rustrtc::MediaKind::Audio, Vec::new()),
            (rustrtc::MediaKind::Video, Vec::new()),
        ];
        let missing_video = wait_and_arm_rewrite_relay(
            &LegId::from("test-leg"),
            Duration::from_secs(5),
            source.pc(),
            target.pc(),
            Default::default(),
            &av_routes,
            Vec::new(),
        )
        .await;
        assert!(missing_video.is_err(), "video transports must be required");

        let source_video = test_rtp_transport().await;
        set_test_sender_transport(source.pc(), rustrtc::MediaKind::Video, source_video.clone());

        let missing_target_video = wait_and_arm_rewrite_relay(
            &LegId::from("test-leg"),
            Duration::from_secs(5),
            source.pc(),
            target.pc(),
            Default::default(),
            &av_routes,
            Vec::new(),
        )
        .await;
        assert!(
            missing_target_video.is_err(),
            "target video transport must be required"
        );

        let target_video = test_rtp_transport().await;
        set_test_sender_transport(target.pc(), rustrtc::MediaKind::Video, target_video.clone());

        wait_and_arm_rewrite_relay(
            &LegId::from("test-leg"),
            Duration::from_secs(5),
            source.pc(),
            target.pc(),
            Default::default(),
            &av_routes,
            Vec::new(),
        )
        .await
        .expect("relay should arm once all transports are ready");

        source.stop();
        target.stop();
        peer_a.stop();
        peer_b.stop();
    }

    #[tokio::test]
    async fn relay_arming_wakes_on_connect_and_fails_fast() {
        let mut cfg = LegConfig::rtp_pcmu();
        cfg.bind_ips = vec!["127.0.0.1".parse().unwrap()];
        let source = LegInner::new("async-source", &cfg, None).expect("source leg");
        let target = LegInner::new("async-target", &cfg, None).expect("target leg");
        let peer_a = LegInner::new("peer-a", &cfg, None).expect("peer a");
        let peer_b = LegInner::new("peer-b", &cfg, None).expect("peer b");

        assert!(rtp_transport_for_kind(source.pc(), rustrtc::MediaKind::Audio).is_none());
        assert!(rtp_transport_for_kind(target.pc(), rustrtc::MediaKind::Audio).is_none());

        // Upfront fail-fast: requesting a route whose sender transceiver does
        // not exist fails immediately without waiting for `ready_timeout`.
        let av_routes = [
            (rustrtc::MediaKind::Audio, Vec::new()),
            (rustrtc::MediaKind::Video, Vec::new()),
        ];
        let missing_sender_started = std::time::Instant::now();
        let err = wait_and_arm_rewrite_relay(
            &LegId::from("missing-sender-leg"),
            Duration::from_secs(5),
            source.pc(),
            target.pc(),
            Default::default(),
            &av_routes,
            Vec::new(),
        )
        .await;
        assert!(err.is_err(), "missing video sender must fail upfront");
        assert!(
            missing_sender_started.elapsed() < Duration::from_millis(100),
            "missing sender must fail fast instead of burning 5s: {:?}",
            missing_sender_started.elapsed()
        );

        let offer_a = source.create_offer().await.expect("offer a");
        let offer_b = target.create_offer().await.expect("offer b");
        let answer_a = peer_a.answer(&offer_a).await.expect("answer a");
        let answer_b = peer_b.answer(&offer_b).await.expect("answer b");

        let source_for_negotiate = source.clone();
        let target_for_negotiate = target.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            source_for_negotiate
                .apply_remote_sdp(&answer_a, SdpType::Answer)
                .await
                .expect("apply answer a");
            target_for_negotiate
                .apply_remote_sdp(&answer_b, SdpType::Answer)
                .await
                .expect("apply answer b");
        });

        let started = std::time::Instant::now();
        let audio_routes = [(rustrtc::MediaKind::Audio, Vec::new())];
        wait_and_arm_rewrite_relay(
            &LegId::from("async-leg"),
            Duration::from_secs(5),
            source.pc(),
            target.pc(),
            Default::default(),
            &audio_routes,
            Vec::new(),
        )
        .await
        .expect("relay should arm as soon as both peers connect");
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "event-driven wait_for_connected should wake promptly: {:?}",
            started.elapsed()
        );

        // Post-Connected fail-fast: if a sender exists on already-Connected PCs
        // without an attached transport (e.g. rejected/unattached late video),
        // relay arming fails immediately instead of polling for 5s.
        let video_cap = rustrtc::config::VideoCapability::default();
        ensure_video_sender_for_pc(source.pc(), &video_cap).expect("source video sender");
        ensure_video_sender_for_pc(target.pc(), &video_cap).expect("target video sender");
        assert!(rtp_transport_for_kind(source.pc(), rustrtc::MediaKind::Video).is_none());
        assert!(rtp_transport_for_kind(target.pc(), rustrtc::MediaKind::Video).is_none());

        let post_connected_started = std::time::Instant::now();
        let err = wait_and_arm_rewrite_relay(
            &LegId::from("unattached-video-leg"),
            Duration::from_secs(5),
            source.pc(),
            target.pc(),
            Default::default(),
            &av_routes,
            Vec::new(),
        )
        .await;
        assert!(
            err.is_err(),
            "missing video transport after Connected must fail fast"
        );
        assert!(
            post_connected_started.elapsed() < Duration::from_millis(100),
            "missing transport after Connected must not burn timeout: {:?}",
            post_connected_started.elapsed()
        );

        // Already-closed PC fails fast even if transports were previously attached.
        source.stop();
        let already_closed = wait_and_arm_rewrite_relay(
            &LegId::from("already-closed-leg"),
            Duration::from_secs(5),
            source.pc(),
            target.pc(),
            Default::default(),
            &audio_routes,
            Vec::new(),
        )
        .await;
        assert!(
            already_closed.is_err(),
            "closed PC must not arm via fast path"
        );

        target.stop();
        peer_a.stop();
        peer_b.stop();

        // Fail-fast check: closing a still-connecting leg aborts immediately
        // instead of burning the 5s ready_timeout.
        let closed_source = LegInner::new("closed-source", &cfg, None).expect("closed source");
        let unready_target = LegInner::new("unready-target", &cfg, None).expect("unready target");
        let closed_for_stop = closed_source.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            closed_for_stop.stop();
        });
        let close_started = std::time::Instant::now();
        let err = wait_and_arm_rewrite_relay(
            &LegId::from("closed-leg"),
            Duration::from_secs(5),
            closed_source.pc(),
            unready_target.pc(),
            Default::default(),
            &audio_routes,
            Vec::new(),
        )
        .await;
        assert!(err.is_err(), "closed PC must fail relay arming");
        assert!(
            close_started.elapsed() < Duration::from_millis(200),
            "closed PC must fail fast instead of waiting 5s: {:?}",
            close_started.elapsed()
        );
        unready_target.stop();
    }

    #[tokio::test]
    async fn leg_config_network_settings_reach_rtc_configuration() {
        let mut cfg = LegConfig::rtp_pcmu();
        cfg.rtp_port_range = Some((46000, 46002));
        let ips = |list: &[&str]| -> Vec<std::net::IpAddr> {
            list.iter().map(|ip| ip.parse().unwrap()).collect()
        };
        cfg.external_ips = ips(&["203.0.113.10", "2001:db8::10"]);
        cfg.bind_ips = ips(&["127.0.0.1", "::1"]);
        cfg.prefer_ipv6 = true;
        cfg.cname = Some("configured-cname".to_string());

        let leg = LegInner::new("configured-leg", &cfg, None).expect("configured RTP leg");
        let rtc = leg.pc().config();
        assert_eq!(rtc.rtp_start_port, Some(46000));
        assert_eq!(rtc.rtp_end_port, Some(46002));
        assert_eq!(rtc.external_ips, ips(&["203.0.113.10", "2001:db8::10"]));
        assert_eq!(rtc.bind_ips, ips(&["127.0.0.1", "::1"]));
        assert!(rtc.prefer_ipv6);
        assert_eq!(rtc.cname.as_deref(), Some("configured-cname"));
        leg.stop();
    }

    /// The advertised media address in diagnostics: `[ip]:port` for IPv6.
    #[test]
    fn advertised_audio_addr_brackets_ipv6() {
        let sdp = |c: &str| {
            SessionDescription::parse(
                SdpType::Offer,
                &format!(
                    "v=0\r\no=- 1 1 {c}\r\ns=-\r\nc={c}\r\nt=0 0\r\n\
                     m=audio 4000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n"
                ),
            )
            .unwrap()
        };
        assert_eq!(
            advertised_audio_addr(&sdp("IN IP6 2001:db8::1")).as_deref(),
            Some("[2001:db8::1]:4000")
        );
        assert_eq!(
            advertised_audio_addr(&sdp("IN IP4 192.0.2.1")).as_deref(),
            Some("192.0.2.1:4000")
        );
    }

    #[test]
    fn detect_transport_picks_rtp_vs_webrtc() {
        assert_eq!(
            negotiate::detect_transport("v=0\r\nm=audio 1234 RTP/AVP 0\r\n"),
            TransportMode::Rtp
        );
        assert_eq!(
            negotiate::detect_transport(
                "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=fingerprint:sha-256 XX\r\n"
            ),
            TransportMode::WebRtc
        );
        // SDES-SRTP: RTP/SAVP profile or a bare a=crypto line, without ICE/DTLS.
        assert_eq!(
            negotiate::detect_transport(
                "m=audio 1234 RTP/SAVP 0 8 101\r\na=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:abc|2^31|1:1\r\n"
            ),
            TransportMode::Srtp
        );
        assert_eq!(
            negotiate::detect_transport("m=audio 1234 RTP/AVP 0\r\na=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:abc\r\n"),
            TransportMode::Srtp
        );
    }

    #[test]
    fn dtmf_event_duration_scales_with_telephone_event_clock() {
        // RFC 4733: the duration field is in the negotiated telephone-event
        // clock's units. A 20 ms event is 160 @ 8 kHz, 320 @ 16 kHz, 960 @ 48 kHz.
        assert_eq!(dtmf_event_duration_for_clock(8000), 160);
        assert_eq!(dtmf_event_duration_for_clock(16000), 320);
        assert_eq!(dtmf_event_duration_for_clock(48000), 960);
    }

    /// When a leg negotiates multiple telephone-event PTs (e.g. WebRTC answer
    /// with both 110 telephone-event/48000 and 126 telephone-event/8000), the
    /// ingress tap must detect DTMF on ANY of them. Browsers send DTMF on the
    /// 8 kHz PT (126); if the tap only listened on the preferred 48 kHz PT
    /// (110) the digit would be silently dropped.
    #[tokio::test]
    async fn leg_tap_detects_dtmf_on_any_negotiated_telephone_event_pt() {
        use rustrtc::peer_connection::RtpObserver;
        use rustrtc::rtp::{RtpHeader, RtpPacket};
        use std::net::SocketAddr;

        let sdp = "v=0\r\n\
            o=- 1 1 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            c=IN IP4 0.0.0.0\r\n\
            t=0 0\r\n\
            m=audio 9 UDP/TLS/RTP/SAVPF 111 110 126\r\n\
            a=rtpmap:111 opus/48000/2\r\n\
            a=rtpmap:110 telephone-event/48000\r\n\
            a=rtpmap:126 telephone-event/8000\r\n";
        let profile = negotiate::MediaNegotiator::extract_leg_profile(sdp);
        assert!(profile.dtmf_pts().contains(&110));
        assert!(profile.dtmf_pts().contains(&126));

        let leg = LegInner::new("dtmf-leg", &LegConfig::rtp_pcmu(), None).expect("leg");
        leg.sync_negotiated_profile(&profile)
            .await
            .expect("apply negotiated profile");

        let tap = leg.ingress_tap();
        let mut rx = tap.subscribe_dtmf();
        let addr: SocketAddr = "127.0.0.1:5000".parse().unwrap();

        // DTMF "1" = code 0x01, sent on PT 126 (the 8 kHz browser PT).
        let pkt = RtpPacket::new(RtpHeader::new(126, 1, 0, 1234), vec![1u8, 0x80, 10, 0xA0]);
        tap.on_ingress(&pkt, addr);
        let ev = rx
            .try_recv()
            .expect("DTMF on negotiated 8 kHz PT (126) must be detected");
        assert_eq!(ev.digit, '1');

        leg.stop();
    }

    #[tokio::test]
    async fn accepted_leg_keeps_silence_rtp_running() {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        let leg = LegInner::new("silence-gate", &LegConfig::rtp_pcmu(), None).unwrap();
        let offer = format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio {port} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n"
        );
        leg.answer(&offer).await.unwrap();
        leg.accept();
        // Realtime barge-in switches to Silence after the SIP answer.
        // That must not park a pipeline using a separate, still-closed gate.
        leg.stop_playback().await.unwrap();
        let received = tokio::time::timeout(Duration::from_secs(2), async {
            let mut buf = [0u8; 2048];
            let mut timestamps = Vec::new();
            while timestamps.len() < 3 {
                let (n, _) = socket.recv_from(&mut buf).await.unwrap();
                if n >= 12 && buf[0] >> 6 == 2 && buf[1] & 0x7f == 0 {
                    timestamps.push(u32::from_be_bytes(buf[4..8].try_into().unwrap()));
                }
            }
            timestamps
        }).await;
        leg.stop();
        let timestamps = received.expect("answered silence must keep sending RTP");
        for pair in timestamps.windows(2) {
            assert_eq!(pair[1].wrapping_sub(pair[0]), 160);
        }
    }

    #[tokio::test]
    async fn leg_create_and_close_rtp() {
        use std::collections::BTreeMap;
        use tracing::span::{Attributes, Id, Record};
        use tracing::{Event, Metadata, Subscriber};
        #[derive(Clone, Default)]
        struct Logs {
            volume: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
            relay: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
            sdp: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
        }
        impl Subscriber for Logs {
            fn enabled(&self, _: &Metadata<'_>) -> bool { true }
            fn new_span(&self, _: &Attributes<'_>) -> Id { Id::from_u64(1) }
            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}
            fn event(&self, event: &Event<'_>) {
                #[derive(Default)]
                struct Fields(BTreeMap<String, String>);
                impl tracing::field::Visit for Fields {
                    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                        self.0.insert(field.name().into(), format!("{value:?}"));
                    }
                }
                let mut fields = Fields::default();
                event.record(&mut fields);
                if fields.0.get("message").is_some_and(|message| message == "PCM egress volume window") {
                    self.volume.lock().push(fields.0);
                } else if fields.0.get("message").is_some_and(|message|
                    message == "leg egress source switch" || message == "fast-path relay armed")
                {
                    self.relay.lock().push(fields.0);
                } else if fields.0.get("message").is_some_and(|message|
                    message == "leg SDP offer created" || message == "leg SDP applied")
                {
                    self.sdp.lock().push(fields.0);
                }
            }
        }
        let logs = Logs::default();
        let captured = logs.volume.clone();
        let relay_logs = logs.relay.clone();
        let sdp_logs = logs.sdp.clone();
        // With a single live dispatcher, tracing-core caches a new callsite's
        // interest from whichever thread hits it first; a parallel test with
        // no subscriber then disables these debug! callsites for us too. A
        // second live dispatcher forces interest to consider every dispatcher.
        let _keep_interest = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let _subscriber = tracing::subscriber::set_default(logs);
        // Two RTP legs bound to ephemeral ports must construct and stop
        // without panicking. Uses the loopback PC (no real network needed for
        // construction; add_track + observer are synchronous).
        let mut cfg = LegConfig::rtp_pcmu();
        cfg.call_id = Some("pcm-session".into());
        cfg.volume_stats.enabled = true;
        cfg.quality_stats.sample_interval_ms = 250;
        cfg.quality_stats.window_ms = 2000;
        cfg.quality_stats.log_interval_ms = 500;
        let a = LegInner::new("a", &cfg, None).expect("leg a");
        assert_eq!(a.id().as_str(), "a");
        assert!(a.negotiated().is_none());
        // Observer is installed: stats start at zero.
        assert_eq!(a.stats().ingress_packets, 0);
        let initial_quality = serde_json::to_value(a.quality_report("A")).unwrap();
        assert_eq!(initial_quality["legId"], "a");
        assert_eq!(initial_quality["egressMode"], "pcm_pacing");
        assert!(initial_quality["pcmEgress"].is_null());
        a.play(Box::new(crate::audio_source::ToneAudioSource::new(
            440, Duration::from_secs(1), 8000,
        ).unwrap()), true, None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        let report = serde_json::to_value(a.quality_report("A")).unwrap();
        let observed = &report["pcmEgress"];
        assert_eq!(observed["legId"], "a");
        assert_eq!(observed["egressMode"], "pcm_pacing");
        assert_eq!(observed["volume"]["measurement"], "pbx_pcm_pre_encode");
        assert!(observed["volume"]["sample_count"].as_u64().unwrap() > 0);
        assert!(observed["volume"]["rms"].as_f64().unwrap() > 0.0);
        let rows = captured.lock();
        let row = rows.last().expect("normal PCM owner must publish its completed window");
        assert_eq!(row["session_id"], "pcm-session");
        assert_eq!(row["leg_id"], "a");
        assert_eq!(row["egress_mode"], "\"pcm_pacing\"");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&row["volume"]).unwrap(), observed["volume"]);
        for pair in rows.windows(2) {
            let earlier: serde_json::Value = serde_json::from_str(&pair[0]["volume"]).unwrap();
            let later: serde_json::Value = serde_json::from_str(&pair[1]["volume"]).unwrap();
            assert!(later["window_end_micros"].as_u64().unwrap()
                - earlier["window_end_micros"].as_u64().unwrap() >= 500_000,
                "PCM logs must follow the log interval rather than the sampling interval");
        }
        drop(rows);
        a.stop_playback().await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        let completed = serde_json::to_value(a.quality_report("A")).unwrap()["pcmEgress"].clone();
        assert!(completed["volume"]["window_end_micros"].as_u64().unwrap()
            >= observed["volume"]["window_end_micros"].as_u64().unwrap());
        a.play(Box::new(crate::audio_source::ToneAudioSource::new(
            660, Duration::from_secs(1), 8000,
        ).unwrap()), true, None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        a.egress.set_source(EgressSource::RewriteRelay {
            peer_pc: a.pc().clone(), options: Default::default(), routes: Vec::new(),
            on_arm_failed: None,
        }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        let direct_quality = serde_json::to_value(a.quality_report("A")).unwrap();
        assert_eq!(direct_quality["legId"], "a");
        let direct = direct_quality["pcmEgress"].clone();
        assert!(direct["volume"]["observed_ms"].as_u64().unwrap() < 250);
        assert!(a.volume_summary(Duration::from_secs(2)).is_none(),
            "a parked direct source has no current PCM window");
        let rows = captured.lock();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&rows.last().unwrap()["volume"]).unwrap(),
            direct["volume"], "switching to direct forwarding must publish the short PCM window");
        let count = rows.len();
        drop(rows);
        a.egress.set_source(EgressSource::RewriteRelay {
            peer_pc: a.pc().clone(), options: Default::default(), routes: Vec::new(),
            on_arm_failed: None,
        }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(captured.lock().len(), count, "finishing again without PCM must not duplicate logs");
        a.play(Box::new(crate::audio_source::ToneAudioSource::new(
            660, Duration::from_secs(1), 8000,
        ).unwrap()), true, None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        a.stop();
        tokio::time::sleep(Duration::from_millis(40)).await;
        let partial = serde_json::to_value(a.quality_report("A")).unwrap()["pcmEgress"].clone();
        assert!(partial["volume"]["window_end_micros"].as_u64().unwrap()
            > direct["volume"]["window_end_micros"].as_u64().unwrap());
        assert!(partial["volume"]["observed_ms"].as_u64().unwrap() < 250);
        let rows = captured.lock();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&rows.last().unwrap()["volume"]).unwrap(),
            partial["volume"], "closing before the next periodic emit must publish the final PCM window");
        let count = rows.len();
        drop(rows);
        a.stop();
        cfg.volume_stats.enabled = false;
        let disabled = LegInner::new("disabled", &cfg, None).unwrap();
        disabled.play(Box::new(crate::audio_source::ToneAudioSource::new(
            440, Duration::from_secs(1), 8000,
        ).unwrap()), true, None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        disabled.finalize_volume().await.unwrap();
        disabled.stop();
        assert_eq!(captured.lock().len(), count, "disabled sampling and repeated stop must remain quiet");
        tokio::time::sleep(Duration::from_millis(2100)).await;
        assert_eq!(serde_json::to_value(a.quality_report("A")).unwrap()["pcmEgress"], partial,
            "teardown must retain the actual short PCM window after the live window expires");

        // Real SDP/UDP setup followed by relay activation: the exported
        // routing events must be searchable by the configured call identity.
        let relay_a = LegInner::new("caller", &cfg, None).unwrap();
        let relay_b = LegInner::new("callee", &cfg, None).unwrap();
        let offer = relay_a.create_offer().await.unwrap();
        let answer = relay_b.answer(&offer).await.unwrap();
        relay_a.apply_remote_sdp(&answer, rustrtc::SdpType::Answer).await.unwrap();
        relay_a.set_egress_source(EgressSource::RewriteRelay {
            peer_pc: relay_b.pc().clone(),
            options: Default::default(),
            routes: vec![(rustrtc::MediaKind::Audio, Vec::new())],
            on_arm_failed: None,
        }).await.unwrap();
        let relay_quality = serde_json::to_value(relay_a.quality_report("A")).unwrap();
        assert_eq!(relay_quality["legId"], "caller");
        assert_eq!(relay_quality["egressMode"], "direct_rtp_forwarding");
        let rows = relay_logs.lock();
        for message in ["leg egress source switch", "fast-path relay armed"] {
            let row = rows.iter().rev().find(|row| row["message"] == message)
                .expect("successful relay activation must emit its routing evidence");
            assert_eq!(row.get("session_id").map(String::as_str), Some("pcm-session"),
                "routing logs must carry the full call identity, not just caller/callee");
            assert_eq!(row["leg"], "caller");
        }
        drop(rows);
        relay_a.stop();
        relay_b.stop();

        // Exercise the actual SDP-producing/applying entrypoints with both
        // credential-bearing transports, and inspect the emitted event fields.
        for transport in [TransportMode::WebRtc, TransportMode::Srtp] {
            let mut secure_cfg = LegConfig::rtp_pcmu();
            secure_cfg.transport = transport;
            secure_cfg.call_id = Some("secure-session".into());
            secure_cfg.bind_ips = vec!["127.0.0.1".parse().unwrap()];
            let offerer = LegInner::new("secure-caller", &secure_cfg, None).unwrap();
            let answerer = LegInner::new("secure-callee", &secure_cfg, None).unwrap();
            sdp_logs.lock().clear();
            let offer = offerer.create_offer().await.unwrap();
            let secrets: Vec<_> = offer
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("a=ice-pwd:").or_else(|| {
                        line.strip_prefix("a=crypto:")?
                            .split_once("inline:")
                            .map(|(_, value)| value.split_whitespace().next().unwrap())
                    })
                })
                .collect();
            assert!(
                !secrets.is_empty(),
                "secure SDP must contain its generated credentials"
            );
            answerer.answer(&offer).await.unwrap();
            let rows = sdp_logs.lock();
            for message in ["leg SDP offer created", "leg SDP applied"] {
                let row = rows.iter().find(|row| row["message"] == message).unwrap();
                assert!(
                    row.values()
                        .all(|value| secrets.iter().all(|secret| !value.contains(secret))),
                    "SDP diagnostic events must omit ICE passwords and SRTP key material"
                );
                assert_eq!(row["session_id"], "secure-session");
                assert!(row["leg"].starts_with("secure-"));
                assert!(row["sdp_bytes"].parse::<usize>().unwrap() > 0);
            }
            drop(rows);
            offerer.stop();
            answerer.stop();
        }
    }

    #[test]
    fn rtp_leg_uses_configured_network_constraints() {
        let mut cfg = LegConfig::rtp_pcmu();
        cfg.external_ips = vec!["203.0.113.10".parse().unwrap()];
        cfg.rtp_port_range = Some((20000, 20100));

        let rtc = build_rtc_config(&cfg);

        assert_eq!(
            rtc.external_ips,
            vec!["203.0.113.10".parse::<std::net::IpAddr>().unwrap()]
        );
        assert_eq!(rtc.rtp_start_port, Some(20000));
        assert_eq!(rtc.rtp_end_port, Some(20100));
        assert_eq!(
            rtc.external_ip_candidate_type,
            rustrtc::config::ExternalIpCandidateType::Host
        );
    }

    #[tokio::test]
    async fn webrtc_leg_uses_server_reflexive_candidate_for_external_ip() {
        let mut cfg = LegConfig::rtp_pcmu();
        cfg.transport = TransportMode::WebRtc;
        cfg.codecs = vec![CodecInfo {
            payload_type: 111,
            codec: CodecType::Opus,
            clock_rate: 48000,
            channels: 2,
            fmtp: None,
        }];
        cfg.external_ips = vec!["203.0.113.10".parse().unwrap()];

        let rtc = build_rtc_config(&cfg);
        assert_eq!(
            rtc.external_ip_candidate_type,
            rustrtc::config::ExternalIpCandidateType::ServerReflexive
        );

        let mut srtp_cfg = cfg.clone();
        srtp_cfg.transport = TransportMode::Srtp;
        assert_eq!(
            build_rtc_config(&srtp_cfg).external_ip_candidate_type,
            rustrtc::config::ExternalIpCandidateType::Host
        );

        let leg = LegInner::new("webrtc-srflx", &cfg, None).expect("webrtc leg");
        let offer = leg.create_offer().await.expect("create_offer");
        let candidates: Vec<&str> = offer
            .lines()
            .filter(|line| line.starts_with("a=candidate:"))
            .collect();
        assert!(
            candidates
                .iter()
                .any(|line| line.contains(" typ host") && !line.contains("203.0.113.10")),
            "WebRTC offer should retain local LAN typ host candidate alongside external_ip:\n{}",
            offer
        );
        assert!(
            candidates
                .iter()
                .any(|line| line.contains("203.0.113.10") && line.contains(" typ srflx")),
            "WebRTC offer should advertise external_ip as typ srflx:\n{}",
            offer
        );
        leg.stop();
    }

    #[tokio::test]
    async fn webrtc_leg_generates_dtls_offer() {
        // A WebRTC (DTLS-SRTP) leg must produce a real WebRTC offer with a
        // DTLS fingerprint, ICE creds and a UDP/TLS/RTP/SAVPF m-line — this is
        // the proxy-side capability P6 real WebRTC e2e relies on.
        let cfg = LegConfig {
            volume_stats: Default::default(),
            quality_stats: Default::default(),
            call_id: None,
            root_session_id: None,
            ice_servers: Vec::new(),
            relay_only: false,
            enable_ice_lite: false,
            transport: TransportMode::WebRtc,
            codecs: vec![CodecInfo {
                payload_type: 111,
                codec: CodecType::Opus,
                clock_rate: 48000,
                channels: 2,
                fmtp: None,
            }],
            video_codecs: Vec::new(),
            rtp_port_range: None,
            external_ips: Vec::new(),
            bind_ips: Vec::new(),
            prefer_ipv6: false,
            cname: Some("webrtc-test".to_string()),
            comfort_noise: true,
            comfort_noise_level_db: -35.0,
            enable_latching: true,
            probation_max_packets: None,
            inband_dtmf: Default::default(),
            relay_ready_timeout: None,
            ingress_stall_warn_secs: 0,
        };
        let a = LegInner::new("a", &cfg, None).expect("webrtc leg");
        let offer = a.create_offer().await.expect("create_offer");
        assert!(
            offer.contains("a=fingerprint"),
            "offer lacks DTLS fingerprint:\n{}",
            offer
        );
        assert!(
            offer.contains("a=ice-ufrag"),
            "offer lacks ICE credentials:\n{}",
            offer
        );
        assert!(
            offer.contains("UDP/TLS/RTP/SAVPF"),
            "offer lacks DTLS-SRTP m-line:\n{}",
            offer
        );
        assert!(
            offer.contains("rtpmap:111 opus"),
            "offer lacks opus rtpmap:\n{}",
            offer
        );

        let playback_ssrc = sender_ssrc_for_kind(a.pc(), rustrtc::MediaKind::Audio);
        let relay_ssrc = a.outbound_audio_ssrc();
        assert_eq!(relay_ssrc, playback_ssrc);
        assert_eq!(a.outbound_audio_ssrc(), playback_ssrc);
        let playback_attributes = audio_ssrc_suffixes(&offer, playback_ssrc);
        let relay_attributes = audio_ssrc_suffixes(&offer, relay_ssrc);
        assert_eq!(
            playback_attributes.len(),
            2,
            "WebRTC SDP must advertise the playback/sender SSRC (cname + msid)"
        );
        assert!(
            relay_attributes == playback_attributes,
            "WebRTC relay must use the advertised sender SSRC"
        );
        a.stop();
    }

    #[tokio::test]
    async fn rtp_leg_does_not_advertise_secondary_audio_ssrc() {
        let leg = LegInner::new("rtp-relay-ssrc", &LegConfig::rtp_pcmu(), None).expect("leg");
        let offer = leg.create_offer().await.expect("create offer");
        let playback_ssrc = sender_ssrc_for_kind(leg.pc(), rustrtc::MediaKind::Audio);

        assert_eq!(audio_ssrc_suffixes(&offer, playback_ssrc).len(), 1);
        assert!(
            leg.outbound_audio_ssrc() == playback_ssrc,
            "plain RTP relay must use the sender SSRC"
        );
        leg.stop();
    }

    #[tokio::test]
    async fn leg_with_video_caps_emits_video_mline_with_ssrc() {
        // A leg configured from a peer-offered H264 capability must carry that
        // codec. The `a=ssrc` lets the remote browser demux relayed video
        // immediately instead of waiting out the 2–3 s unsignaled-SSRC timeout.
        let cfg = LegConfig {
            volume_stats: Default::default(),
            quality_stats: Default::default(),
            call_id: None,
            root_session_id: None,
            ice_servers: Vec::new(),
            relay_only: false,
            enable_ice_lite: false,
            transport: TransportMode::WebRtc,
            codecs: vec![CodecInfo {
                payload_type: 111,
                codec: CodecType::Opus,
                clock_rate: 48000,
                channels: 2,
                fmtp: None,
            }],
            video_codecs: negotiate::tests::test_video_codecs(),
            rtp_port_range: None,
            external_ips: Vec::new(),
            bind_ips: Vec::new(),
            prefer_ipv6: false,
            cname: Some("video-test".to_string()),
            comfort_noise: true,
            comfort_noise_level_db: -35.0,
            enable_latching: true,
            probation_max_packets: None,
            inband_dtmf: Default::default(),
            relay_ready_timeout: None,
            ingress_stall_warn_secs: 0,
        };
        let leg = LegInner::new("video", &cfg, None).expect("video leg");
        let offer = leg.create_offer().await.expect("create_offer");

        assert!(
            offer.contains("m=video"),
            "offer lacks a video m-line:\n{}",
            offer
        );
        assert!(
            offer.contains("rtpmap:96 H264/90000"),
            "offer lacks H264 rtpmap:\n{}",
            offer
        );
        assert!(!offer.contains("VP8/90000"));
        assert!(
            offer.contains("a=ssrc:"),
            "offer lacks any a=ssrc:\n{}",
            offer
        );

        // The video sender SSRC (advertised via a=ssrc) must be readable so
        // the MediaBridge can use it as the relay destination SSRC.
        assert_ne!(
            sender_ssrc_for_kind(leg.pc(), rustrtc::MediaKind::Video),
            0,
            "video sender SSRC must be allocated"
        );
        leg.stop();
    }

    #[tokio::test]
    async fn video_answer_echoes_ssrc_when_remote_offers_video() {
        // Answerer path (caller leg): a WebRTC offer with a video m-line must
        // be answered with a sendrecv video m-line that carries the leg's video
        // sender a=ssrc — previously this leg had no video sender, so the video
        // m-line was recvonly with no SSRC and the caller suffered the demux
        // delay.
        let cfg = LegConfig {
            volume_stats: Default::default(),
            quality_stats: Default::default(),
            call_id: None,
            root_session_id: None,
            ice_servers: Vec::new(),
            relay_only: false,
            enable_ice_lite: false,
            transport: TransportMode::WebRtc,
            codecs: vec![CodecInfo {
                payload_type: 111,
                codec: CodecType::Opus,
                clock_rate: 48000,
                channels: 2,
                fmtp: None,
            }],
            video_codecs: negotiate::tests::test_video_codecs(),
            rtp_port_range: None,
            external_ips: Vec::new(),
            bind_ips: Vec::new(),
            prefer_ipv6: false,
            cname: Some("video-answer".to_string()),
            comfort_noise: true,
            comfort_noise_level_db: -35.0,
            enable_latching: true,
            probation_max_packets: None,
            inband_dtmf: Default::default(),
            relay_ready_timeout: None,
            ingress_stall_warn_secs: 0,
        };
        let leg = LegInner::new("answerer", &cfg, None).expect("answerer leg");

        // Minimal WebRTC offer with audio + video m-lines (what a browser
        // sends: BUNDLE, rtcp-mux, sendrecv, video with an SSRC).
        let offer = "v=0\r\n\
            o=- 1 2 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            c=IN IP4 127.0.0.1\r\n\
            t=0 0\r\n\
            a=group:BUNDLE 0 1\r\n\
            m=audio 4000 UDP/TLS/RTP/SAVPF 111\r\n\
            a=rtpmap:111 opus/48000/2\r\n\
            a=mid:0\r\n\
            a=rtcp-mux\r\n\
            a=sendrecv\r\n\
            a=rtcp-mux\r\n\
            a=setup:actpass\r\n\
            a=ice-ufrag:uv50\r\n\
            a=ice-pwd:ib8b\r\n\
            a=fingerprint:sha-256 F3:04:99:7A:51:6A:C4:D7:30:46:B5:69:82:2A:38:D3:37:D9:66:5B:B6:2F:AD:D3:77:DA:F5:09:2C:9E:DF:8B\r\n\
            m=video 4001 UDP/TLS/RTP/SAVPF 96 98\r\n\
            a=rtpmap:96 H264/90000\r\n\
            a=rtpmap:98 VP8/90000\r\n\
            a=mid:1\r\n\
            a=rtcp-mux\r\n\
            a=sendrecv\r\n\
            a=rtcp-mux\r\n\
            a=setup:actpass\r\n\
            a=ice-ufrag:uv50\r\n\
            a=ice-pwd:ib8b\r\n\
            a=fingerprint:sha-256 F3:04:99:7A:51:6A:C4:D7:30:46:B5:69:82:2A:38:D3:37:D9:66:5B:B6:2F:AD:D3:77:DA:F5:09:2C:9E:DF:8B\r\n";

        let answer = leg
            .answer(&offer)
            .await
            .expect("leg answers video offer");
        assert!(
            answer.contains("m=video"),
            "answer lacks a video m-line:\n{}",
            answer
        );
        assert!(
            answer.contains("rtpmap:96 H264/90000"),
            "answer lacks H264 rtpmap:\n{}",
            answer
        );
        assert!(
            !answer.contains("VP8/90000"),
            "answer must apply the H264-only policy:\n{}",
            answer
        );
        assert!(
            answer.contains("a=ssrc:"),
            "answer lacks any a=ssrc (video demux delay):\n{}",
            answer
        );
        let playback_ssrc = sender_ssrc_for_kind(leg.pc(), rustrtc::MediaKind::Audio);
        let playback_attributes = audio_ssrc_suffixes(&answer, playback_ssrc);
        let relay_attributes = audio_ssrc_suffixes(&answer, leg.outbound_audio_ssrc());
        assert_eq!(leg.outbound_audio_ssrc(), playback_ssrc);
        assert_eq!(
            playback_attributes.len(),
            2,
            "WebRTC answer must advertise the playback/sender SSRC (cname + msid)"
        );
        assert!(
            relay_attributes == playback_attributes,
            "WebRTC relay must use the advertised sender SSRC"
        );
        leg.stop();
    }

    #[tokio::test]
    async fn reinvite_draft_leaves_local_answer_uncommitted_until_direction_is_aligned() {
        let leg = LegInner::new("unbridged", &LegConfig::rtp_pcmu(), None).unwrap();
        let offer = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 4000 RTP/AVP 0\r\na=sendrecv\r\n";
        leg.answer(offer).await.unwrap();

        let hold = offer.replace("a=sendrecv", "a=sendonly");
        leg.apply_remote_sdp(&hold, SdpType::Offer).await.unwrap();
        let draft = leg.prepare_answer().await.unwrap();
        assert!(leg.pc().local_description().is_none_or(|desc| desc.sdp_type != SdpType::Pranswer));
        let aligned = negotiate::MediaNegotiator::align_answer_direction_with_offer(&hold, &draft.to_sdp_string());
        let answer = leg.commit_local_answer(&aligned, SdpType::Answer).await.unwrap();
        assert!(answer.lines().any(|line| line == "a=recvonly"));
        assert_eq!(leg.pc().local_description().unwrap().to_sdp_string(), answer);
        assert_eq!(leg.pc().signaling_state(), rustrtc::SignalingState::Stable);
        leg.stop();
    }

    /// Regression: when the caller leg answers an offer whose telephone-event
    /// PTs are not in the local answer (rustrtc's answer formats come from
    /// media_capabilities.audio which excludes telephone-event), the ingress
    /// tap must still detect DTMF on the PTs the remote peer actually sends.
    /// baresip / sipbot both fall back to their offered telephone-event PT
    /// (e.g. 101) even when the answer omits it.
    #[tokio::test]
    async fn caller_leg_detects_dtmf_from_remote_offer_telephone_event_pt() {
        use rustrtc::peer_connection::RtpObserver;
        use rustrtc::rtp::{RtpHeader, RtpPacket};
        use std::net::SocketAddr;

        let cfg = LegConfig {
            volume_stats: Default::default(),
            quality_stats: Default::default(),
            call_id: None,
            root_session_id: None,
            ice_servers: Vec::new(),
            relay_only: false,
            enable_ice_lite: false,
            transport: TransportMode::Rtp,
            codecs: vec![
                CodecInfo {
                    payload_type: 9,
                    codec: CodecType::G722,
                    clock_rate: 8000,
                    channels: 1,
                    fmtp: None,
                },
                CodecInfo {
                    payload_type: 0,
                    codec: CodecType::PCMU,
                    clock_rate: 8000,
                    channels: 1,
                    fmtp: None,
                },
            ],
            video_codecs: Vec::new(),
            rtp_port_range: None,
            external_ips: Vec::new(),
            bind_ips: Vec::new(),
            prefer_ipv6: false,
            cname: Some("dtmf-remote-pt".to_string()),
            comfort_noise: true,
            comfort_noise_level_db: -35.0,
            enable_latching: true,
            probation_max_packets: None,
            inband_dtmf: Default::default(),
            relay_ready_timeout: None,
            ingress_stall_warn_secs: 0,
        };

        let leg = LegInner::new("caller-dtmf", &cfg, None).expect("leg");

        let offer = "v=0\r\n\
            o=- 1 1 IN IP4 10.0.0.1\r\n\
            s=-\r\n\
            c=IN IP4 10.0.0.1\r\n\
            t=0 0\r\n\
            m=audio 8000 RTP/AVP 9 0 101\r\n\
            a=rtpmap:9 G722/8000\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtpmap:101 telephone-event/8000\r\n\
            a=fmtp:101 0-16\r\n";

        let _answer = leg
            .answer(offer)
            .await
            .expect("leg answers baresip/sipbot offer");

        let tap = leg.ingress_tap();
        let mut rx = tap.subscribe_dtmf();
        let addr: SocketAddr = "127.0.0.1:5000".parse().unwrap();

        // DTMF "5" on PT 101 — the PT offered by a baresip / sipbot caller.
        let pkt = RtpPacket::new(RtpHeader::new(101, 1, 0, 1234), vec![5u8, 0x80, 10, 0xA0]);
        tap.on_ingress(&pkt, addr);
        let ev = rx
            .try_recv()
            .expect("DTMF on offered PT 101 must be detected after answer");
        assert_eq!(ev.digit, '5');

        leg.stop();
    }
}

#[cfg(test)]
mod p24_uac_test {
    use super::*;

    #[tokio::test]
    async fn uac_leg_apply_answer_after_own_offer() {
        // A leg generates its own offer (UAC), then applies a remote answer with
        // a codec it offered. This mirrors RWI originate's callee leg.
        let mut cfg = LegConfig::rtp_pcmu();
        cfg.codecs.insert(0, CodecInfo {
            codec: CodecType::PCMA, payload_type: 8, clock_rate: 8000, channels: 1, fmtp: None,
        });
        let leg = LegInner::new("uac", &cfg, None).unwrap();
        let offer = leg.create_offer().await.expect("offer");
        assert!(!offer.is_empty());

        // Build a PCMU answer like the remote peer would produce.
        let answer = format!(
            "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 4000 RTP/AVP 0 101\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:101 telephone-event/8000\r\na=sendrecv\r\n"
        );
        leg
            .apply_remote_sdp(&answer, rustrtc::SdpType::Answer)
            .await
            .expect("apply answer");
        let resume = leg.negotiated_local_sdp().unwrap();
        let offered = SessionDescription::parse(SdpType::Offer, &offer).unwrap();
        let audio = &resume.media_sections[0];
        assert_eq!(audio.port, offered.media_sections[0].port, "keep this leg's local port");
        assert!(offered.media_sections[0].formats.contains(&"8".to_owned()));
        assert_eq!(audio.formats.first().map(String::as_str), Some("0"));
        assert!(!audio.formats.contains(&"8".to_owned()), "do not re-offer rejected PCMA");
        let p = leg.negotiated().expect("negotiated profile");
        assert!(
            p.audio.is_some(),
            "audio profile must be set after apply answer"
        );
        assert_eq!(
            p.audio.as_ref().map(|a| a.codec),
            Some(audio_codec::CodecType::PCMU)
        );
        // The outbound DTMF payload type must be synced from the negotiated
        // profile (RFC 4733 telephone-event on PT 101).
        let send_state = leg.dtmf_send.lock();
        assert_eq!(send_state.dtmf_pt, Some(101));
        assert_eq!(send_state.next_timestamp, None);
    }

    /// Field-report repro fingerprint: recording-anchored MediaBridge builds
    /// plain-RTP legs via `LegInner` (not `RtpTrackBuilder`). The offer must be
    /// acceptable to strict SIP softphones without BUNDLE and rtcp-mux: a
    /// distinct port per m-line (RFC 8843 §7.2), an RTCP port with the
    /// rtcp-mux offer (RFC 5761 §5.1.1), and no `m=application` datachannel.
    #[tokio::test]
    async fn plain_rtp_av_offer_works_without_bundle_and_rtcp_mux() {
        let cfg = LegConfig {
            volume_stats: Default::default(),
            quality_stats: Default::default(),
            call_id: None,
            root_session_id: None,
            ice_servers: Vec::new(),
            relay_only: false,
            enable_ice_lite: false,
            transport: TransportMode::Rtp,
            codecs: vec![CodecInfo {
                payload_type: 0,
                codec: CodecType::PCMU,
                clock_rate: 8000,
                channels: 1,
                fmtp: None,
            }],
            video_codecs: vec![rustrtc::config::VideoCapability {
                payload_type: 99,
                codec_name: "H264".to_string(),
                clock_rate: 90000,
                fmtp: Some("packetization-mode=1;profile-level-id=42e01f".to_string()),
                rtcp_fbs: vec![],
                rtx_payload_type: None,
            }],
            rtp_port_range: Some((20000, 20100)),
            external_ips: vec!["127.0.0.1".parse().unwrap()],
            bind_ips: vec!["127.0.0.1".parse().unwrap()],
            prefer_ipv6: false,
            cname: Some("repro".to_string()),
            comfort_noise: false,
            comfort_noise_level_db: -35.0,
            enable_latching: true,
            probation_max_packets: None,
            inband_dtmf: Default::default(),
            relay_ready_timeout: None,
            ingress_stall_warn_secs: 0,
        };
        let leg = LegInner::new("plain-rtp-av", &cfg, None).expect("leg");
        let offer = leg.create_offer().await.expect("offer");
        println!("plain RTP A/V offer:\n{offer}");
        // Upstream 0.6.x's `sip()` prefab (Balanced + Negotiate) keeps the
        // strict-SIP compat points: no bundle-only m-lines, an RTCP port per
        // m-line (RFC 5761 §5.1.1), no datachannel section.
        assert!(
            !offer.contains("a=bundle-only"),
            "a peer without BUNDLE rejects bundle-only m-lines:\n{offer}"
        );
        assert_eq!(
            offer.matches("a=rtcp-mux").count(),
            offer.matches("a=rtcp:").count(),
            "a peer without rtcp-mux needs an RTCP port on each m-line:\n{offer}"
        );
        assert!(
            !offer.contains("m=application"),
            "m=application causes 488 on strict SIP phones:\n{offer}"
        );
        assert!(
            !offer.contains("a=group:BUNDLE"),
            "plain SIP offers must not propose BUNDLE:\n{offer}"
        );
        assert!(
            !offer.contains("a=mid:"),
            "plain SIP offers without BUNDLE must not emit a=mid:\n{offer}"
        );
        assert_eq!(
            offer.lines().filter(|l| l.starts_with("a=rtcp:")).count(),
            2,
            "each m-line advertises its RTCP port (Negotiate):\n{offer}"
        );
        let audio_port = offer
            .lines()
            .find(|l| l.starts_with("m=audio "))
            .and_then(|l| l.split_whitespace().nth(1));
        let video_port = offer
            .lines()
            .find(|l| l.starts_with("m=video "))
            .and_then(|l| l.split_whitespace().nth(1));
        assert!(
            audio_port.is_some() && video_port.is_some() && audio_port != video_port,
            "audio/video must use distinct ports:\n{offer}"
        );
        leg.stop();
    }
}

#[cfg(test)]
mod ice_lite_tests {
    use super::*;
    use rustrtc::Connectivity;

    fn rtp_cfg(enable_ice_lite: bool) -> LegConfig {
        LegConfig {
            call_id: None,
            root_session_id: None,
            enable_ice_lite,
            ..LegConfig::rtp_pcmu()
        }
    }

    /// ICE-lite answering: a plain-RTP leg configured with `enable_ice_lite`
    /// must answer a remote offer with a session-level `a=ice-lite` plus the
    /// ICE credentials/candidates a full-ICE peer needs to run its checks
    /// against us (the Teams Direct Routing / strict-SBC scenario).
    #[tokio::test]
    async fn rtp_leg_answers_with_ice_lite_attributes() {
        let leg = LegInner::new("ice-lite-leg", &rtp_cfg(true), None).expect("leg");
        let remote_offer = "v=0\r\n\
            o=- 1 2 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            c=IN IP4 127.0.0.1\r\n\
            t=0 0\r\n\
            m=audio 4000 RTP/AVP 0 101\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtpmap:101 telephone-event/8000\r\n\
            a=sendrecv\r\n";
        let answer = leg
            .answer(remote_offer)
            .await
            .expect("apply offer");
        assert!(
            answer.contains("a=ice-lite"),
            "answer must advertise a=ice-lite:\n{answer}"
        );
        assert!(
            answer.contains("a=ice-ufrag"),
            "ice-lite answer must carry ICE credentials:\n{answer}"
        );
        assert!(
            answer.contains("a=ice-pwd"),
            "ice-lite answer must carry ICE credentials:\n{answer}"
        );
        assert!(
            answer.contains("a=candidate"),
            "ice-lite answer must carry candidates for the remote checks:\n{answer}"
        );
        leg.stop();
    }

    /// SDES-SRTP legs (Linphone over TLS) answer as ICE-lite too, so a
    /// full-ICE phone can prove a path when its c= is unreachable (an IPv6
    /// address to an IPv4-only server).
    #[tokio::test]
    async fn srtp_leg_answers_with_ice_lite_attributes() {
        let cfg = LegConfig {
            call_id: None,
            transport: TransportMode::Srtp,
            enable_ice_lite: true,
            ..LegConfig::rtp_pcmu()
        };
        let leg = LegInner::new("ice-lite-srtp", &cfg, None).expect("leg");
        let remote_offer = "v=0\r\n\
            o=- 1 2 IN IP6 2001:db8::1\r\n\
            s=-\r\n\
            c=IN IP6 2001:db8::1\r\n\
            t=0 0\r\n\
            m=audio 4000 RTP/SAVP 0 101\r\n\
            a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:a976SJLwniPcMiUP27gdcLYYcPm0bHZcghV84DsK\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtpmap:101 telephone-event/8000\r\n\
            a=ice-ufrag:phon\r\n\
            a=ice-pwd:phonepasswordphonepassword\r\n\
            a=candidate:1 1 UDP 2130706431 127.0.0.1 4002 typ host\r\n\
            a=sendrecv\r\n";
        let answer = leg
            .answer(remote_offer)
            .await
            .expect("apply offer");
        for attr in ["a=ice-lite", "a=ice-ufrag", "a=ice-pwd", "a=candidate", "a=crypto"] {
            assert!(answer.contains(attr), "answer must have {attr}:\n{answer}");
        }
        leg.stop();
    }

    /// The offer path carries the same attributes — outbound trunk legs with
    /// the flag on behave as ICE-lite toward their peer too.
    #[tokio::test]
    async fn rtp_leg_offers_with_ice_lite_attributes() {
        let leg = LegInner::new("ice-lite-uac", &rtp_cfg(true), None).expect("leg");
        let offer = leg.create_offer().await.expect("offer");
        assert!(
            offer.contains("a=ice-lite"),
            "offer must advertise a=ice-lite:\n{offer}"
        );
        assert!(
            offer.contains("a=ice-ufrag") && offer.contains("a=candidate"),
            "ice-lite offer must carry credentials and candidates:\n{offer}"
        );
        leg.stop();
    }

    /// Default (flag off) keeps the legacy plain-RTP answer: no ICE
    /// attributes at all — existing deployments must be unaffected.
    #[tokio::test]
    async fn rtp_leg_default_answer_has_no_ice_attributes() {
        let leg = LegInner::new("plain-leg", &rtp_cfg(false), None).expect("leg");
        let remote_offer = "v=0\r\n\
            o=- 1 2 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            c=IN IP4 127.0.0.1\r\n\
            t=0 0\r\n\
            m=audio 4000 RTP/AVP 0 101\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=sendrecv\r\n";
        let answer = leg
            .answer(remote_offer)
            .await
            .expect("apply offer");
        assert!(
            !answer.contains("a=ice-lite")
                && !answer.contains("a=ice-ufrag")
                && !answer.contains("a=candidate"),
            "default answer must not contain ICE attributes:\n{answer}"
        );
        leg.stop();
    }

    /// WebRTC legs must be unaffected by the flag: `build_rtc_config` forces
    /// it off because browsers require full ICE + DTLS.
    #[tokio::test]
    async fn build_rtc_config_forces_ice_lite_off_for_webrtc() {
        let cfg = LegConfig {
            call_id: None,
            root_session_id: None,
            transport: TransportMode::WebRtc,
            /* ice-lite rides connectivity */ enable_ice_lite: true,
            ..LegConfig::rtp_pcmu()
        };
        let rtc = build_rtc_config(&cfg);
        assert_eq!(
            rtc.connectivity,
            Connectivity::Ice,
            "WebRTC legs must keep full ICE regardless of the flag"
        );
        let rtc_rtp = build_rtc_config(&rtp_cfg(true));
        assert_eq!(
            rtc_rtp.connectivity,
            Connectivity::IceLite,
            "RTP legs honor the flag"
        );
        let rtc_srtp = build_rtc_config(&LegConfig {
            call_id: None,
            root_session_id: None,
            transport: TransportMode::Srtp,
            /* ice-lite rides connectivity */ enable_ice_lite: true,
            ..LegConfig::rtp_pcmu()
        });
        assert_eq!(
            rtc_srtp.connectivity,
            Connectivity::IceLite,
            "SDES/Srtp legs honor the flag"
        );
    }

    /// The `RtpTrackBuilder` path (used for callee legs and REFER offers)
    /// mirrors the same mode guard.
    #[tokio::test]
    async fn rtp_track_builder_forces_ice_lite_off_for_webrtc() {
        let track = crate::RtpTrackBuilder::new("probe".to_string())
            .with_mode(TransportMode::WebRtc)
            .with_ice_lite(true)
            .build();
        let pc = track.get_peer_connection().await.expect("pc");
        assert_eq!(pc.config().connectivity, Connectivity::Ice);
    }

    #[tokio::test]
    async fn offered_audio_pt_map_works_before_and_after_negotiation() {
        let mut cfg = LegConfig::rtp_pcmu();
        cfg.codecs = vec![
            CodecInfo {
                payload_type: 106,
                codec: CodecType::Opus,
                clock_rate: 48_000,
                channels: 2,
                fmtp: None,
            },
            CodecInfo {
                payload_type: 18,
                codec: CodecType::G729,
                clock_rate: 8000,
                channels: 1,
                fmtp: None,
            },
            CodecInfo {
                payload_type: 0,
                codec: CodecType::PCMU,
                clock_rate: 8000,
                channels: 1,
                fmtp: None,
            },
            CodecInfo {
                payload_type: 102,
                codec: CodecType::TelephoneEvent,
                clock_rate: 8000,
                channels: 1,
                fmtp: Some("0-16".to_string()),
            },
        ];
        let leg = LegInner::new("uac", &cfg, None).expect("leg");
        let _offer = leg.create_offer().await.expect("create_offer");

        // Before answer arrives: negotiated() is still None, but offered_audio_pt_map()
        // already knows all offered audio PTs (including dynamic Opus 106) and excludes DTMF.
        assert!(leg.negotiated().is_none());
        let pre_answer = leg.offered_audio_pt_map();
        assert_eq!(pre_answer.get(&106), Some(&CodecType::Opus));
        assert_eq!(pre_answer.get(&18), Some(&CodecType::G729));
        assert_eq!(pre_answer.get(&0), Some(&CodecType::PCMU));
        assert_eq!(pre_answer.get(&102), None);

        // After answer narrows to G.729 (PT 18) only: offered_audio_pt_map() still
        // returns the full offer PT map.
        let answer_sdp = "v=0\r\n\
            o=- 2 2 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            c=IN IP4 127.0.0.1\r\n\
            t=0 0\r\n\
            m=audio 26186 RTP/AVP 18 102\r\n\
            a=rtpmap:18 G729/8000\r\n\
            a=rtpmap:102 telephone-event/8000\r\n\
            a=sendrecv\r\n";
        leg.apply_remote_sdp(answer_sdp, SdpType::Answer)
            .await
            .expect("apply_remote_sdp");
        assert_eq!(
            leg.negotiated().unwrap().audio.unwrap().codec,
            CodecType::G729
        );
        let post_answer = leg.offered_audio_pt_map();
        assert_eq!(post_answer.get(&18), Some(&CodecType::G729));
        assert_eq!(post_answer.get(&0), Some(&CodecType::PCMU));
        assert_eq!(post_answer.get(&106), Some(&CodecType::Opus));
        assert_eq!(post_answer.get(&102), None);
        leg.stop();
    }
}
