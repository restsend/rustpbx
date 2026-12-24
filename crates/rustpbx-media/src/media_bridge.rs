//! Per-session media facade (2-party B2BUA). Owns exactly two legs — `A` and
//! `B` — and wires them together via the unified [`EgressSource`]:
//!
//! - same negotiated codec → [`EgressSource::RewriteRelay`] (transport-level
//!   zero-copy relay; ICE send channel exclusively owned by the rewrite bridge)
//! - differing codecs → [`EgressSource::TranscodePeer`] (pull from the peer's
//!   receiver track, decode, auto-resample, re-encode)
//!
//! Legs can be swapped atomically ([`Self::replace_leg`] — e.g. call transfer /
//! REFER); if a route is active the codec is re-evaluated automatically and
//! the mode switches fast-path ↔ transcode.
//!
//! MCU / conference mixing is **not** this bridge's concern — it is handled by
//! `conference_mixer` / `conference_media_bridge` upstream.
//!
//! ## Concurrency
//! `MediaBridge` has a single owner (the session) and mutating methods take
//! `&mut self`, so the borrow checker serializes control flow — no `Mutex` is
//! needed. Hot-path state (taps, egress pipelines) lives inside each `Leg` and
//! is lock-free.

use crate::spawn_inherited;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::time::Duration;

use crate::negotiate::TransportMode;
use anyhow::{Result, anyhow};
use audio_codec::create_decoder;
use rustrtc::rtx::RtxSenderConfig;
use rustrtc::transports::rtp::RtpRtxRewrite;
use rustrtc::{MediaKind, RtpRewriteBridgeOptions, RtpRewriteRule, media::MediaStreamTrack};
use tokio::sync::{broadcast, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::egress::EgressSource;
use crate::ingress_tap::{DtmfEvent, PacketDirection};
use crate::leg::Leg;
use crate::negotiate::{NegotiatedLegProfile, NegotiatedVideoCodec};

/// Which side of the 2-party bridge a leg occupies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LegSide {
    /// First selected endpoint (the caller in a normal proxy call).
    A,
    /// Second selected endpoint; it may be any dynamic leg.
    B,
}

impl LegSide {
    pub fn opposite(self) -> Self {
        match self {
            LegSide::A => LegSide::B,
            LegSide::B => LegSide::A,
        }
    }
}

pub use crate::leg::{PlaybackHandle, PlaybackResult};

struct BridgedLeg {
    profile: NegotiatedLegProfile,
    video_rtx: Option<VideoRelayRtx>,
}

/// Per-session 2-party media bridge.
pub struct MediaBridge {
    session_id: String,
    leg_a: Option<Leg>,
    leg_b: Option<Leg>,
    route_active: bool,
    /// Set by [`Self::detach_route`] when playback tears an ACTIVE route down,
    /// cleared when the route is re-armed or explicitly unbridged. Lets the
    /// session's `ResumeMedia` restore only routes that playback itself broke
    /// (an explicit `Unbridge` must stay unbridged).
    detached_for_playback: bool,
    dtmf_bus: broadcast::Sender<(crate::leg_id::LegId, DtmfEvent)>,
    /// Root cancel token for all spawned sub-tasks (DTMF forwarders).
    root_cancel: CancellationToken,
    /// Cancellation for the transcode-mode DTMF crossing task (regenerated
    /// per `bridge()`; cancelled when the route re-arms as a wire relay or
    /// unbridges — the relay passthrough owns DTMF delivery there).
    dtmf_crossing_cancel: Option<CancellationToken>,
    /// Per-leg cancel tokens for the `wire_leg` monitoring tasks. Cancelled
    /// when the leg is replaced (`replace_leg`) or the bridge is closed, so
    /// old monitoring tasks never leak across transfers / REFERs.
    leg_wire_cancels: HashMap<LegSide, CancellationToken>,
    /// Cancellation token for the current batch of RTCP-relay forwarder
    /// tasks (`wire_rtcp_sender_forward`). Regenerated on every `bridge()`
    /// fast-path activation; the previous batch is cancelled so those tasks
    /// exit promptly instead of pinning replaced legs (and their
    /// PeerConnections) alive for the rest of the session.
    rtcp_cancel: Option<CancellationToken>,
    /// Live count of RTCP-relay forwarder tasks (observability / leak
    /// regression tests). Incremented on spawn, decremented on task exit.
    rtcp_forwarder_count: Arc<AtomicUsize>,
    /// Profiles and RTX streams used by the last successful bridge activation.
    last_bridged: Option<[BridgedLeg; 2]>,
    /// Snapshot of the current legs, readable from the background 5s stats
    /// task without borrowing `&mut self`. Kept in sync by `replace_leg` /
    /// `teardown`.
    legs_shared: Arc<parking_lot::Mutex<(Option<Leg>, Option<Leg>)>>,
    /// Latch fired when a fast-path relay arming attempt fails (e.g. a WebRTC
    /// leg's DTLS/SRTP transport never became ready). The session monitors it
    /// via [`Self::relay_arm_failed_rx`] and re-bridges in transcode mode so
    /// the call keeps media. `watch` persists the latest value, so a
    /// notification that fires before the session starts waiting is never lost.
    relay_arm_failed: watch::Sender<bool>,
    /// Set once the bridge has fallen back to transcoding. Prevents `bridge()`
    /// from re-selecting the relay for the rest of the session (the relay
    /// already proved it cannot be armed).
    force_transcode: bool,
    /// Media-health snapshot channel + stall state, shared with the 5s
    /// sampler task. The session monitors [`Self::health_rx`] to write
    /// call-trace events and fire `proxy.media_stalled`.
    health: Arc<HealthShared>,
}

/// Shared media-health state between the bridge and its sampler task.
struct HealthShared {
    /// Latest snapshot; `None` until the first tick with at least one leg.
    tx: watch::Sender<Option<Arc<crate::media_health::MediaHealthSnapshot>>>,
    /// Instant the route became active (both legs accepted); reset on
    /// unbridge. The stall window is measured from this.
    route_activated_at: parking_lot::Mutex<Option<std::time::Instant>>,
    /// Zero-inbound-RTP window before a leg is flagged stalled.
    stall_detect: parking_lot::RwLock<Duration>,
    quality_stats: crate::quality_stats::QualityStatsConfig,
}

impl HealthShared {
    fn new(quality_stats: crate::quality_stats::QualityStatsConfig) -> Arc<Self> {
        let (tx, _) = watch::channel(None);
        Arc::new(Self {
            tx,
            quality_stats,
            route_activated_at: parking_lot::Mutex::new(None),
            stall_detect: parking_lot::RwLock::new(
                crate::media_health::DEFAULT_STALL_DETECT,
            ),
        })
    }
}

impl MediaBridge {
    pub fn new(session_id: impl Into<String>) -> Self {
        Self::new_with_quality_stats(session_id, Default::default())
    }

    pub fn new_with_quality_stats(
        session_id: impl Into<String>,
        quality_stats: crate::quality_stats::QualityStatsConfig,
    ) -> Self {
        let (dtmf_bus, _) = broadcast::channel(8);
        let legs_shared = Arc::new(parking_lot::Mutex::new((None, None)));
        let cancel = CancellationToken::new();
        let session = session_id.into();
        crate::telemetry::MediaTelemetry::register_bridge();
        let (relay_arm_failed, _) = watch::channel(false);
        let health = HealthShared::new(quality_stats);
        spawn_bridge_stats_task(
            session.clone(),
            Arc::clone(&legs_shared),
            Arc::clone(&health),
            cancel.child_token(),
        );
        Self {
            session_id: session,
            leg_a: None,
            leg_b: None,
            route_active: false,
            detached_for_playback: false,
            dtmf_bus,
            root_cancel: cancel,
            dtmf_crossing_cancel: None,
            leg_wire_cancels: HashMap::new(),
            rtcp_cancel: None,
            rtcp_forwarder_count: Arc::new(AtomicUsize::new(0)),
            last_bridged: None,
            legs_shared,
            relay_arm_failed,
            force_transcode: false,
            health,
        }
    }

    /// Subscribe to the latest media-health snapshot (published every 5 s
    /// sampler tick). `None` until the first tick with at least one leg.
    pub fn health_rx(
        &self,
    ) -> watch::Receiver<Option<Arc<crate::media_health::MediaHealthSnapshot>>> {
        self.health.tx.subscribe()
    }

    /// Override the zero-inbound-RTP stall window (default
    /// [`crate::media_health::DEFAULT_STALL_DETECT`]).
    pub fn set_stall_detect(&self, window: Duration) {
        *self.health.stall_detect.write() = window;
    }

    pub fn leg(&self, side: LegSide) -> Option<Leg> {
        match side {
            LegSide::A => self.leg_a.clone(),
            LegSide::B => self.leg_b.clone(),
        }
    }

    /// Resolve a logical leg to its current slot; slot names are local to this bridge.
    pub fn side_for_leg(&self, id: &crate::leg_id::LegId) -> Option<LegSide> {
        [LegSide::A, LegSide::B].into_iter()
            .find(|side| self.leg(*side).is_some_and(|peer| peer.id() == id))
    }

    pub fn leg_for_id(&self, id: &crate::leg_id::LegId) -> Option<Leg> {
        self.side_for_leg(id).and_then(|side| self.leg(side))
    }

    /// Detach a selected leg without stopping it; the session registry owns its lifecycle.
    pub fn detach_leg(&mut self, id: &crate::leg_id::LegId) {
        let Some(side) = self.side_for_leg(id) else {
            return;
        };
        match side {
            LegSide::A => self.leg_a = None,
            LegSide::B => self.leg_b = None,
        }
        if let Some(cancel) = self.leg_wire_cancels.remove(&side) {
            cancel.cancel();
        }
        self.last_bridged = None;
        *self.legs_shared.lock() = (self.leg_a.clone(), self.leg_b.clone());
    }

    /// A selected peer's output was overridden (for example by mute or playback).
    /// Keep the pair and other direction alive, but rebuild routing on the next bridge request.
    pub fn invalidate_route_cache(&mut self) {
        self.last_bridged = None;
    }

    /// True when a P2P route is currently active between A and B.
    pub fn is_bridged(&self) -> bool {
        self.route_active
    }

    /// Number of live RTCP-relay forwarder tasks (observability / leak
    /// regression tests). Returns to the per-activation count (0 after
    /// `unbridge`, 2 for an audio-only bridge) once cancelled generations
    /// have exited.
    pub fn active_rtcp_forwarders(&self) -> usize {
        self.rtcp_forwarder_count.load(Ordering::Relaxed)
    }

    /// Monitor RTP activity for each selected peer and forward compatibility
    /// DTMF events. The transport counter advances before fast-path forwarding.
    fn wire_leg(&mut self, side: LegSide, leg: &Leg) {
        // Cancel any prior monitor task for this side first (e.g. after a
        // transfer / REFER replaced the leg) so old tasks don't leak and keep
        // the old PeerConnection / IngressTap / RTP timeout state alive.
        if let Some(old) = self
            .leg_wire_cancels
            .insert(side, self.root_cancel.child_token())
        {
            old.cancel();
        }
        let cancel = self
            .leg_wire_cancels
            .get(&side)
            .cloned()
            .expect("just inserted");
        let mut rx = leg.subscribe_dtmf();
        let pc = leg.pc().clone();
        let timeout = leg.rtp_timeout_state();
        let leg_ref = leg.clone();
        let bus = self.dtmf_bus.clone();
        let leg_id = leg.id().clone();
        spawn_inherited(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(100));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last_count = pc.received_rtp_packets();
            // Only poll the 100ms interval while a timeout is actually armed.
            // Most legs never arm one (plain P2P), so polling unconditionally
            // would wake 1600 tasks at 10 Hz for nothing. The arm/resume paths
            // notify `timeout.armed`, waking this loop to resume polling.
            let mut monitoring = false;
            loop {
                let armed = timeout.armed_at.lock().is_some();
                if armed && !monitoring {
                    monitoring = true;
                    interval.reset();
                    last_count = pc.received_rtp_packets();
                } else if !armed {
                    monitoring = false;
                }
                let monitor: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> =
                    if monitoring {
                        Box::pin(async {
                            interval.tick().await;
                        })
                    } else {
                        Box::pin(timeout.armed.notified())
                    };
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    ev = rx.recv() => match ev {
                        Ok(ev) if ev.direction == PacketDirection::Ingress => {
                            let _ = bus.send((leg_id.clone(), ev));
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                    _ = monitor => {
                        if !armed || !monitoring {
                            continue;
                        }
                        if !timeout.active.load(Ordering::Relaxed)
                            || timeout.app_paused.load(Ordering::Relaxed)
                        {
                            // Idle / paused / app-suppressed — keep the baseline
                            // in sync.
                            last_count = pc.received_rtp_packets();
                            continue;
                        }
                        let current = pc.received_rtp_packets();
                        if current != last_count {
                            // New packet arrived → reset the countdown.
                            last_count = current;
                            *timeout.armed_at.lock() = Some(std::time::Instant::now());
                            continue;
                        }
                        // No new packets — fire if the duration has elapsed.
                        let dur = std::time::Duration::from_millis(
                            timeout.duration_ms.load(Ordering::Relaxed),
                        );
                        let armed_at = timeout.armed_at.lock();
                        if let Some(start) = *armed_at {
                            if start.elapsed() >= dur {
                                drop(armed_at);
                                leg_ref.fire_rtp_timeout();
                            }
                        }
                    }
                }
            }
        });
    }

    /// Place (or replace) a leg. If a route is already active, the codec is
    /// re-evaluated and the mode switches fast-path ↔ transcode as needed.
    /// Use this for call transfer / REFER.
    pub async fn replace_leg(&mut self, side: LegSide, new_leg: Leg) {
        self.wire_leg(side, &new_leg);
        let old = match side {
            LegSide::A => self.leg_a.replace(new_leg),
            LegSide::B => self.leg_b.replace(new_leg),
        };
        *self.legs_shared.lock() = (self.leg_a.clone(), self.leg_b.clone());
        // The replaced leg is no longer part of this bridge (transfer /
        // REFER). Stop its PeerConnection NOW so ICE/DTLS/SRTP resources are
        // released even while other Arc holders (e.g. a still-exiting RTCP
        // relay task, cancelled via `rtcp_cancel`) linger on the wrapper.
        if let Some(old) = old {
            old.stop();
        }
        // The replaced leg's RTCP forwarders reference the old transport(s).
        // Cancel that generation now: if the new leg is not yet negotiated,
        // `bridge()` below returns early without regenerating the token, so
        // without this the old tasks would keep pinning the replaced leg.
        if let Some(old) = self.rtcp_cancel.take() {
            old.cancel();
        }
        if self.route_active {
            // The leg instance changed (e.g. transfer swaps the B leg to a new
            // peer). Clear the idempotency cache so `bridge()` rebuilds the
            // relay even when the negotiated codec pair is unchanged — otherwise
            // the fast-path rewrite still targets the replaced leg's transport.
            self.last_bridged = None;
            if let Err(e) = self.bridge().await {
                warn!(session = %self.session_id, error = %e, "re-bridge after leg replacement failed");
            }
        }
    }

    /// Release the selected pair without stopping registry-owned peers.
    /// A lone caller can continue application playback after this.
    pub async fn clear_selection(&mut self) -> Result<()> {
        self.unbridge().await?;
        self.leg_a = None;
        self.leg_b = None;
        self.detached_for_playback = false;
        *self.legs_shared.lock() = (None, None);
        Ok(())
    }

    /// Select two existing peers without closing either displaced peer.
    /// Their lifetime belongs to the call's leg registry, not the route.
    pub async fn select_pair(&mut self, a: Leg, b: Leg) -> Result<()> {
        if a.id() == b.id() {
            anyhow::bail!("Cannot bridge a peer to itself");
        }
        if self.leg_a.as_ref().is_some_and(|old| Arc::ptr_eq(old, &a))
            && self.leg_b.as_ref().is_some_and(|old| Arc::ptr_eq(old, &b))
        {
            return Ok(());
        }
        self.unbridge().await?;
        self.wire_leg(LegSide::A, &a);
        self.wire_leg(LegSide::B, &b);
        self.leg_a = Some(a);
        self.leg_b = Some(b);
        *self.legs_shared.lock() = (self.leg_a.clone(), self.leg_b.clone());
        Ok(())
    }

    pub fn dtmf_bus(&self) -> broadcast::Receiver<(crate::leg_id::LegId, DtmfEvent)> {
        self.dtmf_bus.subscribe()
    }

    // ── Routing ──────────────────────────────────────────────────────────

    /// Bridge A ↔ B. Both legs must exist and be answered (gate open). Selects
    /// [`EgressSource::RewriteRelay`] when the negotiated audio codecs match
    /// AND the legs share a video codec (or neither negotiated video);
    /// otherwise [`EgressSource::TranscodePeer`] (audio-only — video cannot be
    /// relayed without a common codec and is never transcoded). WebRTC legs
    /// are supported on the fast path: the rewrite bridge runs at the
    /// plaintext boundary, so SRTP is decrypted/encrypted per leg and
    /// matching codecs still relay zero-copy.
    pub async fn bridge(&mut self) -> Result<()> {
        let (la, lb) = (self.leg_a.clone(), self.leg_b.clone());
        let (Some(la), Some(lb)) = (la, lb) else {
            return Ok(()); // not both legs present yet
        };
        if la.is_gated() || lb.is_gated() {
            return Ok(()); // both must answer (accept) first
        }
        let (Some(pa), Some(pb)) = (la.negotiated(), lb.negotiated()) else {
            return Ok(()); // SDP not applied yet
        };
        let (Some(ca), Some(cb)) = (pa.audio.as_ref(), pb.audio.as_ref()) else {
            return Ok(());
        };
        let direct_audio = ca.can_relay_to(cb) && !self.force_transcode;
        let pair_supports_rtx = direct_audio
            && pa.video.iter().any(|codec| codec.rtx_payload_type.is_some())
            && pb.video.iter().any(|codec| codec.rtx_payload_type.is_some());
        let [a_rtx, b_rtx] = if pair_supports_rtx {
            [VideoRelayRtx::from_leg(&la), VideoRelayRtx::from_leg(&lb)]
        } else {
            [None, None]
        };
        if self.route_active
            && self
                .last_bridged
                .as_ref()
                .is_some_and(|[last_a, last_b]| {
                    last_a.profile == pa
                        && last_b.profile == pb
                        && last_a.video_rtx == a_rtx
                        && last_b.video_rtx == b_rtx
                })
        {
            return Ok(());
        }
        // The new setup can fail partway through re-arming. Let the next
        // activation attempt rebuild both directions in that case.
        self.last_bridged = None;

        // Video relay match: a wire-compatible codec common to both legs.
        // Relay at the transport level; incompatible video cannot be transcoded.
        let video_match =
            crate::negotiate::MediaNegotiator::find_common_video_codec(&pa.video, &pb.video);

        let video_mismatch = (!pa.video.is_empty() || !pb.video.is_empty()) && video_match.is_none();
        let a_transport = TransportMode::of(la.pc().config());
        let b_transport = TransportMode::of(lb.pc().config());
        let has_webrtc_leg =
            a_transport == TransportMode::WebRtc || b_transport == TransportMode::WebRtc;

        if video_mismatch {
            warn!(
                session = %self.session_id,
                a_video = ?pa.video.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(),
                b_video = ?pb.video.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(),
                "legs share no video codec — degrading to audio-only"
            );
        }

        if direct_audio {
            // ── fast-path: transport-level zero-copy relay ──
            debug!(session = %self.session_id, codec = ?ca.codec, "MBRIDGE fast-path relay"); // Rewrite the forwarded packet's header to the destination leg's
            // negotiated SSRC / PT, and strip WebRTC extension headers when the
            // destination is plain RTP.
            //
            // All output paths share the destination sender's SSRC and sequence.
            let a_out_ssrc = la.outbound_audio_ssrc();
            let b_out_ssrc = lb.outbound_audio_ssrc();
            let a_video_ssrc = crate::leg::sender_ssrc_for_kind(la.pc(), rustrtc::MediaKind::Video);
            let b_video_ssrc = crate::leg::sender_ssrc_for_kind(lb.pc(), rustrtc::MediaKind::Video);
            // SDES-MID (ext id, value) per destination m-line: audio rules stamp
            // the audio mid, video rules the video mid — so a WebRTC receiver
            // demuxes audio vs video to the correct tracks (a direction-level
            // single mid would stamp audio's mid onto video packets and break
            // one-way video).
            let a_audio_mid = sdes_mid_for_kind(&la, MediaKind::Audio);
            let b_audio_mid = sdes_mid_for_kind(&lb, MediaKind::Audio);
            let a_video_mid = sdes_mid_for_kind(&la, rustrtc::MediaKind::Video);
            let b_video_mid = sdes_mid_for_kind(&lb, rustrtc::MediaKind::Video);

            // RFC 4733 DTMF payload-type remaps: map any source telephone-event
            // PT that the destination leg did not negotiate onto the destination's
            // preferred telephone-event PT (covers differing PTs as well as
            // multi-PT WebRTC legs sending 8 kHz PT 126 to a SIP leg on PT 101).
            let dtmf_a_to_b = dtmf_relay_maps(&pa, &pb, ca.payload_type);
            let dtmf_b_to_a = dtmf_relay_maps(&pb, &pa, cb.payload_type);

            // DTMF agreement check: a shared telephone-event PT is forwarded
            // raw (no remap possible), so the two legs must agree on its clock
            // rate too, otherwise relayed events carry the wrong timestamp /
            // duration interpretation. Some endpoints (e.g. SipBot's
            // telephone-event injection) answer telephone-event at a different
            // rate than the one offered; warn so the mismatch is visible.
            if let (Some(a), Some(b)) = (pa.dtmf.as_ref(), pb.dtmf.as_ref()) {
                if a.clock_rate != b.clock_rate {
                    warn!(
                        session = %self.session_id,
                        a_pt = a.payload_type,
                        a_clock = a.clock_rate,
                        b_pt = b.payload_type,
                        b_clock = b.clock_rate,
                        "DTMF telephone-event clock rates disagree between legs; relayed DTMF may be mistimed"
                    );
                }
            }
            for (side, leg) in [("a", &la), ("b", &lb)] {
                let profile = leg.negotiated();
                if let (Some(dtmf), Some(audio)) = (
                    profile.as_ref().and_then(|p| p.dtmf.as_ref()),
                    profile.as_ref().and_then(|p| p.audio.as_ref()),
                ) && dtmf.clock_rate != audio.clock_rate
                {
                    warn!(
                        session = %self.session_id,
                        side,
                        dtmf_pt = dtmf.payload_type,
                        dtmf_clock = dtmf.clock_rate,
                        audio_clock = audio.clock_rate,
                        "DTMF telephone-event clock rate does not match the leg audio codec clock (RFC 4733)"
                    );
                }
            }

            // Build one logical rule table per direction. Leg arming installs
            // it once for a BUNDLE source, or partitions it across separate
            // audio/video source transports for non-BUNDLE.
            let audio_a_to_b = audio_relay_rules(
                b_out_ssrc,
                (ca.payload_type, cb.payload_type),
                &dtmf_a_to_b,
                &b_audio_mid,
            );
            // ── B→A rules (mirror) ──
            let audio_b_to_a = audio_relay_rules(
                a_out_ssrc,
                (cb.payload_type, ca.payload_type),
                &dtmf_b_to_a,
                &a_audio_mid,
            );
            let (video_a_to_b, video_b_to_a) = video_relay_rules(
                &pa.video,
                &pb.video,
                a_video_ssrc,
                b_video_ssrc,
                a_video_mid,
                b_video_mid,
                [a_rtx.as_ref(), b_rtx.as_ref()],
            );
            let mut routes_a_to_b = vec![(rustrtc::MediaKind::Audio, audio_a_to_b)];
            if !video_a_to_b.is_empty() {
                routes_a_to_b.push((rustrtc::MediaKind::Video, video_a_to_b));
            }
            let mut routes_b_to_a = vec![(rustrtc::MediaKind::Audio, audio_b_to_a)];
            if !video_b_to_a.is_empty() {
                routes_b_to_a.push((rustrtc::MediaKind::Video, video_b_to_a));
            }

            let options_a_to_b = RtpRewriteBridgeOptions {
                strip_extensions: strip_extensions_toward(&b_transport),
                ..Default::default()
            };
            let options_b_to_a = RtpRewriteBridgeOptions {
                strip_extensions: strip_extensions_toward(&a_transport),
                ..Default::default()
            };

            info!(
                event = "media.route", session_id = %self.session_id,
                leg_a = %la.id(), leg_b = %lb.id(),
                a_codec = ?ca.codec, b_codec = ?cb.codec,
                mode = "direct_rtp_forwarding", phase = "selected",
                "media route selected"
            );

            // Each leg's relay source arms the peer's packets onto its own
            // wire: A hears B through the B→A rules, B hears A through A→B.
            la.set_egress_source(EgressSource::RewriteRelay {
                peer_pc: lb.pc().clone(),
                options: options_b_to_a,
                routes: routes_b_to_a,
                on_arm_failed: Some(self.arm_failed_callback()),
            })
            .await?;
            lb.set_egress_source(EgressSource::RewriteRelay {
                peer_pc: la.pc().clone(),
                options: options_a_to_b,
                routes: routes_a_to_b,
                on_arm_failed: Some(self.arm_failed_callback()),
            })
            .await?;
            // Video receivers depend on RTCP PLI/FIR/NACK to recover lost video
            // keyframes; the RTP relay forwards only RTP, so relay the feedback
            // across the legs (rewriting media_ssrc to the peer's real sender
            // SSRC). Without this, a missed initial keyframe is unrecoverable →
            // one-way black video.
            // Regenerate the RTCP-relay cancellation generation: the previous
            // batch of forwarder tasks (from an earlier bridge activation or a
            // replaced leg) exits immediately instead of pinning old legs alive.
            let rtcp_cancel = self.root_cancel.child_token();
            if let Some(old) = self.rtcp_cancel.replace(rtcp_cancel.clone()) {
                old.cancel();
            }
            if let Some(old) = self.dtmf_crossing_cancel.take() {
                old.cancel();
            }
            // Video PLI/FIR forwarding and audio/video InboundRtp stats
            // disambiguation need the peer's real ingress SSRC whenever either
            // leg carries video or WebRTC. Audio-only RTP↔RTP skips this map.
            let needs_ssrc_pt_tracking = !pa.video.is_empty() || !pb.video.is_empty() || has_webrtc_leg;
            la.ingress_tap()
                .set_track_ingress_ssrc_pts(needs_ssrc_pt_tracking);
            lb.ingress_tap()
                .set_track_ingress_ssrc_pts(needs_ssrc_pt_tracking);
            wire_rtcp_relay(
                &la,
                &lb,
                &pa,
                &pb,
                rtcp_cancel,
                self.rtcp_forwarder_count.clone(),
            );
        } else {
            // ── transcoding: decode peer codec → re-encode own codec ──
            let b_recv = get_audio_recv_track(lb.pc())
                .ok_or_else(|| anyhow!("no audio receiver track on leg B"))?;
            let a_recv = get_audio_recv_track(la.pc())
                .ok_or_else(|| anyhow!("no audio receiver track on leg A"))?;
            // `EgressTask` derives the resampler source rate from
            // `decoder.sample_rate()` (PCM rate, not RTP clock rate — e.g.
            // G.722 clocks at 8 kHz in RTP but decodes to 16 kHz PCM).
            let b_decoder = create_decoder(cb.codec);
            let a_decoder = create_decoder(ca.codec);
            let b_dtmf_pts: Vec<u8> = pb.dtmf_pts().into_iter().collect();
            let a_dtmf_pts: Vec<u8> = pa.dtmf_pts().into_iter().collect();
            la.set_egress_source_with_ingress(EgressSource::TranscodePeer {
                peer: b_recv,
                decoder: b_decoder,
                source_codec: cb.codec,
                source_audio_payload_type: cb.payload_type,
                source_dtmf_payload_types: b_dtmf_pts,
                primed: false,
            }, Some(&lb))
            .await?;
            lb.set_egress_source_with_ingress(EgressSource::TranscodePeer {
                peer: a_recv,
                decoder: a_decoder,
                source_codec: ca.codec,
                source_audio_payload_type: ca.payload_type,
                source_dtmf_payload_types: a_dtmf_pts,
                primed: false,
            }, Some(&la))
            .await?;
            info!(
                event = "media.route", session_id = %self.session_id,
                leg_a = %la.id(), leg_b = %lb.id(),
                a_codec = ?ca.codec, b_codec = ?cb.codec,
                mode = "transcode", phase = "selected",
                "media route selected"
            );
            // No RTCP PLI/NACK relay in the transcode path (packets are decoded
            // and re-encoded), so the ingress SSRC→PT map is never read here —
            // disable tracking to skip the per-packet DashMap write.
            la.ingress_tap().set_track_ingress_ssrc_pts(false);
            lb.ingress_tap().set_track_ingress_ssrc_pts(false);

            // ── transcode DTMF crossing ──
            // The receiver track decodes audio payloads only: RFC 4733
            // telephone-event packets never surface as MediaSamples, so the
            // transcode pull loop's DTMF branch cannot fire. The leg taps DO
            // see the events — regenerate each completed digit on the opposite
            // leg's negotiated telephone-event codec (rate conversion happens
            // in `build_dtmf_frame`). Relay-mode bridges rely on the wire
            // passthrough (the rewrite rules remap the event PT) and must not
            // double-deliver, hence this transcode-only crossing.
            let crossing_cancel = self.root_cancel.child_token();
            if let Some(old) = self.dtmf_crossing_cancel.replace(crossing_cancel.clone()) {
                old.cancel();
            }
            let la_x = la.clone();
            let lb_x = lb.clone();
            spawn_inherited(async move {
                let mut rx_a = la_x.subscribe_dtmf();
                let mut rx_b = lb_x.subscribe_dtmf();
                loop {
                    tokio::select! {
                        _ = crossing_cancel.cancelled() => break,
                        ev = rx_a.recv() => match ev {
                            Ok(ev) if ev.direction == PacketDirection::Ingress => {
                                let _ = lb_x.send_dtmf(&ev.digit.to_string()).await;
                            }
                            Ok(_) => {}
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        },
                        ev = rx_b.recv() => match ev {
                            Ok(ev) if ev.direction == PacketDirection::Ingress => {
                                let _ = la_x.send_dtmf(&ev.digit.to_string()).await;
                            }
                            Ok(_) => {}
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        },
                    }
                }
            });
        }

        self.route_active = true;
        self.last_bridged = Some([
            BridgedLeg {
                profile: pa,
                video_rtx: a_rtx,
            },
            BridgedLeg {
                profile: pb,
                video_rtx: b_rtx,
            },
        ]);
        self.detached_for_playback = false;
        *self.health.route_activated_at.lock() = Some(std::time::Instant::now());
        Ok(())
    }

    /// Whether [`Self::detach_route`] tore down an active route that has not
    /// been re-armed yet. `ResumeMedia` may restore only such routes.
    pub fn detached_for_playback(&self) -> bool {
        self.detached_for_playback
    }

    /// Forget a pending playback-detach restore (e.g. an explicit `Unbridge`
    /// arrived while the prompt was playing — it wins over the restore).
    pub fn clear_detached_for_playback(&mut self) {
        self.detached_for_playback = false;
    }

    /// Break the route: both legs' egress → [`EgressSource::Silence`] and any
    /// rewrite bridge is torn down (handled inside `Leg::set_egress_source`).
    pub async fn unbridge(&mut self) -> Result<()> {
        if !self.route_active {
            return Ok(());
        }
        self.route_active = false;
        self.last_bridged = None;
        *self.health.route_activated_at.lock() = None;
        if let Some(old) = self.rtcp_cancel.take() {
            old.cancel();
        }
        info!(session = %self.session_id, "media bridge route detached (unbridge)");
        if let Some(la) = self.leg_a.as_ref() {
            la.set_egress_source(EgressSource::Silence).await?;
        }
        if let Some(lb) = self.leg_b.as_ref() {
            lb.set_egress_source(EgressSource::Silence).await?;
        }
        Ok(())
    }

    /// Unconditionally tear down the route and any transport-level rewrite
    /// relay before playback takes the legs' egress.
    ///
    /// Unlike [`Self::unbridge`], this does NOT trust the `route_active`
    /// bookkeeping: the fast-path relay is armed on the transports and must be
    /// cleared even when the route flag has drifted (production incident
    /// 2026-09-24: play on a fast-path call left the armed relay untouched and
    /// the prompt never reached the wire). Both teardown mechanisms are applied
    /// — the explicit transport clear and the egress-source switch (which
    /// removes the relay into each leg) — so exactly one of them is effective
    /// regardless of the bookkeeping state.
    pub async fn detach_route(&mut self) -> Result<()> {
        self.route_active = false;
        self.last_bridged = None;
        *self.health.route_activated_at.lock() = None;
        if let Some(old) = self.rtcp_cancel.take() {
            old.cancel();
        }
        self.detached_for_playback = true;
        info!(session = %self.session_id, "media route force-detached for playback");
        for leg in [self.leg_a.as_ref(), self.leg_b.as_ref()].into_iter().flatten() {
            // Belt and braces: clear the transport-level relay directly in case
            // the leg's relay tracking no longer reflects the armed state.
            leg.pc().clear_rtp_rewrite_bridge();
            leg.set_egress_source(EgressSource::Silence).await?;
        }
        Ok(())
    }

    /// Mark a leg as answered (remote peer sent 200 OK). Opens the gate and,
    /// once both legs are answered, activates the route.
    pub async fn accept(&mut self, side: LegSide) {
        if let Some(leg) = self.leg(side) {
            leg.accept();
        }
        if let Err(e) = self.bridge().await {
            warn!(session = %self.session_id, error = %e, "route activation after accept failed");
        }
    }

    // ── Media operations ─────────────────────────────────────────────────

    /// Play a media source on a leg (IVR / announcement). The route is broken
    /// first so the peer hears silence, not a mix of playback and relayed audio.
    /// Call [`Self::resume`] afterwards to restore the route.
    ///
    /// Returns a [`PlaybackHandle`]; `done` resolves when playback stops.
    pub async fn play(
        &mut self,
        side: LegSide,
        audio: Box<dyn crate::audio_source::AudioSource>,
        loop_playback: bool,
    ) -> Result<PlaybackHandle> {
        self.unbridge().await?;
        self.play_side_only(side, audio, loop_playback).await
    }

    /// Play a media source on a leg **without** breaking the opposite leg's
    /// egress.  Unlike [`Self::play`], this does NOT call `unbridge()` first,
    /// so the opposite leg keeps whatever it was playing (e.g. looping hold
    /// music during an `ivr.exec` flow, or the live relay of the other
    /// direction).
    ///
    /// On an active relay the selected listener receives only the local
    /// audio: that leg's egress leaves the relay, so the route cache is
    /// invalidated - a later [`Self::resume`] / [`Self::bridge`] rebuilds both
    /// directions instead of short-circuiting on the stale "already
    /// bridged" verdict and leaving this leg on silence.
    pub async fn play_side_only(
        &mut self,
        side: LegSide,
        audio: Box<dyn crate::audio_source::AudioSource>,
        loop_playback: bool,
    ) -> Result<PlaybackHandle> {
        let leg = self
            .leg(side)
            .ok_or_else(|| anyhow!("no leg on {side:?}"))?;
        self.invalidate_route_cache();
        self.play_peer(leg, audio, loop_playback).await
    }

    /// Playback bookkeeping for an independently owned peer, selected or detached.
    pub async fn play_peer(
        &mut self,
        leg: Leg,
        audio: Box<dyn crate::audio_source::AudioSource>,
        loop_playback: bool,
    ) -> Result<PlaybackHandle> {
        leg.play_media(audio, loop_playback).await
    }

    /// Play a file on a leg **without** breaking the opposite leg's egress.
    /// Convenience wrapper around [`Self::play_side_only`] for file sources.
    /// Unlike [`Self::play_file`], does NOT mirror onto the opposite leg.
    pub async fn play_file_side_only(
        &mut self,
        side: LegSide,
        path: impl Into<String>,
        loop_playback: bool,
    ) -> Result<PlaybackHandle> {
        let path = path.into();
        self.play_side_only(
            side,
            Box::new(crate::audio_source::FileAudioSource::new(path, loop_playback).await?),
            loop_playback,
        )
        .await
    }

    /// Play the same file (or http URL) on BOTH legs as an announcement
    /// (e.g. the console-API insert-play). Breaks the route exactly once,
    /// then starts each leg side-only; each started leg's handle resolves on
    /// natural EOF or interruption. The caller is expected to restore the
    /// route (e.g. [`Self::resume`]) once playback ends.
    ///
    /// A missing opposite leg is tolerated (app-mode calls have no B leg):
    /// only the legs that exist are started. Prefers this over calling
    /// [`Self::play_file`] twice: the second `play_file` internally
    /// `unbridge()`s again, which switches the first leg away from its
    /// just-started Media source and fires its `on_end` as interrupted
    /// immediately (the first playback dies).
    pub async fn play_file_both(
        &mut self,
        path: impl Into<String>,
        loop_playback: bool,
    ) -> Result<Vec<PlaybackHandle>> {
        let path = path.into();
        self.unbridge().await?;
        let mut handles = Vec::new();
        for side in [LegSide::A, LegSide::B] {
            if self.leg(side).is_some() {
                handles.push(
                    self.play_file_side_only(side, path.clone(), loop_playback)
                        .await?,
                );
            }
        }
        Ok(handles)
    }

    /// Play a procedurally generated tone on one leg without breaking the
    /// opposite leg's egress.
    pub async fn play_tone_side_only(
        &mut self,
        side: LegSide,
        spec: &str,
        minimum_duration: Duration,
        loop_playback: bool,
    ) -> Result<PlaybackHandle> {
        let Some((frequency_hz, duration_ms)) = spec.split_once(',') else {
            return Err(anyhow!(
                "Invalid tone spec 'tone://{}': expected tone://frequency,duration_ms",
                spec
            ));
        };
        let frequency_hz = frequency_hz
            .trim()
            .parse()
            .map_err(|e| anyhow!("Invalid frequency in tone spec 'tone://{}': {}", spec, e))?;
        let duration_ms = duration_ms
            .trim()
            .parse()
            .map_err(|e| anyhow!("Invalid duration in tone spec 'tone://{}': {}", spec, e))?;
        let duration = Duration::from_millis(duration_ms).max(minimum_duration);
        self.play_side_only(
            side,
            Box::new(crate::audio_source::ToneAudioSource::new(
                frequency_hz,
                duration,
                8000,
            )?),
            loop_playback,
        )
        .await
    }

    /// Play a file (or http URL) on a leg. Reads the file async and pre-decodes
    /// it into memory; the egress pacing task reads from the in-memory cache.
    ///
    /// **Dual-source announcement**: the same file is also played on the
    /// opposite leg so both parties hear it (e.g. "call may be recorded").
    /// Playback completion is delivered on `side`'s handle; the caller is
    /// expected to restore the route (e.g. [`Self::resume`]) once done.
    pub async fn play_file(
        &mut self,
        side: LegSide,
        path: impl Into<String>,
        loop_playback: bool,
    ) -> Result<PlaybackHandle> {
        let path = path.into();
        let handle = self
            .play(
                side,
                Box::new(
                    crate::audio_source::FileAudioSource::new(path.clone(), loop_playback).await?,
                ),
                loop_playback,
            )
            .await?;
        // Mirror onto the opposite leg so both parties hear the announcement.
        let other = side.opposite();
        if let Some(leg) = self.leg(other) {
            leg.set_egress_source(EgressSource::Media {
                audio: Box::new(
                    crate::audio_source::FileAudioSource::new(path, loop_playback).await?,
                ),
                loop_playback,
                on_end: None,
            })
            .await?;
        }
        Ok(handle)
    }

    /// Stop a running playback on a leg. Fires the handle's `done` with
    /// `interrupted: true`. Replaces the leg's current source with silence.
    /// Not needed before bridging or selecting another source, since replacing
    /// the source already stops playback. The leg is off any relay
    /// afterwards, so the route cache is invalidated like
    /// [`Self::play_side_only`] does.
    pub async fn stop_play(&mut self, side: LegSide) -> Result<()> {
        let leg = self
            .leg(side)
            .ok_or_else(|| anyhow!("no leg on {side:?}"))?;
        self.invalidate_route_cache();
        leg.stop_playback().await
    }

    /// Put a leg on hold: break the route, then play hold music (looping) or
    /// silence.
    pub async fn hold(
        &mut self,
        side: LegSide,
        music: Option<Box<dyn crate::audio_source::AudioSource>>,
    ) -> Result<()> {
        self.unbridge().await?;
        let leg = self
            .leg(side)
            .ok_or_else(|| anyhow!("no leg on {side:?}"))?;
        match music {
            Some(audio) => {
                leg.set_egress_source(EgressSource::Media {
                    audio,
                    loop_playback: true,
                    on_end: None,
                })
                .await?
            }
            None => leg.set_egress_source(EgressSource::Silence).await?,
        }
        Ok(())
    }

    /// Convenience: hold a leg playing a file as hold music (looping).
    pub async fn hold_file(&mut self, side: LegSide, path: impl Into<String>) -> Result<()> {
        let source = crate::audio_source::FileAudioSource::new(path.into(), true).await?;
        self.hold(side, Some(Box::new(source))).await
    }

    /// Resume from hold / play: re-activate the route (auto-selects
    /// fast-path or transcode). Clears any active-play markers for both legs.
    pub async fn resume(&mut self) -> Result<()> {
        self.bridge().await
    }

    /// Mute a leg's egress (send silence on that side only). The opposite leg
    /// keeps its current route/egress untouched.
    pub async fn mute(&mut self, side: LegSide) -> Result<()> {
        let leg = self
            .leg(side)
            .ok_or_else(|| anyhow!("no leg on {side:?}"))?;
        leg.set_egress_source(EgressSource::Silence).await
    }

    /// Send RFC 2833 telephone-event DTMF digits to a leg's remote peer.
    /// The digits ride the leg's own egress transport (SRTP-protected), on the
    /// negotiated telephone-event payload type, regardless of the active route
    /// (fast-path relay / transcode / hold all coexist with injected DTMF).
    pub async fn send_dtmf(&self, side: LegSide, digits: &str) -> Result<()> {
        let leg = self
            .leg(side)
            .ok_or_else(|| anyhow!("no leg on {side:?}"))?;
        leg.send_dtmf(digits).await
    }

    /// Route a leg's egress to an external injection channel (MCU / conference
    /// mixer output). The returned sender pushes pre-encoded [`MediaSample`]s
    /// at the negotiated ptime cadence; when the channel is empty the pipeline
    /// emits silence so the outgoing stream never gaps.
    ///
    /// This replaces the legacy "add a sample track to the independent
    /// VoiceEnginePeer PC" conference output path: the mixer's mixed audio now
    /// rides the same MediaBridge leg that carries the call's media.
    // ── Timeout / lifecycle ──────────────────────────────────────────────

    /// Arm an RTP inactivity timeout for a leg. Returns a `oneshot::Receiver`
    /// that fires (`Ok(())`) when no ingress packet arrives within `timeout`.
    /// Monitored by the per-leg DTMF task (no dedicated spawn).
    pub fn arm_rtp_timeout(
        &self,
        side: LegSide,
        timeout: Duration,
    ) -> Option<oneshot::Receiver<()>> {
        self.leg(side).map(|leg| leg.arm_rtp_timeout(timeout))
    }

    /// Callback passed to `RewriteRelay` egress sources: fires the relay-arm
    /// failure latch when a WebRTC leg's transport never becomes ready.
    fn arm_failed_callback(&self) -> Arc<dyn Fn() + Send + Sync> {
        let tx = self.relay_arm_failed.clone();
        Arc::new(move || {
            let _ = tx.send(true);
        })
    }

    /// A receiver that resolves when a fast-path relay arming attempt failed
    /// (latch value flips to `true`). The session monitors it from a spawned
    /// task and reacts with [`Self::force_transcode`]. `watch` persists the
    /// latest value, so a failure that already fired is not missed.
    pub fn relay_arm_failed_rx(&self) -> watch::Receiver<bool> {
        self.relay_arm_failed.subscribe()
    }

    /// Configure stall detection and spawn the health monitor: watches the
    /// health snapshot stream and forwards bounded [`HealthEvent`]s to
    /// `on_event` from a spawned task (keep the callback cheap and
    /// non-blocking — it forwards into the caller's command channel).
    ///
    /// `stall_detect_secs`: `Some(0)` disables stall detection, `None` keeps
    /// the bridge default (15 s). `trace_interval_secs`: snapshot trace
    /// period, `None` = 30 s, `0` disables periodic traces (anomaly events
    /// still fire).
    ///
    /// Returns the monitor's `JoinHandle` so tests can assert the task
    /// terminates once the bridge (the watch senders) is dropped; callers
    /// may ignore it (dropping a handle just detaches the task).
    pub fn spawn_health_monitor(
        &self,
        stall_detect_secs: Option<u64>,
        trace_interval_secs: Option<u64>,
        on_event: impl Fn(crate::media_health::HealthEvent) + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        match stall_detect_secs {
            // `0` disables stall detection: route age can never reach
            // `Duration::MAX`, so no leg is ever flagged stalled.
            Some(0) => self.set_stall_detect(Duration::MAX),
            Some(secs) => {
                self.set_stall_detect(Duration::from_secs(secs));
            }
            None => {} // bridge default (15s)
        }
        let mut rx = self.health_rx();
        // Periodic snapshots: 5s sampler tick, publish every
        // `trace_interval_secs`, bounded to 20 entries per call so long
        // calls cannot bloat the CDR metadata.
        let every_ticks = match trace_interval_secs.unwrap_or(30) {
            0 => 0,
            secs => (secs as usize / 5).max(1),
        };
        let tick: Arc<std::sync::atomic::AtomicUsize> = Arc::default();
        let periodic_emitted: Arc<std::sync::atomic::AtomicUsize> = Arc::default();
        const MAX_PERIODIC_TRACE_EVENTS: usize = 20;
        let reported: Arc<parking_lot::Mutex<std::collections::HashSet<String>>> = Arc::default();
        spawn_inherited(async move {
            loop {
                match rx.changed().await {
                    Ok(()) => {}
                    Err(_) => return, // bridge dropped — session is over
                }
                let Some(snapshot) = rx.borrow_and_update().clone() else {
                    continue;
                };
                let n = tick.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if every_ticks > 0
                    && n % every_ticks == 0
                    && periodic_emitted.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        < MAX_PERIODIC_TRACE_EVENTS
                {
                    on_event(crate::media_health::HealthEvent::Trace {
                        route_age_secs: snapshot.route_age_secs,
                        snapshot: snapshot.clone(),
                    });
                }
                for side in snapshot.stalled_sides() {
                    if !reported.lock().insert(side.to_string()) {
                        continue; // once per leg per call
                    }
                    on_event(crate::media_health::HealthEvent::Stalled {
                        side,
                        snapshot: snapshot.clone(),
                    });
                }
            }
        })
    }
    /// Spawn the relay-arm-failure monitor: invokes `on_failure` once when
    /// the fast-path relay arming latch flips (a WebRTC leg's transport
    /// never became ready). The caller reacts by re-bridging in transcode
    /// mode instead of going silently dead.
    ///
    /// Returns the monitor's `JoinHandle` so tests can assert the task
    /// terminates once the bridge is dropped; callers may ignore it
    /// (dropping a handle just detaches the task).
    pub fn spawn_relay_arm_monitor(
        &self,
        on_failure: impl FnOnce() + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let mut rx = self.relay_arm_failed_rx();
        spawn_inherited(async move {
            loop {
                if *rx.borrow_and_update() {
                    break;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
            on_failure();
        })
    }

    /// Permanently force the transcode path for this session. The relay
    /// already failed to arm (e.g. WebRTC DTLS never came up), so re-selecting
    /// it would strand the call with no media. Clears the active route and
    /// re-bridges so the next activation picks transcoding.
    ///
    /// Idempotent: when transcode mode is already forced AND the forced
    /// route is active, repeat calls are a no-op — duplicate
    /// relay-arm-failure notifications must not re-run the unbridge/bridge
    /// cycle (each cycle tears media down and re-logs the activation).
    pub async fn force_transcode(&mut self) -> Result<()> {
        if self.force_transcode && self.route_active {
            return Ok(());
        }
        self.force_transcode = true;
        if self.route_active {
            self.unbridge().await?;
            self.bridge().await?;
        }
        Ok(())
    }

    /// Pause a leg's RTP timeout (e.g. during hold).
    pub fn pause_rtp_timeout(&self, side: LegSide) {
        if let Some(leg) = self.leg(side) {
            leg.pause_rtp_timeout();
        }
    }

    /// Resume a leg's RTP timeout (restarts the countdown).
    pub fn resume_rtp_timeout(&self, side: LegSide) {
        if let Some(leg) = self.leg(side) {
            leg.resume_rtp_timeout();
        }
    }

    /// Set the app-level suppression flag for a leg. When `true` the monitor
    /// never fires regardless of arm/pause state — used while an app
    /// (IVR/voicemail/queue) drives the session or during a blind transfer.
    pub fn set_app_paused(&self, side: LegSide, paused: bool) {
        if let Some(leg) = self.leg(side) {
            leg.set_app_paused(paused);
        }
    }

    /// Disarm a leg's RTP timeout.
    pub fn disarm_rtp_timeout(&self, side: LegSide) {
        if let Some(leg) = self.leg(side) {
            leg.disarm_rtp_timeout();
        }
    }

    /// Tear down everything (called on session end; also via Drop).
    pub fn close(&mut self) {
        self.route_active = false;
        self.teardown();
    }

    /// Cancel tasks and stop legs. Legs are stopped synchronously (the rustrtc
    /// close path has no tokio::spawn, so this never panics during runtime
    /// teardown).
    fn teardown(&mut self) {
        // The sampler drains the shared legs once before releasing its final quality window.
        self.root_cancel.cancel();
        if let Some(old) = self.rtcp_cancel.take() {
            old.cancel();
        }
        for (_, cancel) in self.leg_wire_cancels.drain() {
            cancel.cancel();
        }
        if let Some(la) = self.leg_a.take() {
            la.stop();
        }
        if let Some(lb) = self.leg_b.take() {
            lb.stop();
        }
        // Closing the last control handle makes the detached task drain any
        // queued RTP and finalize its current backend.
    }
}

impl Drop for MediaBridge {
    fn drop(&mut self) {
        crate::telemetry::MediaTelemetry::unregister_bridge();
        self.teardown();
    }
}

// ── Periodic per-bridge stats task ────────────────────────────────────────────

#[derive(serde::Serialize)]
struct BridgeQualityWindow {
    #[serde(flatten)]
    totals: crate::quality_stats::WindowSummary,
    legs: Vec<LegQualityWindow>,
}

#[derive(serde::Serialize)]
struct LegQualityWindow {
    leg_id: String,
    side: &'static str,
    window_ms: u64,
    observed_ms: u64,
    rx_packets_per_second: Option<crate::quality_stats::Range>,
    tx_packets_per_second: Option<crate::quality_stats::Range>,
    partial_samples: usize,
    sampling_gaps: usize,
    counter_resets: usize,
    egress_report: crate::quality_stats::ReportSummary,
    ingress_report: Option<IngressQualityWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audio_packet_samples: Option<crate::ingress_tap::AudioPacketSamples>,
    /// Cumulative ingress packets with an un-negotiated payload type.
    #[serde(skip_serializing_if = "Option::is_none")]
    unknown_pt_packets: Option<u64>,
    /// The offending payload type, when any.
    #[serde(skip_serializing_if = "Option::is_none")]
    unknown_pt: Option<u8>,
}

#[derive(serde::Serialize)]
struct IngressQualityWindow {
    ssrc: u32,
    clock_rate: u32,
    jitter_ms: Option<crate::quality_stats::Range>,
    loss_percent: Option<crate::quality_stats::Range>,
}

#[derive(Debug, Clone)]
struct IngressSample {
    kind: MediaKind,
    ssrc: u32,
    clock_rate: u32,
    received: u64,
    lost: i64,
    jitter_ms: Option<f64>,
}

/// One leg's transport/tap/RTCP counters at a single sample point.
#[derive(Debug, Clone, Default)]
struct LegSample {
    audio_packet_samples: Option<crate::ingress_tap::AudioPacketSamples>,
    ingress: u64,
    egress: u64,
    video_ingress: u64,
    video_egress: u64,
    transport_rx: u64,
    transport_tx: u64,
    jitter_us: u64,
    rtt_us: u64,
    fraction_lost: u8,
    recording_queue_drops: u64,
    unknown_pt: u64,
    unknown_pt_val: u8,
    negotiated_pts: String,
    ingress_streams: Vec<IngressSample>,
    ingress_recovery: Option<std::time::Instant>,
}

impl LegSample {
    fn audio_ingress(&self) -> Option<&IngressSample> {
        self.ingress_streams
            .iter()
            .find(|sample| sample.kind == MediaKind::Audio)
    }
}

fn sample_leg_counters(leg: &crate::leg::LegInner) -> LegSample {
    let tap = leg.stats();
    let rtcp = leg.rtcp_stats().snapshot();
    // Successful transport submissions on the audio senders' SSRCs,
    // including paced output, relayed packets and DTMF events.
    let transport_tx: u64 = leg
        .pc()
        .get_transceivers()
        .iter()
        .filter(|t| t.kind() == rustrtc::MediaKind::Audio)
        .filter_map(|t| t.sender())
        .map(|s| s.packets_sent() as u64)
        .sum();
    LegSample {
        audio_packet_samples: tap.audio_packet_samples,
        ingress_streams: Vec::new(),
        ingress_recovery: None,
        ingress: tap.ingress_packets,
        egress: tap.egress_packets,
        video_ingress: tap.video_ingress_packets,
        video_egress: tap.video_egress_packets,
        unknown_pt: tap.unknown_pt_packets,
        unknown_pt_val: tap.unknown_pt,
        negotiated_pts: tap.negotiated_pts.clone(),
        transport_rx: leg.pc().received_rtp_packets(),
        transport_tx,
        jitter_us: rtcp.jitter_us,
        rtt_us: rtcp.rtt_us,
        fraction_lost: rtcp.fraction_lost,
        // Combined audio + video recording-queue drops: both signal recording
        // degradation and feed the same periodic quality log.
        recording_queue_drops: tap.recording_queue_drops + tap.video_queue_drops,
    }
}

/// Collect all `InboundRtp` entries from `pc.get_stats()`, classifying the
/// audio stream vs video stream(s) so each gets its own clock rate and
/// `HashMap` iteration order in rustrtc cannot poison audio jitter with a
/// 90 kHz video SSRC.
fn collect_inbound_samples(
    entries: &[rustrtc::stats::StatsEntry],
    audio_clock_rate: u32,
    video_clock_rate: u32,
    audio_ssrc: Option<u32>,
    is_video_ssrc: impl Fn(u32) -> bool,
) -> Vec<IngressSample> {
    struct RawInbound {
        ssrc: u32,
        received: u64,
        lost: i64,
        jitter: Option<f64>,
    }

    let raw: Vec<RawInbound> = entries
        .iter()
        .filter(|entry| entry.kind == rustrtc::stats::StatsKind::InboundRtp)
        .filter_map(|entry| {
            Some(RawInbound {
                ssrc: entry.values.get("ssrc")?.as_u64()? as u32,
                received: entry.values.get("packetsReceived")?.as_u64()?,
                lost: entry.values.get("packetsLost")?.as_i64()?,
                jitter: entry.values.get("jitter").and_then(|v| v.as_f64()),
            })
        })
        .collect();
    if raw.is_empty() {
        return Vec::new();
    }

    // Identify the single audio SSRC deterministically: prefer the exact SSRC
    // seen on the audio PT; otherwise exclude known video-only SSRCs and pick
    // the lowest remaining SSRC so HashMap rehash never causes stream resets.
    let chosen_audio_ssrc = audio_ssrc
        .filter(|target| raw.iter().any(|r| r.ssrc == *target))
        .or_else(|| {
            raw.iter()
                .filter(|r| !is_video_ssrc(r.ssrc))
                .map(|r| r.ssrc)
                .min()
        });

    let video_clock = if video_clock_rate != 0 {
        video_clock_rate
    } else {
        90_000
    };
    raw.into_iter()
        .map(|r| {
            let is_audio = chosen_audio_ssrc == Some(r.ssrc);
            let (kind, clock_rate) = if is_audio {
                (MediaKind::Audio, audio_clock_rate)
            } else {
                (MediaKind::Video, video_clock)
            };
            IngressSample {
                kind,
                ssrc: r.ssrc,
                clock_rate,
                received: r.received,
                lost: r.lost,
                jitter_ms: (r.received > 1 && clock_rate != 0)
                    .then(|| r.jitter.map(|j| j * 1000.0 / clock_rate as f64))
                    .flatten(),
            }
        })
        .collect()
}

/// Inbound quality sampling: the PC stats round-trip is the only async part.
/// Always run for the bridge sampler — the 5s health loss figure is derived
/// from the sequence counters it yields, even when quality logging is off.
async fn sample_leg(leg: &crate::leg::LegInner, _quality: bool) -> LegSample {
    let mut ingress_streams = Vec::new();
    {
        let has_audio_receiver = leg
            .pc()
            .get_transceivers()
            .into_iter()
            .any(|transceiver| transceiver.kind() == MediaKind::Audio && transceiver.receiver().is_some());
        if has_audio_receiver
            && let Some(profile) = leg.negotiated()
            && let Some(codec) = profile.audio.as_ref()
        {
            if codec.clock_rate != 0 {
                match leg.pc().get_stats().await {
                    Ok(report) => {
                        let video_clock_rate = profile
                            .video
                            .first()
                            .map(|v| v.clock_rate)
                            .unwrap_or(90_000);
                        let video_pts: Vec<u8> = profile
                            .video
                            .iter()
                            .flat_map(|v| {
                                std::iter::once(v.payload_type).chain(v.rtx_payload_type)
                            })
                            .collect();
                        let audio_pt_unique = !video_pts.contains(&codec.payload_type);
                        let tap = leg.ingress_tap();
                        let audio_ssrc = audio_pt_unique
                            .then(|| tap.ingress_ssrc_for_pts(&[codec.payload_type]))
                            .flatten();
                        let video_only_pts: Vec<u8> = video_pts
                            .into_iter()
                            .filter(|pt| *pt != codec.payload_type && !profile.dtmf_pts().contains(pt))
                            .collect();
                        ingress_streams = collect_inbound_samples(
                            &report.entries,
                            codec.clock_rate,
                            video_clock_rate,
                            audio_ssrc,
                            |ssrc| {
                                !video_only_pts.is_empty()
                                    && tap.has_ingress_ssrc_for_pts(ssrc, &video_only_pts)
                            },
                        );
                    }
                    Err(error) => {
                        warn!(leg_id = %leg.id(), %error, "failed to sample inbound media quality")
                    }
                }
            }
        }
    }
    LegSample {
        ingress_streams,
        ..sample_leg_counters(leg)
    }
}

/// 5s window delta for one leg.
#[derive(Debug, Clone, Default)]
struct LegSampleDelta {
    ingress: u64,
    egress: u64,
    video_ingress: u64,
    video_egress: u64,
    transport_rx: u64,
    transport_tx: u64,
    /// Inbound packets the window should have carried (sequence-number span).
    rx_expected: u64,
    /// Inbound packets missing from that span.
    rx_lost: u64,
    jitter_us: u64,
    rtt_us: u64,
    fraction_lost: u8,
    unknown_pt: u64,
}

impl LegSampleDelta {
    fn audio_ingress(&self) -> u64 {
        self.ingress.saturating_sub(self.video_ingress)
    }

    fn audio_egress(&self) -> u64 {
        self.egress.saturating_sub(self.video_egress)
    }
}

/// Compute internal relay drops for one 5s health window.
///
/// When both legs relayed video across the entire window, compare combined
/// audio + video ingress vs peer egress so drops in either stream surface.
/// When video was not relayed (asymmetric audio-only leg, codec mismatch, or a
/// mid-window video toggle), compare audio-only packets so intentionally
/// unrelayed video packets do not produce false `rx_idrop` spikes.
fn relay_internal_drops(
    da: &LegSampleDelta,
    db: &LegSampleDelta,
    relay_mode: bool,
    video_relayed_full_window: bool,
) -> u64 {
    if !relay_mode {
        return 0;
    }
    if video_relayed_full_window {
        da.ingress.saturating_sub(db.egress) + db.ingress.saturating_sub(da.egress)
    } else {
        da.audio_ingress().saturating_sub(db.audio_egress())
            + db.audio_ingress().saturating_sub(da.audio_egress())
    }
}

/// Inbound `(expected, lost)` for the window summed across all `InboundRtp`
/// streams on a leg (audio + video), matched by SSRC across consecutive ticks.
/// Both counters cover the same sequence span, so the ratio is exact whatever
/// the sampling cadence — unlike the remote Sender Report packet count, whose
/// randomized interval never lines up with our window. A missing previous
/// sample or a new SSRC starts a fresh stream: the cumulative counters are
/// themselves the window. Late packets can lower the cumulative loss; that
/// window reports none.
fn ingress_loss_delta(cur: &[IngressSample], prev: &[IngressSample]) -> (u64, u64) {
    let mut expected_total = 0u64;
    let mut lost_total = 0u64;
    for stream in cur {
        let prev_stream = prev.iter().find(|p| p.ssrc == stream.ssrc);
        let (received, lost) = match prev_stream {
            Some(p) if stream.received >= p.received => {
                (stream.received - p.received, stream.lost - p.lost)
            }
            _ => (stream.received, stream.lost),
        };
        let lost = lost.max(0) as u64;
        expected_total += received + lost;
        lost_total += lost;
    }
    (expected_total, lost_total)
}

/// True for the FIRST health tick of a bridge: `prev` is still `None`, so
/// `leg_delta` falls back to a zero baseline and yields LIFETIME counters
/// (packets since each leg was created) instead of a 5s window. Those
/// lifetime values must never drive anomaly reporting or telemetry — the
/// caller leg's lifetime RX against a callee born seconds ago is a
/// guaranteed false `rx_idrop` (production incident 2026-10-29: a caller
/// with ~3.8k lifetime packets surfaced as `rx_idrop=3787` on the first
/// tick, masquerading as a 5s-window burst). Use the first tick purely as
/// the baseline; true windowed deltas start on the next tick.
fn is_baseline_health_tick(prev_a: Option<&LegSample>, prev_b: Option<&LegSample>) -> bool {
    prev_a.is_none() || prev_b.is_none()
}

fn leg_delta(cur: Option<&LegSample>, prev: Option<&LegSample>) -> LegSampleDelta {
    let Some(cur) = cur else {
        return LegSampleDelta::default();
    };
    let prev_streams = prev.map(|p| p.ingress_streams.as_slice()).unwrap_or(&[]);
    let (rx_expected, rx_lost) = ingress_loss_delta(&cur.ingress_streams, prev_streams);
    let prev = prev.cloned().unwrap_or_default();
    LegSampleDelta {
        ingress: cur.ingress.saturating_sub(prev.ingress),
        egress: cur.egress.saturating_sub(prev.egress),
        video_ingress: cur.video_ingress.saturating_sub(prev.video_ingress),
        video_egress: cur.video_egress.saturating_sub(prev.video_egress),
        transport_rx: cur.transport_rx.saturating_sub(prev.transport_rx),
        transport_tx: cur.transport_tx.saturating_sub(prev.transport_tx),
        rx_expected,
        rx_lost,
        jitter_us: cur.jitter_us,
        rtt_us: cur.rtt_us,
        fraction_lost: cur.fraction_lost,
        unknown_pt: cur.unknown_pt.saturating_sub(prev.unknown_pt),
    }
}

fn fmt_ms(us: u64) -> String {
    if us == 0 {
        "-".to_string()
    } else {
        format!("{:.1}ms", us as f64 / 1000.0)
    }
}

type IngressRanges = (Option<crate::quality_stats::Range>, Option<crate::quality_stats::Range>);

// Publish before changing a leg identity, and at the configured periodic cadence.
// Every pending observation is consumed exactly once by the same log owner.
fn egress_mode(leg: &crate::leg::LegInner) -> &'static str {
    if leg.egress_is_relay() {
        "direct_rtp_forwarding"
    } else {
        "pcm_pacing"
    }
}

fn emit_quality_window(
    session_id: &str,
    config: &crate::quality_stats::QualityStatsConfig,
    now: std::time::Instant,
    window: &mut crate::quality_stats::QualityWindow,
    leg_windows: &mut [crate::quality_stats::QualityWindow; 2],
    sampled_ids: &[Option<String>; 2],
    samples: [Option<&LegSample>; 2],
    modes: [Option<&'static str>; 2],
    standalone: bool,
    last_ingress_ranges: &mut [IngressRanges; 2],
    finishing: bool,
) {
    let legs: Vec<LegQualityWindow> = leg_windows
        .iter_mut()
        .enumerate()
        .filter_map(|(side, window)| {
            let id = sampled_ids[side].as_ref()?;
            let summary = window.summary(now)?;
            let [caller, callee] = summary.reports;
            let (egress, ingress) = if side == 0 {
                (caller, callee)
            } else {
                (callee, caller)
            };
            let current = samples[side];
            let recovering = current
                .and_then(|sample| sample.ingress_recovery)
                .is_some_and(|at| now.duration_since(at) < Duration::from_millis(config.window_ms));
            let mut egress = egress;
            if standalone {
                egress.side = "unknown";
            }
            let mut jitter_ms = ingress.jitter_ms;
            let mut loss_percent = ingress.loss_percent;
            if jitter_ms.is_some() || loss_percent.is_some() {
                last_ingress_ranges[side] = (jitter_ms.clone(), loss_percent.clone());
            } else if finishing {
                (jitter_ms, loss_percent) = last_ingress_ranges[side].clone();
            }
            Some(LegQualityWindow {
                audio_packet_samples: current
                    .and_then(|sample| sample.audio_packet_samples.clone()),
                unknown_pt_packets: current.filter(|s| s.unknown_pt > 0).map(|s| s.unknown_pt),
                unknown_pt: current.filter(|s| s.unknown_pt > 0).map(|s| s.unknown_pt_val),
                leg_id: id.clone(),
                side: if standalone {
                    "unknown"
                } else if side == 0 {
                    "caller"
                } else {
                    "callee"
                },
                window_ms: summary.window_ms,
                observed_ms: summary.observed_ms,
                rx_packets_per_second: summary.rx_packets_per_second,
                tx_packets_per_second: summary.tx_packets_per_second,
                partial_samples: summary.partial_samples,
                sampling_gaps: summary.sampling_gaps,
                counter_resets: summary.counter_resets,
                egress_report: egress,
                ingress_report: current
                    .and_then(|sample| sample.audio_ingress())
                    .map(|sample| IngressQualityWindow {
                        ssrc: sample.ssrc,
                        clock_rate: sample.clock_rate,
                        jitter_ms,
                        loss_percent: if recovering {
                            None
                        } else {
                            loss_percent
                        },
                    }),
            })
        })
        .collect();
    let summary = window.summary(now).or_else(|| {
        // A real leg report can precede the bridge's counter baseline.
        // Preserve it without fabricating bridge rates or receive reports.
        let window_ms = legs.iter().map(|leg| leg.window_ms).max()?;
        Some(crate::quality_stats::WindowSummary {
            window_ms,
            observed_ms: 0,
            rx_packets_per_second: None,
            tx_packets_per_second: None,
            recording_queue_drops_per_second: None,
            partial_samples: 0,
            sampling_gaps: 0,
            counter_resets: 0,
            reports: ["caller", "callee"].map(|side| crate::quality_stats::ReportSummary {
                side,
                direction: "egress",
                coalesced_reports: 0,
                jitter_ms: None,
                rtt_ms: None,
                loss_percent: None,
            }),
        })
    });
    let Some(summary) = summary else {
        return;
    };
    let stats = BridgeQualityWindow {
        totals: summary,
        legs,
    };
    let serialized = if standalone {
        serde_json::to_value(&stats).and_then(|mut value| {
            // The one measured egress report lives under legs[0].egress_report.
            // The bridge's two role-indexed slots have no meaning for this owner.
            if let Some(fields) = value.as_object_mut() {
                fields.remove("reports");
            }
            serde_json::to_string(&value)
        })
    } else {
        serde_json::to_string(&stats)
    };
    match serialized {
        Ok(stats) if standalone => info!(session_id = %session_id,
            leg_id = sampled_ids[0].as_deref(),
            scope = "transport_counters_and_fresh_remote_reports",
            egress_mode = modes[0], stats = %stats, "leg media quality window"),
        Ok(stats) => info!(bridge_id = ?session_id,
            scope = "transport_counters_and_fresh_remote_reports",
            egress_a_mode = modes[0], egress_b_mode = modes[1],
            stats = %stats, "bridge media quality window"),
        Err(error) => warn!(session_id = %session_id, %error,
            "failed to serialize media quality window"),
    }
}

/// Diagnostic windows have one fixed owner for a leg's entire lifetime.
/// Bridge membership never transfers or resets their unpublished observations.
struct QualitySampler {
    session_id: String,
    config: crate::quality_stats::QualityStatsConfig,
    standalone: bool,
    window: crate::quality_stats::QualityWindow,
    leg_windows: [crate::quality_stats::QualityWindow; 2],
    previous_sample: std::time::Instant,
    last_emit: std::time::Instant,
    sample_a: Option<LegSample>,
    sample_b: Option<LegSample>,
    last_known: [Option<LegSample>; 2],
    last_ingress_ranges: [IngressRanges; 2],
    report_counts: [u64; 2],
    leg_report_counts: [u64; 2],
    sampled_ids: [Option<String>; 2],
    sampled_modes: [Option<&'static str>; 2],
    /// One-shot: the bridge warned about an un-negotiated ingress PT.
    pt_mismatch_warned: [bool; 2],
}

impl QualitySampler {
    fn new(
        session_id: String,
        config: crate::quality_stats::QualityStatsConfig,
        standalone: bool,
    ) -> Self {
        let now = std::time::Instant::now();
        let window = crate::quality_stats::QualityWindow::new(Duration::from_millis(
            config.sample_interval_ms,
        ));
        let leg_windows = [0, 1].map(|_| {
            crate::quality_stats::QualityWindow::new(Duration::from_millis(
                config.sample_interval_ms,
            ))
        });
        let previous_sample = now;
        let last_emit = previous_sample;
        let sample_a: Option<LegSample> = None;
        let sample_b: Option<LegSample> = None;
        let report_counts = [0u64; 2];
        let leg_report_counts = [0u64; 2];
        let sampled_ids = [None, None];
        let sampled_modes = [None, None];
        let pt_mismatch_warned = [false; 2];
        Self {
            session_id,
            config,
            standalone,
            window,
            leg_windows,
            previous_sample,
            last_emit,
            sample_a,
            sample_b,
            last_known: Default::default(),
            last_ingress_ranges: Default::default(),
            report_counts,
            leg_report_counts,
            sampled_ids,
            sampled_modes,
            pt_mismatch_warned,
        }
    }

    fn observe(
        &mut self,
        now: std::time::Instant,
        la: Option<&crate::leg::LegInner>,
        lb: Option<&crate::leg::LegInner>,
        mut sa: Option<LegSample>,
        mut sb: Option<LegSample>,
        fresh_ingress: bool,
        finishing: bool,
    ) {
        let elapsed = now.duration_since(self.previous_sample);
        self.previous_sample = now;
        let observed_a = leg_delta(sa.as_ref(), self.sample_a.as_ref());
        let observed_b = leg_delta(sb.as_ref(), self.sample_b.as_ref());
        // Carrier codec passthrough: ingress packets with a payload type
        // outside the negotiated set flow through the relay but are
        // undecodable by the peer (and the recorder). Warn once per leg.
        for (side, observed) in [(0usize, &observed_a), (1usize, &observed_b)] {
            if self.pt_mismatch_warned[side] || observed.unknown_pt < 25 {
                continue;
            }
            let Some(leg) = (if side == 0 { la.as_ref() } else { lb.as_ref() }) else {
                continue;
            };
            let Some(cur) = (if side == 0 { sa.as_ref() } else { sb.as_ref() }) else {
                continue;
            };
            self.pt_mismatch_warned[side] = true;
            warn!(
                session_id = %self.session_id,
                leg_id = %leg.id(),
                negotiated = %cur.negotiated_pts,
                observed_pt = cur.unknown_pt_val,
                packets = observed.unknown_pt,
                "ingress RTP payload type outside the negotiated set (carrier codec passthrough); audio undecodable downstream (code=proxy.pt_mismatch)"
            );
        }
        let ids = [
            la.map(|leg| leg.id().to_string()),
            lb.map(|leg| leg.id().to_string()),
        ];
        let membership_changed = ids != self.sampled_ids;
        if membership_changed && (self.sample_a.is_some() || self.sample_b.is_some()) {
            self.emit(now, finishing);
        }
        let previous_ids = std::mem::replace(&mut self.sampled_ids, ids);
        self.sampled_modes = [la.map(egress_mode), lb.map(egress_mode)];
        // Teardown may clear legs or move counters backwards.
        let reset = !finishing
            && ((membership_changed
                && sa.is_some()
                && sb.is_some()
                && (self.sample_a.is_some() || self.sample_b.is_some()))
                || [
                    (sa.as_ref(), self.sample_a.as_ref()),
                    (sb.as_ref(), self.sample_b.as_ref()),
                ]
                .into_iter()
                .any(|(current, previous)| match (current, previous) {
                    (Some(current), Some(previous)) => {
                        current.transport_rx < previous.transport_rx
                            || current.transport_tx < previous.transport_tx
                            || current.recording_queue_drops < previous.recording_queue_drops
                    }
                    _ => false,
                }));
        if reset && (la.is_some() || lb.is_some()) {
            self.window.reset(now);
        }
        // A newly observed leg establishes counters; it has no prior interval.
        else if !membership_changed && (la.is_some() || lb.is_some()) {
            self.window.observe(
                now,
                elapsed,
                [
                    observed_a.transport_rx + observed_b.transport_rx,
                    observed_a.transport_tx + observed_b.transport_tx,
                    sa.as_ref()
                        .map(|sample| {
                            sample.recording_queue_drops.saturating_sub(
                                self.sample_a
                                    .as_ref()
                                    .map(|previous| previous.recording_queue_drops)
                                    .unwrap_or(0),
                            )
                        })
                        .unwrap_or(0)
                        + sb.as_ref()
                            .map(|sample| {
                                sample.recording_queue_drops.saturating_sub(
                                    self.sample_b
                                        .as_ref()
                                        .map(|previous| previous.recording_queue_drops)
                                        .unwrap_or(0),
                                )
                            })
                            .unwrap_or(0),
                ],
            );
        }
        for (side, leg) in [la, lb].into_iter().enumerate() {
            let changed = self.sampled_ids[side] != previous_ids[side];
            if changed {
                self.last_known[side] = None;
                self.last_ingress_ranges[side] = (None, None);
                self.report_counts[side] = 0;
                self.leg_report_counts[side] = 0;
                self.pt_mismatch_warned[side] = false;
            }
            if let Some(leg) = leg {
                let (current, previous, delta) = if side == 0 {
                    (sa.as_ref(), self.sample_a.as_ref(), &observed_a)
                } else {
                    (sb.as_ref(), self.sample_b.as_ref(), &observed_b)
                };
                let mut recovery =
                    previous
                        .and_then(|sample| sample.ingress_recovery)
                        .filter(|at| {
                            now.duration_since(*at) < Duration::from_millis(self.config.window_ms)
                        });
                let ingress = current.and_then(|sample| sample.audio_ingress());
                let previous_ingress = previous.and_then(|sample| sample.audio_ingress());
                let same_stream = ingress.zip(previous_ingress).filter(|(current, previous)| {
                    current.ssrc == previous.ssrc
                        && current.clock_rate == previous.clock_rate
                        && current.received >= previous.received
                });
                let stream_reset =
                    ingress.is_some() && previous_ingress.is_some() && same_stream.is_none();
                let reset = previous.is_some_and(|previous| {
                    current.is_some_and(|current| {
                        current.transport_rx < previous.transport_rx
                            || current.transport_tx < previous.transport_tx
                            || current.recording_queue_drops < previous.recording_queue_drops
                    })
                });
                if !finishing && (reset || stream_reset || (changed && previous.is_some())) {
                    self.leg_windows[side].reset(now);
                    self.leg_report_counts[side] = 0;
                    self.last_known[side] = None;
                    self.last_ingress_ranges[side] = (None, None);
                    recovery = None;
                } else if !changed {
                    self.leg_windows[side].observe(
                        now,
                        elapsed,
                        [
                            delta.transport_rx,
                            delta.transport_tx,
                            current
                                .map(|sample| {
                                    sample.recording_queue_drops.saturating_sub(
                                        previous
                                            .map(|sample| sample.recording_queue_drops)
                                            .unwrap_or(0),
                                    )
                                })
                                .unwrap_or(0),
                        ],
                    );
                }
                if let Some(ingress) = ingress.filter(|_| fresh_ingress) {
                    let loss = same_stream.and_then(|(current, previous)| {
                        let received = current.received - previous.received;
                        let lost = current.lost - previous.lost;
                        if lost < 0 {
                            recovery = Some(now);
                        }
                        // Late recovery and a fresh SSRC cannot establish a loss percentage.
                        let expected = received as i128 + lost as i128;
                        if lost < 0 || expected <= 0 {
                            None
                        } else {
                            Some(lost as f64 / expected as f64 * 100.0)
                        }
                    });
                    // The opposite report slot holds local ingress observations in this per-leg window only.
                    self.leg_windows[side].report(
                        now,
                        1 - side,
                        [ingress.jitter_ms, None, loss],
                        1,
                    );
                }
                let report = leg.rtcp_stats().snapshot();
                if report.report_count != self.report_counts[side]
                    || report.report_count != self.leg_report_counts[side]
                {
                    let unix_now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|duration| duration.as_micros() as u64)
                        .unwrap_or_default();
                    let at = now
                        .checked_sub(Duration::from_micros(
                            unix_now.saturating_sub(report.report_observed_at_micros),
                        ))
                        .unwrap_or(now);
                    let values = [
                        report.jitter_ms(),
                        report.rtt_ms(),
                        Some(report.fraction_lost as f64 / 256.0 * 100.0),
                    ];
                    if report.report_count != self.report_counts[side] {
                        let observations =
                            report.report_count.saturating_sub(self.report_counts[side]);
                        self.window.report(at, side, values, observations);
                        self.report_counts[side] = report.report_count;
                    }
                    if report.report_count != self.leg_report_counts[side] {
                        let observations = report
                            .report_count
                            .saturating_sub(self.leg_report_counts[side]);
                        self.leg_windows[side].report(at, side, values, observations);
                        self.leg_report_counts[side] = report.report_count;
                    }
                }
                if let Some(sample) = if side == 0 { sa.as_mut() } else { sb.as_mut() } {
                    sample.ingress_recovery = recovery;
                    if sample.audio_ingress().is_some() {
                        self.last_known[side] = Some(sample.clone());
                    }
                }
            }
        }
        self.sample_a = sa.clone();
        self.sample_b = sb.clone();
    }

    fn emit(&mut self, now: std::time::Instant, finishing: bool) {
        let samples = [self.sample_a.as_ref(), self.sample_b.as_ref()];
        let samples = if finishing {
            [0, 1].map(|side| {
                samples[side]
                    .filter(|sample| sample.audio_ingress().is_some())
                    .or(self.last_known[side].as_ref())
                    .or(samples[side])
            })
        } else {
            samples
        };
        emit_quality_window(
            &self.session_id,
            &self.config,
            now,
            &mut self.window,
            &mut self.leg_windows,
            &self.sampled_ids,
            samples,
            self.sampled_modes,
            self.standalone,
            &mut self.last_ingress_ranges,
            finishing,
        );
        self.last_emit = now;
    }

    fn emit_if_due(&mut self, now: std::time::Instant) {
        if now.duration_since(self.last_emit) >= Duration::from_millis(self.config.log_interval_ms)
        {
            self.emit(now, false);
        }
    }
}

/// A leg retains pending observations until periodic publication or synchronous stop.
/// The task holds only a Weak between ticks, so diagnostics never extend a call's lifetime.
pub(crate) struct LegQualitySampler {
    state: QualitySampler,
    task: Option<tokio::task::JoinHandle<()>>,
    finished: bool,
}

impl LegQualitySampler {
    pub(crate) fn start(
        leg: &Leg,
        session_id: String,
        config: crate::quality_stats::QualityStatsConfig,
    ) -> Self {
        let interval_ms = config.sample_interval_ms;
        let mut state = QualitySampler::new(session_id, config, true);
        // Establish the actual creation-time counters before any media can arrive.
        state.observe(
            std::time::Instant::now(),
            Some(leg),
            None,
            Some(sample_leg_counters(leg)),
            None,
            false,
            false,
        );
        let weak = Arc::downgrade(leg);
        let task = spawn_inherited(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(interval_ms));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await;
            loop {
                interval.tick().await;
                let Some(leg) = weak.upgrade() else { break };
                let sample = sample_leg(&leg, true).await;
                let mut owner = leg.quality_sampler.lock();
                let Some(owner) = owner.as_mut().filter(|owner| !owner.finished) else {
                    break;
                };
                let now = std::time::Instant::now();
                owner
                    .state
                    .observe(now, Some(&leg), None, Some(sample), None, true, false);
                owner.state.emit_if_due(now);
            }
        });
        Self {
            state,
            task: Some(task),
            finished: false,
        }
    }

    pub(crate) fn finish(&mut self, leg: &crate::leg::LegInner) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let mut sample = sample_leg_counters(leg);
        // Retain already measured receiver metadata without counting it as a new RTCP/RTP report.
        sample.ingress_streams = self
            .state
            .sample_a
            .as_ref()
            .map(|previous| previous.ingress_streams.clone())
            .unwrap_or_default();
        let now = std::time::Instant::now();
        self.state
            .observe(now, Some(leg), None, Some(sample), None, false, true);
        self.state.emit(now, true);
    }
}

/// Spawn the 5s media-quality sampler for a bridge. Publishes receive/send
/// deltas into the process-wide [`crate::telemetry::MediaTelemetry`] (feeding
/// the host's local stats log / Prometheus), logs an `info!` line ONLY when
/// a quality anomaly is detected (internal drops or >=1% loss in either
/// direction), and publishes a [`crate::media_health::MediaHealthSnapshot`]
/// on the bridge's watch channel every tick for call-trace diagnostics.
fn spawn_bridge_stats_task(
    session_id: String,
    legs_shared: Arc<parking_lot::Mutex<(Option<Leg>, Option<Leg>)>>,
    health: Arc<HealthShared>,
    cancel: CancellationToken,
) {
    spawn_inherited(async move {
        let config = health.quality_stats.clone();
        // Disabled quality logging retains only the original 5s health sampler.
        let sample_interval_ms = if config.enabled {
            config.sample_interval_ms.min(5000)
        } else {
            5000
        };
        let mut interval = tokio::time::interval(Duration::from_millis(sample_interval_ms));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_health = interval.tick().await; // skip the immediate first tick
        let mut quality = QualitySampler::new(session_id.clone(), config.clone(), false);
        let mut prev_a: Option<LegSample> = None;
        let mut prev_b: Option<LegSample> = None;
        let mut prev_video_relayed = false;
        // First/last inbound-RTP observations per side (for
        // first_rx_after_s / ms_since_last_rx in the health snapshot).
        let mut first_rx: (Option<std::time::Instant>, Option<std::time::Instant>) = (None, None);
        let mut last_rx: (Option<std::time::Instant>, Option<std::time::Instant>) = (None, None);
        loop {
            let (tick, finishing) = tokio::select! {
                _ = cancel.cancelled() => (tokio::time::Instant::now(), true),
                tick = interval.tick() => (tick, false),
            };
            let (la, lb) = {
                let mut g = legs_shared.lock();
                if finishing {
                    std::mem::take(&mut *g)
                } else {
                    (g.0.clone(), g.1.clone())
                }
            };
            let sa = if let Some(leg) = &la {
                Some(sample_leg(leg, config.enabled && !leg.owns_quality_sampler()).await)
            } else {
                None
            };
            let sb = if let Some(leg) = &lb {
                Some(sample_leg(leg, config.enabled && !leg.owns_quality_sampler()).await)
            } else {
                None
            };

            let now = std::time::Instant::now();
            // Leg-owned diagnostics run continuously through bridge selection changes.
            // Keep bridge health/telemetry, but never emit a duplicate quality total.
            let quality_la = la.clone().filter(|leg| !leg.owns_quality_sampler());
            let quality_lb = lb.clone().filter(|leg| !leg.owns_quality_sampler());
            let quality_sa = quality_la.as_ref().and(sa.clone());
            let quality_sb = quality_lb.as_ref().and(sb.clone());
            let elapsed = now.duration_since(quality.previous_sample);
            if config.enabled
                && (!finishing || quality_la.is_some() || quality_lb.is_some())
                && (finishing
                    || config.sample_interval_ms <= 5000
                    || elapsed >= Duration::from_millis(config.sample_interval_ms))
            {
                quality.observe(
                    now,
                    quality_la.as_deref(),
                    quality_lb.as_deref(),
                    quality_sa,
                    quality_sb,
                    true,
                    finishing,
                );
            }
            if config.enabled {
                if finishing {
                    quality.emit(now, true);
                } else {
                    quality.emit_if_due(now);
                }
            }
            if finishing {
                break;
            }
            // Preserve the existing 5s health/telemetry cadence and SR
            // reconciliation; fast samples must not invent SR bursts.
            // Use scheduled ticks: wake-up jitter must not skip a full health period.
            if tick.duration_since(last_health) < Duration::from_secs(5) { continue; }
            last_health = tick;
            // First health tick of a bridge: `prev` is still None, so
            // `leg_delta` falls back to zero and yields LIFETIME counters
            // (packets since each leg was created), not a 5s window. Those
            // lifetime values must not drive anomaly reporting (caller
            // lifetime vs a callee born seconds ago is a guaranteed false
            // `rx_idrop`) or telemetry (a huge phantom burst). Use this tick
            // purely as the baseline; true windowed deltas start next tick.
            let baseline_tick = is_baseline_health_tick(prev_a.as_ref(), prev_b.as_ref());
            let da = leg_delta(sa.as_ref(), prev_a.as_ref());
            let db = leg_delta(sb.as_ref(), prev_b.as_ref());

            // Selected egress sources own the actual media path. Equal
            // codecs can still transcode after video mismatch or fallback.
            let relay_mode = match (la.as_ref(), lb.as_ref()) {
                (Some(a), Some(b)) => a.egress_is_relay() && b.egress_is_relay(),
                _ => false,
            };
            let video_relayed = match (la.as_ref(), lb.as_ref()) {
                (Some(a), Some(b)) => match (a.negotiated(), b.negotiated()) {
                    (Some(pa), Some(pb)) => {
                        crate::negotiate::MediaNegotiator::find_common_video_codec(
                            &pa.video, &pb.video,
                        )
                        .is_some()
                    }
                    _ => false,
                },
                _ => false,
            };

            // ── rx bucket (system received) ──
            let rx_packets_d = da.transport_rx + db.transport_rx;
            let rx_expected_d = da.rx_expected + db.rx_expected;
            let rx_lost_d = da.rx_lost + db.rx_lost;
            // Internal drops: received on one leg but not emitted on the
            // peer leg (rustrtc mpsc/SPSC saturation, relay stall, ...).
            // Relay-only (see `relay_mode`).
            let rx_idrop_d =
                relay_internal_drops(&da, &db, relay_mode, video_relayed && prev_video_relayed);

            // ── tx bucket (system sent) ──
            let tx_packets_d = da.egress + db.egress;
            let tx_lost_d = (da.fraction_lost as f64 / 255.0 * da.egress as f64).round() as u64
                + (db.fraction_lost as f64 / 255.0 * db.egress as f64).round() as u64;

            let rx_loss_pct = if rx_expected_d > 0 {
                rx_lost_d as f64 / rx_expected_d as f64 * 100.0
            } else {
                0.0
            };
            let tx_loss_pct = if tx_packets_d > 0 {
                tx_lost_d as f64 / tx_packets_d as f64 * 100.0
            } else {
                0.0
            };

            if !baseline_tick {
                crate::telemetry::MediaTelemetry::record_rx(rx_packets_d, rx_lost_d, rx_idrop_d);
                crate::telemetry::MediaTelemetry::record_tx(tx_packets_d, tx_lost_d, 0);
            }

            let anomalous = !baseline_tick
                && (rx_idrop_d > 0 || rx_loss_pct >= 1.0 || tx_loss_pct >= 1.0);
            if anomalous && rx_packets_d + tx_packets_d > 0 {
                info!(
                    bridge_id = %session_id,
                    relay = relay_mode,
                    a_ingress = da.ingress, a_egress = da.egress, a_rx = da.transport_rx,
                    a_rx_lost = da.rx_lost,
                    a_jitter = fmt_ms(da.jitter_us), a_rtt = fmt_ms(da.rtt_us),
                    a_flost = format!("{:.1}%", da.fraction_lost as f64 / 255.0 * 100.0),
                    b_ingress = db.ingress, b_egress = db.egress, b_rx = db.transport_rx,
                    b_rx_lost = db.rx_lost,
                    b_jitter = fmt_ms(db.jitter_us), b_rtt = fmt_ms(db.rtt_us),
                    b_flost = format!("{:.1}%", db.fraction_lost as f64 / 255.0 * 100.0),
                    rx_packets = rx_packets_d,
                    rx_loss = format!("{:.2}%", rx_loss_pct),
                    rx_idrop = rx_idrop_d,
                    tx_packets = tx_packets_d,
                    tx_loss = format!("{:.2}%", tx_loss_pct),
                    tx_idrop = 0u64,
                    "bridge media quality anomaly [5s]"
                );
            }

            // ── media health snapshot (call-trace diagnostics) ──
            let stall_detect = *health.stall_detect.read();
            let activated = *health.route_activated_at.lock();
            let route_age_secs = activated
                .map(|t| t.elapsed().as_secs_f64())
                .unwrap_or(0.0);
            let stalled_by_age = match activated {
                Some(t) => t.elapsed() >= stall_detect,
                None => false,
            };
            let build_leg_health = |side: &'static str,
                                    leg: &Option<Leg>,
                                    sample: &Option<LegSample>,
                                    delta: &LegSampleDelta,
                                    first_rx: Option<std::time::Instant>,
                                    last_rx: Option<std::time::Instant>|
             -> Option<crate::media_health::LegMediaHealth> {
                let leg = leg.as_ref()?;
                let sample = sample.as_ref()?;
                let transport_mode = format!("{:?}", TransportMode::of(leg.pc().config()));
                let audio = leg
                    .negotiated()
                    .and_then(|p| p.audio.map(|c| (c.codec, c.payload_type)));
                let remote_addr = leg.remote_media_addr();
                let peer_advertised = leg.peer_advertised_addr();
                let latched = if leg.is_direct_rtp() {
                    peer_advertised
                        .as_deref()
                        .map(|adv| remote_addr.as_deref() != Some(adv))
                } else {
                    None
                };
                let first_rx_after_s = activated.and_then(|activated| {
                    first_rx
                        .map(|first| {
                            first.saturating_duration_since(activated).as_secs_f64()
                        })
                });
                let rtcp = leg.rtcp_stats().snapshot();
                Some(crate::media_health::LegMediaHealth {
                    leg_id: leg.id().to_string(),
                    egress_mode: if leg.egress_is_relay() {
                        crate::media_health::MediaEgressMode::DirectRtpForwarding
                    } else { crate::media_health::MediaEgressMode::PcmPacing },
                    volume_egress: if leg.egress_is_relay() { None }
                        else { leg.volume_summary(Duration::from_millis(config.window_ms)) },
                    side,
                    transport_mode,
                    codec: audio.map(|(c, _)| format!("{c:?}")),
                    payload_type: audio.map(|(_, pt)| pt),
                    advertised_addr: leg.advertised_addr(),
                    latched,
                    remote_addr,
                    peer_advertised_addr: peer_advertised,
                    ingress_packets: sample.ingress,
                    egress_packets: sample.egress,
                    transport_rx_packets: sample.transport_rx,
                    transport_tx_packets: sample.transport_tx,
                    ingress_delta: delta.ingress,
                    egress_delta: delta.egress,
                    rx_delta: delta.transport_rx,
                    tx_delta: delta.transport_tx,
                    rx_gap_delta: delta.transport_rx.saturating_sub(delta.ingress),
                    jitter_ms: rtcp.jitter_ms().unwrap_or(0.0),
                    rtt_ms: rtcp.rtt_ms().unwrap_or(0.0),
                    fraction_lost_pct: rtcp.fraction_lost as f64 / 255.0 * 100.0,
                    ms_since_last_rx: last_rx.map(|t| t.elapsed().as_millis() as u64),
                    first_rx_after_s,
                    stalled: stalled_by_age && sample.transport_rx == 0,
                })
            };
            let legs_health: Vec<crate::media_health::LegMediaHealth> = [
                build_leg_health("caller", &la, &sa, &da, first_rx.0, last_rx.0),
                build_leg_health("callee", &lb, &sb, &db, first_rx.1, last_rx.1),
            ]
            .into_iter()
            .flatten()
            .collect();
            if !legs_health.is_empty() {
                let snapshot = Arc::new(crate::media_health::MediaHealthSnapshot {
                    route_age_secs,
                    relay_mode,
                    legs: legs_health,
                });
                let _ = health.tx.send(Some(snapshot));
            }
            // Track first/last inbound observations from cumulative
            // counters (must run before prev_* is overwritten).
            let now = std::time::Instant::now();
            if sa.as_ref().is_some_and(|s| s.transport_rx > 0) {
                if first_rx.0.is_none() {
                    first_rx.0 = Some(now);
                }
                last_rx.0 = Some(now);
            }
            if sb.as_ref().is_some_and(|s| s.transport_rx > 0) {
                if first_rx.1.is_none() {
                    first_rx.1 = Some(now);
                }
                last_rx.1 = Some(now);
            }

            prev_a = sa;
            prev_b = sb;
            prev_video_relayed = video_relayed;
        }
    });
}

/// The audio receiver track of a PC — the depacketized inbound audio that
/// [`EgressSource::TranscodePeer`] pulls from. Present after SDP negotiation.
fn get_audio_recv_track(pc: &rustrtc::PeerConnection) -> Option<Arc<dyn MediaStreamTrack>> {
    pc.get_transceivers()
        .into_iter()
        .find(|t| t.kind() == MediaKind::Audio)
        .and_then(|t| t.receiver())
        .map(|r| -> Arc<dyn MediaStreamTrack> { r.track() })
}

/// Read the SDES-MID (extension id, mid value) from a leg's sender for the
/// given media kind — the tuple the rewrite bridge needs to stamp the MID
/// header extension on forwarded packets so a WebRTC receiver can attribute
/// them to the negotiated track regardless of their (relay) SSRC.
fn sdes_mid_for_kind(leg: &Leg, kind: rustrtc::MediaKind) -> Option<(u8, std::sync::Arc<str>)> {
    leg.pc()
        .get_transceivers()
        .into_iter()
        .find(|t| t.kind() == kind)
        .and_then(|t| t.sender())
        .and_then(|s| s.sdes_mid())
}

/// Whether the relay strips RTP header extensions before forwarding to a leg
/// of this transport. The extensions a WebRTC source sends (abs-send-time,
/// audio-level, transport-cc, mid) use the ids it negotiated with us, which a
/// SIP peer never agreed to, plain RTP or SDES-SRTP alike. A negotiated
/// destination SDES-MID must still be stamped after stripping those source
/// extensions, including for bundled SIP peers such as Linphone.
fn strip_extensions_toward(destination: &TransportMode) -> bool {
    *destination != TransportMode::WebRtc
}

/// Build `(src_pt, dst_pt)` remaps for source telephone-event PTs that the
/// destination leg did not negotiate directly.
fn dtmf_relay_maps(
    src: &NegotiatedLegProfile,
    dst: &NegotiatedLegProfile,
    src_audio_pt: u8,
) -> Vec<(u8, u8)> {
    let Some(dst_dtmf) = dst.dtmf.as_ref() else {
        return Vec::new();
    };
    let dst_pts = dst.dtmf_pts();
    let mut src_pts: Vec<u8> = src.dtmf_pts().into_iter().collect();
    src_pts.sort_unstable();
    src_pts
        .into_iter()
        .filter(|&pt| pt != src_audio_pt && !dst_pts.contains(&pt))
        .map(|pt| (pt, dst_dtmf.payload_type))
        .collect()
}

/// Rewrite rules for one direction of audio relay.
///
/// The catch-all rule (`match_payload_type: None`) rewrites SSRC and SDES-MID
/// only — **never** payload type — so RFC 3389 PT 13 Comfort Noise, same-PT
/// DTMF, or secondary negotiated PTs are never overwritten with the destination
/// voice PT when the two legs use different voice payload types (e.g. Opus
/// PT 111 ↔ PT 96). Voice and DTMF payload-type remaps use exact PT matches.
fn audio_relay_rules(
    out_ssrc: u32,
    (src_audio_pt, dst_audio_pt): (u8, u8),
    dtmf_maps: &[(u8, u8)],
    mid: &Option<(u8, std::sync::Arc<str>)>,
) -> Vec<RtpRewriteRule> {
    let (mid_id, mid_val) = mid
        .as_ref()
        .map(|m| (Some(m.0), Some(m.1.to_string())))
        .unwrap_or((None, None));
    let mut rules = vec![RtpRewriteRule {
        match_payload_type: None,
        out_ssrc,
        out_payload_type: None,
        sdes_mid_extension_id: mid_id,
        sdes_mid: mid_val.clone(),
        rtx: None,
    }];
    if src_audio_pt != dst_audio_pt {
        rules.push(RtpRewriteRule {
            match_payload_type: Some(src_audio_pt),
            out_ssrc,
            out_payload_type: Some(dst_audio_pt),
            sdes_mid_extension_id: mid_id,
            sdes_mid: mid_val.clone(),
            rtx: None,
        });
    }
    for &(src_pt, dst_pt) in dtmf_maps {
        if src_pt != dst_pt {
            rules.push(RtpRewriteRule {
                match_payload_type: Some(src_pt),
                out_ssrc,
                out_payload_type: Some(dst_pt),
                sdes_mid_extension_id: mid_id,
                sdes_mid: mid_val.clone(),
                rtx: None,
            });
        }
    }
    rules
}

struct VideoRelayRtx {
    source_ssrcs: Option<(u32, u32)>,
    sender: Option<(u32, Arc<AtomicU16>)>,
}

impl PartialEq for VideoRelayRtx {
    fn eq(&self, other: &Self) -> bool {
        self.source_ssrcs == other.source_ssrcs
            && match (&self.sender, &other.sender) {
                (Some((ssrc, counter)), Some((other_ssrc, other_counter))) => {
                    ssrc == other_ssrc && Arc::ptr_eq(counter, other_counter)
                }
                (None, None) => true,
                _ => false,
            }
    }
}

impl VideoRelayRtx {
    fn from_leg(leg: &Leg) -> Option<Self> {
        let transceiver = leg
            .pc()
            .get_transceivers()
            .into_iter()
            .find(|transceiver| transceiver.kind() == MediaKind::Video)?;
        let source_ssrcs = transceiver.remote_fid_ssrcs();
        let sender = transceiver
            .sender_rtx_ssrc()
            .filter(|&ssrc| ssrc != 0)
            .zip(transceiver.sender().map(|sender| sender.rtx_sequence_counter()));
        Some(Self { source_ssrcs, sender })
    }
}

/// Build the video payload-type rewrite rules for the fast-path relay.
///
/// The relay must match every supported video payload type a leg may actually send,
/// not just the first common profile. Each WebRTC peer picks its own send
/// profile (offerer vs answerer, hardware vs software encoder), so a leg may
/// send any negotiated H264 variant. Each video rule is scoped to its source
/// payload type so a packet uses the corresponding destination codec.
///
/// For each video codec on leg A we add a rule matching that PT and rewriting
/// it to the peer leg's PT for the same (name, fmtp) codec, stamped with the
/// destination leg's video sender SSRC; the mirror covers B→A. BUNDLE payload
/// collisions are prevented while constructing the bundled leg's SDP. An RTX
/// repair is associated with the same primary rule so the repair can use the
/// primary stream's sequence and timestamp mapping.
fn video_relay_rules(
    a: &[NegotiatedVideoCodec],
    b: &[NegotiatedVideoCodec],
    a_video_ssrc: u32,
    b_video_ssrc: u32,
    a_video_mid: Option<(u8, std::sync::Arc<str>)>,
    b_video_mid: Option<(u8, std::sync::Arc<str>)>,
    [a_rtx, b_rtx]: [Option<&VideoRelayRtx>; 2],
) -> (Vec<RtpRewriteRule>, Vec<RtpRewriteRule>) {
    let mid_fields = |m: &Option<(u8, std::sync::Arc<str>)>| {
        m.as_ref()
            .map(|m| (m.0, m.1.to_string()))
            .map(|(id, mid)| (Some(id), Some(mid)))
            .unwrap_or((None, None))
    };
    let (b_mid_id, b_mid) = mid_fields(&b_video_mid);
    let (a_mid_id, a_mid) = mid_fields(&a_video_mid);

    let [a_to_b, b_to_a] = [
        (a, b, b_video_ssrc, b_mid_id, b_mid, a_rtx, b_rtx),
        (b, a, a_video_ssrc, a_mid_id, a_mid, b_rtx, a_rtx),
    ]
    .map(|(source, target, out_ssrc, mid_id, mid, source_rtx, target_rtx)| {
        let target_sender = target_rtx.and_then(|rtx| rtx.sender.as_ref());
        source
            .iter()
            .filter_map(|source_codec| {
                let target_codec = source_codec.relay_peer(target, target_sender.is_some())?;
                let rtx = source_codec
                    .rtx_payload_type
                    .zip(target_codec.rtx_payload_type)
                    .zip(target_sender)
                    .map(|((source_pt, target_pt), (ssrc, sequence))| RtpRtxRewrite {
                        source_payload_type: source_pt,
                        source_ssrcs: source_rtx.and_then(|rtx| rtx.source_ssrcs),
                        destination: RtxSenderConfig {
                            rtx_ssrc: *ssrc,
                            rtx_payload_type: target_pt,
                        },
                        sequence: sequence.clone(),
                    });
                Some(RtpRewriteRule {
                    match_payload_type: Some(source_codec.payload_type),
                    out_ssrc,
                    out_payload_type: Some(target_codec.payload_type),
                    sdes_mid_extension_id: mid_id,
                    sdes_mid: mid.clone(),
                    rtx,
                })
            })
            .collect()
    });
    (a_to_b, b_to_a)
}

/// The RTP transport used to send RTCP to a leg's remote peer (the PC's
/// muxed media transport, from the video sender — all media shares it).
fn leg_send_transport(
    leg: &Leg,
    kind: MediaKind,
) -> Option<Arc<rustrtc::transports::rtp::RtpTransport>> {
    leg.pc()
        .get_transceivers()
        .into_iter()
        .filter(|t| t.kind() == kind)
        .find_map(|t| t.sender().and_then(|s| s.transport()))
}

/// Wire RTCP feedback relay for the fast-path RTP relay.
///
/// The RTP rewrite bridge forwards only RTP; each leg's RTCP (PLI/FIR/NACK) is
/// consumed locally by rustrtc. A WebRTC receiver depends on PLI to recover a
/// lost initial keyframe and NACK to recover lost packets — without them, a
/// single missed keyframe is unrecoverable and the video stays black in one
/// direction. This subscribes to each leg's audio/video sender feedback and
/// forwards PLI/NACK to the peer leg's transport, rewriting `media_ssrc` from
/// the relayed SSRC to the active source on the sender's outbound timeline.
/// NACK packet numbers are reverse-mapped through that same timeline.
fn wire_rtcp_relay(
    a: &Leg,
    b: &Leg,
    pa: &NegotiatedLegProfile,
    pb: &NegotiatedLegProfile,
    cancel: CancellationToken,
    forwarder_count: Arc<AtomicUsize>,
) {
    let a_video_pts: Vec<u8> = pa.video.iter().map(|video| video.payload_type).collect();
    let b_video_pts: Vec<u8> = pb.video.iter().map(|video| video.payload_type).collect();
    let a_audio_pt = pa.audio.as_ref().map(|c| c.payload_type);
    let b_audio_pt = pb.audio.as_ref().map(|c| c.payload_type);

    // Bob's feedback (leg A senders) → forward to alice (leg B transport).
    wire_rtcp_sender_forward(
        a.clone(),
        b.clone(),
        MediaKind::Video,
        b_video_pts,
        cancel.clone(),
        forwarder_count.clone(),
    );
    let b_audio_pts: Vec<u8> = b_audio_pt.into_iter().collect();
    wire_rtcp_sender_forward(
        a.clone(),
        b.clone(),
        MediaKind::Audio,
        b_audio_pts,
        cancel.clone(),
        forwarder_count.clone(),
    );

    // Alice's feedback (leg B senders) → forward to bob (leg A transport).
    wire_rtcp_sender_forward(
        b.clone(),
        a.clone(),
        MediaKind::Video,
        a_video_pts,
        cancel.clone(),
        forwarder_count.clone(),
    );
    let a_audio_pts: Vec<u8> = a_audio_pt.into_iter().collect();
    wire_rtcp_sender_forward(
        b.clone(),
        a.clone(),
        MediaKind::Audio,
        a_audio_pts,
        cancel,
        forwarder_count,
    );
}

/// Spawn one RTCP-forwarding task: feedback (PLI/FIR/NACK) targeting a sender of
/// `src_leg` is rewritten to the timeline's active source SSRC and pushed to
/// the peer via `dst_leg`'s send transport after confirming the source is on that leg.
///
/// The sender transports only exist after the DTLS/SRTP handshake completes
/// (post-answer), so the task waits for them before subscribing/forwarding.
fn wire_rtcp_sender_forward(
    src_leg: Leg,
    dst_leg: Leg,
    kind: MediaKind,
    dst_pts: Vec<u8>,
    cancel: CancellationToken,
    forwarder_count: Arc<AtomicUsize>,
) {
    let sender = src_leg
        .pc()
        .get_transceivers()
        .into_iter()
        .find(|t| t.kind() == kind)
        .and_then(|t| t.sender());
    let Some(sender) = sender else { return };
    let source_ssrc = sender.ssrc();
    let timeline = sender.timeline();
    if dst_pts.is_empty() {
        return;
    }
    let mut rx = sender.subscribe_rtcp();
    let dst_tap = dst_leg.ingress_tap().clone();
    forwarder_count.fetch_add(1, Ordering::SeqCst);
    spawn_inherited(async move {
        // Decrement on EVERY exit path so the leak regression counter stays
        // accurate even when the task aborts early (cancelled / no transport).
        struct Guard(Arc<AtomicUsize>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _guard = Guard(forwarder_count);
        // Wait for the destination leg to reach `PeerConnectionState::Connected`
        // (returns immediately when already connected; keyed send transports
        // attach before `Connected`), then resolve `kind`'s transport before
        // falling back to Audio. Abort early on cancellation or peer failure.
        let wait_timeout = dst_leg.relay_ready_timeout();
        let connected = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            res = tokio::time::timeout(wait_timeout, dst_leg.pc().wait_for_connected()) => res,
        };
        if !matches!(connected, Ok(Ok(()))) {
            return;
        }
        let Some(dst_tx) = leg_send_transport(&dst_leg, kind)
            .or_else(|| leg_send_transport(&dst_leg, MediaKind::Audio))
        else {
            return;
        };

        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                packet = rx.recv() => {
                    use rustrtc::rtp::{
                        FirRequest, FullIntraRequest, GenericNack, PictureLossIndication,
                        ReceiverReport, RtcpPacket,
                    };

                    let packet = match packet {
                        Ok(packet) => packet,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            debug!(
                                skipped,
                                kind = ?kind,
                                "RTCP forwarder lagged behind broadcast channel; continuing"
                            );
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    // The number space in an audio NACK belongs to the
                    // downstream sender. Resolve each number through the RTP
                    // rewrite history that produced it - a hole inside a
                    // stable source, a hole a retired source left behind, or
                    // a locally injected control packet (no upstream identity)
                    // - instead of mapping everything onto the active run.
                    if let RtcpPacket::GenericNack(nack) = &packet {
                        if nack.media_ssrc == source_ssrc
                            && let Some(downstream) = sender.transport()
                        {
                            let upstream = dst_tx.clone();
                            let sources = if kind == MediaKind::Audio {
                                upstream.rewrite_nack_sources(
                                    &downstream,
                                    source_ssrc,
                                    &nack.lost_packets,
                                )
                            } else {
                                // The vendor timeline owns active-run video NACK mapping.
                                timeline
                                    .peer_source_ssrc()
                                    .map(|ssrc| (ssrc, timeline.translate_nack(ssrc, &nack.lost_packets)))
                                    .into_iter()
                                    .collect()
                            };
                            for (media_ssrc, lost_packets) in sources {
                                if lost_packets.is_empty() {
                                    continue;
                                }
                                // Compound RTCP for SIP peers without rtcp-rsize.
                                let rr = RtcpPacket::ReceiverReport(ReceiverReport {
                                    sender_ssrc: nack.sender_ssrc,
                                    report_blocks: Vec::new(),
                                });
                                let feedback = RtcpPacket::GenericNack(GenericNack {
                                    sender_ssrc: nack.sender_ssrc,
                                    media_ssrc,
                                    lost_packets,
                                });
                                if upstream.send_rtcp(&[rr, feedback]).await.is_err() {
                                    break;
                                }
                            }
                        }
                        continue;
                    }
                    // The timeline identifies the active source. The ingress tap
                    // verifies that source belongs to this leg and media type.
                    let Some(target) = timeline.peer_source_ssrc() else {
                        continue;
                    };
                    if !dst_tap.has_ingress_ssrc_for_pts(target, &dst_pts) {
                        continue;
                    }
                    let (sender_ssrc, forwarded) = match packet {
                        RtcpPacket::PictureLossIndication(pli) => (
                            pli.sender_ssrc,
                            RtcpPacket::PictureLossIndication(PictureLossIndication {
                                sender_ssrc: pli.sender_ssrc,
                                media_ssrc: target,
                            }),
                        ),
                        RtcpPacket::FullIntraRequest(fir) => {
                            let Some(request) = fir
                                .requests
                                .iter()
                                .find(|request| request.ssrc == source_ssrc)
                            else {
                                continue;
                            };
                            (
                                fir.sender_ssrc,
                                RtcpPacket::FullIntraRequest(FullIntraRequest {
                                    sender_ssrc: fir.sender_ssrc,
                                    requests: vec![FirRequest {
                                        ssrc: target,
                                        sequence_number: request.sequence_number,
                                    }],
                                }),
                            )
                        }
                        _ => continue,
                    };
                    // RFC 3550 §6.1: prepend an empty Receiver Report so the
                    // forwarded feedback is a valid compound RTCP packet for
                    // SIP peers that did not negotiate RFC 5506 `a=rtcp-rsize`.
                    let rr = RtcpPacket::ReceiverReport(ReceiverReport {
                        sender_ssrc,
                        report_blocks: Vec::new(),
                    });
                    if dst_tx.send_rtcp(&[rr, forwarded]).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::leg::{LegConfig, LegInner};
    use crate::negotiate::CodecInfo;

    fn ingress_sample(ssrc: u32, received: u64, lost: i64) -> IngressSample {
        IngressSample { kind: MediaKind::Audio, ssrc, clock_rate: 8000, received, lost, jitter_ms: None }
    }

    /// The window loss comes from the receiver's own sequence counters, so a
    /// loss-free stream reports zero however the remote RTCP timing falls.
    #[test]
    fn ingress_loss_delta_uses_sequence_counters() {
        let prev = [ingress_sample(7, 1000, 0)];
        assert_eq!(ingress_loss_delta(&[ingress_sample(7, 1250, 0)], &prev), (250, 0));
        assert_eq!(ingress_loss_delta(&[ingress_sample(7, 1245, 5)], &prev), (250, 5));
    }

    #[test]
    fn ingress_loss_delta_fresh_stream_uses_cumulative_counters() {
        // First sample: the cumulative counters are the window.
        assert_eq!(ingress_loss_delta(&[ingress_sample(7, 500, 2)], &[]), (502, 2));
        // New SSRC: the old stream's counters do not apply.
        let prev = [ingress_sample(7, 5000, 40)];
        assert_eq!(ingress_loss_delta(&[ingress_sample(9, 100, 1)], &prev), (101, 1));
        assert_eq!(ingress_loss_delta(&[], &prev), (0, 0));
    }

    /// Late packets lower the cumulative loss; that window reports none.
    #[test]
    fn ingress_loss_delta_late_recovery_reports_no_loss() {
        let prev = [ingress_sample(7, 1000, 10)];
        assert_eq!(ingress_loss_delta(&[ingress_sample(7, 1250, 4)], &prev), (250, 0));
    }

    #[test]
    fn collect_inbound_samples_classifies_audio_and_video_regardless_of_order() {
        use rustrtc::stats::{StatsEntry, StatsId, StatsKind};
        let video = StatsEntry::new(StatsId::new("inbound-rtp-2002"), StatsKind::InboundRtp)
            .with_value("ssrc", serde_json::json!(2002u32))
            .with_value("packetsReceived", serde_json::json!(400u64))
            .with_value("jitter", serde_json::json!(900u32)) // 10ms at 90kHz (would be 112.5ms at 8kHz!)
            .with_value("packetsLost", serde_json::json!(50i64));
        let audio = StatsEntry::new(StatsId::new("inbound-rtp-1001"), StatsKind::InboundRtp)
            .with_value("ssrc", serde_json::json!(1001u32))
            .with_value("packetsReceived", serde_json::json!(250u64))
            .with_value("jitter", serde_json::json!(16u32)) // 2ms at 8kHz
            .with_value("packetsLost", serde_json::json!(0i64));

        // Video listed FIRST (simulating arbitrary HashMap iteration order):
        // audio gets 8 kHz jitter, video gets 90 kHz jitter.
        let streams = collect_inbound_samples(
            &[video.clone(), audio.clone()],
            8000,
            90_000,
            Some(1001),
            |ssrc| ssrc == 2002,
        );
        let picked_audio = streams.iter().find(|s| s.kind == MediaKind::Audio).expect("audio");
        let picked_video = streams.iter().find(|s| s.kind == MediaKind::Video).expect("video");
        assert_eq!(picked_audio.ssrc, 1001);
        assert_eq!(picked_audio.clock_rate, 8000);
        assert_eq!(picked_audio.jitter_ms, Some(2.0));
        assert_eq!(picked_video.ssrc, 2002);
        assert_eq!(picked_video.clock_rate, 90_000);
        assert_eq!(picked_video.jitter_ms, Some(10.0));

        // Even without explicit audio_ssrc, excluding known video SSRC picks audio.
        let streams_fallback = collect_inbound_samples(
            &[video.clone(), audio],
            8000,
            90_000,
            None,
            |ssrc| ssrc == 2002,
        );
        assert_eq!(
            streams_fallback.iter().find(|s| s.kind == MediaKind::Audio).map(|s| s.ssrc),
            Some(1001),
        );

        // If only a video SSRC exists so far, it is classified as Video, never Audio.
        let video_only = collect_inbound_samples(&[video], 8000, 90_000, None, |ssrc| ssrc == 2002);
        assert!(video_only.iter().all(|s| s.kind == MediaKind::Video));
    }

    #[test]
    fn ingress_loss_delta_sums_audio_and_video_streams() {
        let prev = vec![
            IngressSample { kind: MediaKind::Audio, ssrc: 1001, clock_rate: 8000, received: 250, lost: 0, jitter_ms: None },
            IngressSample { kind: MediaKind::Video, ssrc: 2002, clock_rate: 90_000, received: 300, lost: 10, jitter_ms: None },
        ];
        // Reversed order on next tick; audio clean, video lost 3 more packets.
        let cur = vec![
            IngressSample { kind: MediaKind::Video, ssrc: 2002, clock_rate: 90_000, received: 600, lost: 13, jitter_ms: None },
            IngressSample { kind: MediaKind::Audio, ssrc: 1001, clock_rate: 8000, received: 500, lost: 0, jitter_ms: None },
        ];
        assert_eq!(ingress_loss_delta(&cur, &prev), (250 + 303, 3));
    }

    #[test]
    fn relay_internal_drops_handles_asymmetric_video_and_real_drops() {
        // Leg A (SIP) turned video OFF (audio-only 250 pkts); Leg B (WebRTC)
        // still sends 250 audio + 1130 video = 1380 ingress.
        let da = LegSampleDelta {
            ingress: 250,
            egress: 250,
            video_ingress: 0,
            video_egress: 0,
            ..Default::default()
        };
        let db = LegSampleDelta {
            ingress: 1380,
            egress: 250,
            video_ingress: 1130,
            video_egress: 0,
            ..Default::default()
        };
        // Video not relayed → unrelayed video is ignored, no false rx_idrop.
        assert_eq!(relay_internal_drops(&da, &db, true, false), 0);

        // Real audio drop while video is OFF must still be reported.
        let da_audio_drop = LegSampleDelta { egress: 230, ..da.clone() };
        assert_eq!(relay_internal_drops(&da_audio_drop, &db, true, false), 20);

        // When video IS relayed across the full window, video drops ARE reported.
        let da_vid_relayed = LegSampleDelta {
            ingress: 500,
            egress: 1300,
            video_ingress: 250,
            video_egress: 1050,
            ..Default::default()
        };
        let db_vid_relayed = LegSampleDelta {
            ingress: 1380,
            egress: 500,
            video_ingress: 1130,
            video_egress: 250,
            ..Default::default()
        };
        assert_eq!(relay_internal_drops(&da_vid_relayed, &db_vid_relayed, true, true), 80);
    }

    /// Leak regression for the spawned monitors (they are no longer visible
    /// to the session-side TaskGuard counter): both monitor tasks must
    /// terminate once the bridge — the watch senders — is dropped, and must
    /// not emit any event after that.
    #[tokio::test]
    async fn monitor_tasks_exit_when_bridge_drops() {
        use tokio::sync::mpsc;

        let mut mb = MediaBridge::new("monitor-exit");
        let leg = LegInner::new("a", &LegConfig::rtp_pcmu(), None).unwrap();
        mb.replace_leg(LegSide::A, leg).await;

        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let health = mb.spawn_health_monitor(Some(1), Some(0), move |ev| {
            let _ = event_tx.send(ev);
        });
        let relay = mb.spawn_relay_arm_monitor(|| {});

        mb.close();
        drop(mb);

        // The bridge is gone: both watch senders are dropped, so both tasks
        // must observe the closed channels and exit promptly.
        tokio::time::timeout(Duration::from_secs(2), health)
            .await
            .expect("health monitor must exit once the bridge drops")
            .expect("health monitor task must not panic");
        tokio::time::timeout(Duration::from_secs(2), relay)
            .await
            .expect("relay-arm monitor must exit once the bridge drops")
            .expect("relay-arm monitor task must not panic");

        // And nothing may be emitted after the drop.
        assert!(
            event_rx.try_recv().is_err(),
            "no health events may arrive after the bridge dropped"
        );
    }

    /// Forwarded header extensions survive only toward WebRTC legs: SIP
    /// peers (plain RTP and SDES-SRTP) never negotiated the source's ids.
    #[test]
    fn relay_strips_extensions_toward_non_webrtc_legs() {
        use crate::TransportMode;
        assert!(strip_extensions_toward(&TransportMode::Rtp));
        assert!(strip_extensions_toward(&TransportMode::Srtp));
        assert!(!strip_extensions_toward(&TransportMode::WebRtc));
    }

    #[derive(Clone, Default)]
    struct RouteLogs(Arc<parking_lot::Mutex<Vec<std::collections::BTreeMap<String, String>>>>);
    impl tracing::Subscriber for RouteLogs {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool { true }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id { tracing::span::Id::from_u64(1) }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            #[derive(Default)]
            struct Fields(std::collections::BTreeMap<String, String>);
            impl tracing::field::Visit for Fields {
                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    self.0.insert(field.name().into(), value.into());
                }
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    self.0.insert(field.name().into(), format!("{value:?}"));
                }
            }
            let mut fields = Fields::default();
            event.record(&mut fields);
            if fields.0.get("event").map(String::as_str) == Some("media.route")
                || fields.0.get("message").map(String::as_str) == Some("PCM ingress volume window")
            {
                self.0.lock().push(fields.0);
            }
        }
    }

    #[test]
    fn baseline_health_tick_gates_anomaly_and_telemetry() {
        // First tick: prev never captured → lifetime deltas → no anomaly
        // report, no telemetry. Second tick on: real windowed deltas flow.
        let sample = LegSample {
            audio_packet_samples: None,
            ingress: 3787,
            egress: 7607,
            video_ingress: 0,
            video_egress: 0,
            transport_rx: 3787,
            transport_tx: 7607,
            jitter_us: 0,
            rtt_us: 0,
            fraction_lost: 0,
            recording_queue_drops: 0,
            unknown_pt: 0,
            unknown_pt_val: 0,
            negotiated_pts: String::new(),
            ingress_streams: Vec::new(),
            ingress_recovery: None,
        };
        assert!(is_baseline_health_tick(None, Some(&sample)));
        assert!(is_baseline_health_tick(Some(&sample), None));
        assert!(is_baseline_health_tick(None, None));
        assert!(!is_baseline_health_tick(Some(&sample), Some(&sample)));

        // The lifetime delta the baseline tick would produce: exactly what
        // must NOT reach the anomaly report / telemetry.
        let delta = leg_delta(Some(&sample), None);
        assert_eq!(delta.ingress, 3787);
        assert_eq!(delta.transport_rx, 3787);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn periodic_quality_disabled_restores_health_sampling_cadence() {
        let mut bridge = MediaBridge::new_with_quality_stats(
            "disabled-quality",
            crate::quality_stats::QualityStatsConfig {
                enabled: false,
                sample_interval_ms: 500,
                window_ms: 2000,
                log_interval_ms: 2000,
            },
        );
        bridge
            .replace_leg(
                LegSide::A,
                LegInner::new("caller", &LegConfig::rtp_pcmu(), None).unwrap(),
            )
            .await;
        let mut health = bridge.health_rx();
        tokio::task::yield_now().await;

        // Holding the snapshot lock exposes unexpected fast sampling as a
        // blocked executor. The independent timeout always releases the lock.
        let legs = bridge.legs_shared.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = legs.lock();
            ready_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(3));
        });
        ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let started = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(750)).await;
        let elapsed = started.elapsed();
        let _ = release_tx.send(());
        holder.join().unwrap();
        assert!(
            elapsed < Duration::from_millis(1500),
            "disabled quality sampling must not acquire the leg lock at 500ms: {elapsed:?}"
        );
        tokio::time::timeout(Duration::from_secs(6), health.changed())
            .await
            .expect("existing health sampler must still publish")
            .unwrap();
        let snapshot = health.borrow().clone().unwrap();
        assert_eq!(snapshot.legs.len(), 1);
        assert_eq!(snapshot.legs[0].leg_id, "caller");
        bridge.close();
    }

    #[test]
    fn single_leg_quality_survives_bridge_selection_and_flushes_udp_tail() {
        use std::io::Write;
        #[derive(Clone, Default)]
        struct Output(Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for Output {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let output = Output::default();
        let captured = output.0.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || output.clone())
            .finish();
        let windows = || {
            String::from_utf8(captured.lock().unwrap().clone())
                .unwrap()
                .lines()
                .filter(|line| {
                    line.contains("bridge media quality window")
                        || line.contains("leg media quality window")
                })
                .map(|line| {
                    let stats = line
                        .split_once("stats=")
                        .expect("existing quality format")
                        .1;
                    (
                        line.to_owned(),
                        serde_json::from_str::<serde_json::Value>(stats).unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        tracing::subscriber::with_default(subscriber, || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
                let quality = crate::quality_stats::QualityStatsConfig {
                    enabled: true, sample_interval_ms: 250, window_ms: 2000, log_interval_ms: 2000,
                };
                let mut config = LegConfig::rtp_pcmu();
                config.bind_ips = vec!["127.0.0.1".parse().unwrap()];
                config.external_ips = vec!["127.0.0.1".parse().unwrap()];
                config.enable_latching = false;
                config.comfort_noise = false;
                config.quality_stats = quality.clone();
                config.call_id = Some("single-leg-real-udp".into());
                let caller = LegInner::new("caller", &config, None).unwrap();
                let mut remote_config = config.clone();
                remote_config.quality_stats.enabled = false;
                remote_config.call_id = None;
                let remote = LegInner::new("wire-peer", &remote_config, None).unwrap();
                let offer = caller.create_offer().await.unwrap();
                remote.apply_remote_sdp(&offer, rustrtc::SdpType::Offer).await.unwrap();
                let answer = remote.prepare_answer().await.unwrap().to_sdp_string();
                let answer = remote.commit_local_answer(&answer, rustrtc::SdpType::Answer).await.unwrap();
                caller.apply_remote_sdp(&answer, rustrtc::SdpType::Answer).await.unwrap();
                caller.accept();
                caller.play(Box::new(crate::audio_source::ToneAudioSource::new(
                    440, Duration::from_secs(8), 8000).unwrap()), true, None).await.unwrap();
                let sender = remote.pc().get_transceivers()[0].sender().unwrap();
                let transport = tokio::time::timeout(Duration::from_secs(1), async {
                    loop {
                        if let Some(transport) = sender.transport() { break transport; }
                        tokio::task::yield_now().await;
                    }
                }).await.expect("remote UDP transport must be ready");
                let ssrc = sender.ssrc();
                let traffic = spawn_inherited(async move {
                    for sequence in 0..220 {
                        transport.send_rtp(rustrtc::rtp::RtpPacket::new(
                            rustrtc::rtp::RtpHeader::new(0, sequence, sequence as u32 * 160, ssrc),
                            vec![0xff; 160])).await.unwrap();
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                });
                tokio::time::sleep(Duration::from_millis(2150)).await;
                let first = windows();
                assert_eq!(first.len(), 1, "IVR without any bridge must publish one real periodic window");
                let leg = &first[0].1["legs"][0];
                assert_eq!(leg["leg_id"], "caller");
                assert_eq!(leg["side"], "unknown");
                assert_eq!(leg["egress_report"]["side"], "unknown");
                assert!(first[0].1.get("reports").is_none(), "single-leg reports must appear once under the actual leg");
                assert!(first[0].0.contains("leg media quality window"));
                for direction in ["rx_packets_per_second", "tx_packets_per_second"] {
                    assert!(leg[direction]["avg"].as_f64().unwrap() > 10.0, "real UDP must establish {direction}");
                }
                let mut bridge = MediaBridge::new_with_quality_stats("single-leg-real-udp", quality.clone());
                let callee = LegInner::new("callee", &config, None).unwrap();
                let second_remote = LegInner::new("second-wire-peer", &remote_config, None).unwrap();
                let offer = callee.create_offer().await.unwrap();
                second_remote.apply_remote_sdp(&offer, rustrtc::SdpType::Offer).await.unwrap();
                let answer = second_remote.prepare_answer().await.unwrap().to_sdp_string();
                let answer = second_remote.commit_local_answer(&answer, rustrtc::SdpType::Answer).await.unwrap();
                callee.apply_remote_sdp(&answer, rustrtc::SdpType::Answer).await.unwrap();
                callee.accept();
                bridge.select_pair(caller.clone(), callee.clone()).await.unwrap();
                bridge.bridge().await.unwrap();
                tokio::time::sleep(Duration::from_millis(2100)).await;
                bridge.clear_selection().await.unwrap();
                caller.play(Box::new(crate::audio_source::ToneAudioSource::new(
                    440, Duration::from_secs(1), 8000).unwrap()), true, None).await.unwrap();
                // Leave the now-empty bridge alive for another sampler tick.
                tokio::time::sleep(Duration::from_millis(300)).await;
                traffic.await.unwrap();
                let expected_rx = caller.pc().received_rtp_packets();
                let expected_tx: u64 = caller.pc().get_transceivers().into_iter()
                    .filter_map(|track| track.sender()).map(|sender| sender.packets_sent() as u64).sum();
                let tail_transport = remote.pc().get_transceivers()[0].sender().unwrap().transport().unwrap();
                tail_transport.send_rtp(rustrtc::rtp::RtpPacket::new(
                    rustrtc::rtp::RtpHeader::new(0, 220, 220 * 160, ssrc), vec![0x7f; 160])).await.unwrap();
                tokio::time::timeout(Duration::from_secs(1), async {
                    while caller.pc().received_rtp_packets() == expected_rx { tokio::task::yield_now().await; }
                }).await.unwrap();
                caller.stop(); // Must synchronously preserve pending samples and the final UDP tail.
                caller.stop();
                callee.stop();
                bridge.close();
                let observed = windows();
                let caller_windows: Vec<_> = observed.iter().filter(|(_, stats)|
                    stats["legs"].as_array().unwrap().iter().any(|leg| leg["leg_id"] == "caller")).collect();
                assert_eq!(caller_windows.len(), 3, "bridge selection must not add a second diagnostic owner");
                assert!(observed.iter().all(|(_, stats)| !stats["legs"].as_array().unwrap().is_empty()),
                    "an empty bridge must not publish fabricated zero-rate groups");
                let final_leg = &caller_windows.last().unwrap().1["legs"][0];
                assert_eq!(final_leg["audio_packet_samples"]["ingress"].as_array().unwrap().last().unwrap()["sequence"], 220);
                for (direction, expected) in [("rx_packets_per_second", expected_rx + 1), ("tx_packets_per_second", expected_tx)] {
                    let integrated: f64 = caller_windows.iter().map(|(_, stats)| {
                        let leg = &stats["legs"][0];
                        leg[direction]["avg"].as_f64().unwrap() * leg["observed_ms"].as_u64().unwrap() as f64 / 1000.0
                    }).sum();
                    assert!((integrated - expected as f64).abs() < 2.0,
                        "all measured intervals including the tail must be retained: {direction}={integrated}, actual={expected}");
                }
                assert!(caller_windows.iter().all(|(line, _)| line.contains("single-leg-real-udp")),
                    "every quality window must carry the complete call ID");
                assert!(observed.iter().all(|(line, _)| line.contains("leg media quality window")),
                    "a bridge containing owned legs must not emit duplicate aggregate quality logs");
                println!("single_leg_quality_udp_fixture={}", serde_json::to_string(&caller_windows.iter().map(|(line, stats)|
                    serde_json::json!({"session_id": "single-leg-real-udp", "leg_id": "caller", "raw_log": line, "stats": stats})).collect::<Vec<_>>()).unwrap());
                second_remote.stop();
                remote.stop();
            });
        });
    }

    #[test]
    fn periodic_quality_logs_follow_configured_cadence_for_every_enabled_call() {
        use std::sync::Mutex;
        use tracing::span::{Attributes, Id, Record};
        use tracing::{Event, Metadata, Subscriber};
        #[derive(Clone, Default)]
        struct Logs(Arc<Mutex<Vec<(std::time::Instant, String, String)>>>);
        impl Subscriber for Logs {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool {
                // Enabled quality diagnostics must remain visible at INFO.
                *metadata.level() <= tracing::Level::INFO
            }
            fn new_span(&self, _: &Attributes<'_>) -> Id {
                Id::from_u64(1)
            }
            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}
            fn event(&self, event: &Event<'_>) {
                #[derive(Default)]
                struct Fields {
                    message: String,
                    bridge: String,
                    stats: String,
                    duplicated_volume_fields: usize,
                }
                impl tracing::field::Visit for Fields {
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        match field.name() {
                            "message" => self.message = format!("{value:?}"),
                            "bridge_id" => self.bridge = format!("{value:?}"),
                            "stats" => self.stats = format!("{value:?}"),
                            "volume_a_egress" | "volume_b_egress" => self.duplicated_volume_fields += 1,
                            _ => {}
                        }
                    }
                }
                let mut fields = Fields::default();
                event.record(&mut fields);
                if fields.message == "bridge media quality window" {
                    assert_eq!(fields.duplicated_volume_fields, 0,
                        "PCM has its own complete correlated log; do not duplicate debug objects every interval");
                    self.0
                        .lock()
                        .unwrap()
                        .push((std::time::Instant::now(), fields.bridge, fields.stats));
                }
            }
        }
        let logs = Logs::default();
        let captured = logs.0.clone();
        let expected_ingress = Arc::new(Mutex::new(HashMap::new()));
        let expected = expected_ingress.clone();
        tracing::subscriber::with_default(logs, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    // A leg can report before a bridge counter baseline exists.
                    // Its evidence must survive closing before the next sample.
                    let now = std::time::Instant::now();
                    let mut pending = crate::quality_stats::QualityWindow::new(Duration::from_millis(250));
                    let mut pending_legs = [0, 1].map(|_| crate::quality_stats::QualityWindow::new(Duration::from_millis(250)));
                    pending_legs[0].report(now, 0, [Some(7.0), None, None], 1);
                    emit_quality_window("enabled-initial", &crate::quality_stats::QualityStatsConfig { enabled: true, ..Default::default() }, now + Duration::from_millis(500),
                        &mut pending, &mut pending_legs, &[Some("initial-leg".into()), None], [None, None], [None, None], false, &mut Default::default(), true);
                    let config = crate::quality_stats::QualityStatsConfig {
                        enabled: true,
                        sample_interval_ms: 250,
                        window_ms: 2000,
                        log_interval_ms: 2000,
                    };
                    let mut bridges = Vec::new();
                    let mut remotes = Vec::new();
                    let mut reports = Vec::new();
                    for (name, enabled) in [
                        ("disabled", false),
                        ("enabled-a", true),
                        ("enabled-b", true),
                    ] {
                        let mut settings = config.clone();
                        settings.enabled = enabled;
                        let mut bridge =
                            MediaBridge::new_with_quality_stats(name, settings.clone());
                        let mut leg_config = LegConfig::rtp_pcmu();
                        leg_config.quality_stats = settings;
                        leg_config.bind_ips = vec!["127.0.0.1".parse().unwrap()];
                        leg_config.external_ips = vec!["127.0.0.1".parse().unwrap()];
                        leg_config.enable_latching = false;
                        leg_config.comfort_noise = false;
                        if name == "enabled-b" {
                            leg_config.codecs[0].codec = audio_codec::CodecType::Opus;
                            leg_config.codecs[0].payload_type = 111;
                            leg_config.codecs[0].clock_rate = 48000;
                            leg_config.codecs[0].channels = 2;
                        }
                        let leg = LegInner::new(name, &leg_config, None).unwrap();
                        if enabled {
                            let remote = LegInner::new("remote", &leg_config, None).unwrap();
                            let offer = leg.create_offer().await.unwrap();
                            let answer = remote.answer(&offer).await.unwrap();
                            leg.apply_remote_sdp(&answer, rustrtc::SdpType::Answer).await.unwrap();
                            let local_sender = leg.pc().get_transceivers()[0].sender().unwrap();
                            let remote_sender = remote.pc().get_transceivers()[0].sender().unwrap();
                            let mut rtcp = remote_sender.subscribe_rtcp();
                            leg.accept();
                            // Keep paced peer audio gated: only the wire fixture below
                            // should contribute to the ingress fingerprint samples.
                            let ingress_sender = remote_sender.clone();
                            let codec = remote_sender.params();
                            reports.push(spawn_inherited(async move {
                                let transport = ingress_sender.transport().unwrap();
                                for (delay, sequence) in [(0, 100), (1000, 102), (1250, 101)] {
                                    tokio::time::sleep(Duration::from_millis(delay)).await;
                                    let mut payload = if codec.clock_rate == 8000 {
                                        vec![0xff; 160]
                                    } else {
                                        vec![0xf8, 0xff, 0xfe]
                                    };
                                    if codec.clock_rate == 8000 && sequence == 101 {
                                        payload[80] = 0x7f;
                                    }
                                    transport.send_rtp(rustrtc::rtp::RtpPacket::new(
                                        rustrtc::rtp::RtpHeader::new(codec.payload_type, sequence,
                                            (sequence as u32 - 100) * codec.clock_rate / 50,
                                            ingress_sender.ssrc()),
                                        payload,
                                    )).await.unwrap();
                                }
                            }));
                            if name == "enabled-a" {
                                leg.play(Box::new(crate::audio_source::ToneAudioSource::new(
                                    440, Duration::from_secs(1), 8000,
                                ).unwrap()), true, None).await.unwrap();
                                reports.push(spawn_inherited(async move {
                                    let report = tokio::time::timeout(Duration::from_secs(5), async {
                                        loop {
                                            if let rustrtc::rtp::RtcpPacket::SenderReport(report) = rtcp.recv().await.unwrap() {
                                                break report;
                                            }
                                        }
                                    }).await.expect("peer must receive the automatic production SR");
                                    remote_sender.transport().unwrap().send_rtcp(&[
                                        rustrtc::rtp::RtcpPacket::ReceiverReport(rustrtc::rtp::ReceiverReport {
                                            sender_ssrc: remote_sender.ssrc(),
                                            report_blocks: vec![rustrtc::rtp::ReportBlock {
                                                ssrc: local_sender.ssrc(), fraction_lost: 32,
                                                packets_lost: 1, highest_sequence: 100, jitter: 16,
                                                last_sender_report: (report.ntp_most << 16) | (report.ntp_least >> 16),
                                                delay_since_last_sender_report: 0,
                                            }],
                                        }),
                                    ]).await.unwrap();
                                }));
                            }
                            remotes.push(remote);
                        }
                        bridge.replace_leg(LegSide::A, leg).await;
                        if name == "enabled-a" {
                            let idle = LegInner::new("idle-callee", &leg_config, None).unwrap();
                            bridge.replace_leg(LegSide::B, idle).await;
                        }
                        bridges.push(bridge);
                    }
                    for report in reports {
                        report.await.unwrap();
                    }
                    tokio::time::timeout(Duration::from_secs(1), async {
                        loop {
                            let report = bridges[1].leg(LegSide::A).unwrap().rtcp_stats().snapshot();
                            // Playback may produce an earlier opportunistic RR; wait for the wire fixture's report.
                            if report.jitter_us == 2000 && report.fraction_lost == 32 && report.packets_lost == 1 {
                                break;
                            }
                            tokio::task::yield_now().await;
                        }
                    }).await.expect("the bridge must receive the final remote report before closing");
                    for bridge in &bridges[1..] {
                        let leg = bridge.leg(LegSide::A).unwrap();
                        let receiver = leg.pc().get_transceivers()[0].receiver().unwrap();
                        let values = leg.pc().get_stats().await.unwrap().entries.into_iter().find(|entry|
                            entry.kind == rustrtc::stats::StatsKind::InboundRtp
                            && entry.values["ssrc"].as_u64() == Some(receiver.ssrc() as u64)).unwrap().values;
                        assert!(sample_leg(&leg, true).await.audio_ingress().is_some(), "live RTC stats must reach the quality sampler: {values:?}");
                        let clock_rate = leg.negotiated().unwrap().audio.unwrap().clock_rate;
                        expected.lock().unwrap().insert(leg.id().to_string(),
                            (clock_rate, values["jitter"].as_f64().unwrap() * 1000.0 / clock_rate as f64));
                    }
                    bridges[2].clear_selection().await.unwrap();
                    for bridge in &mut bridges {
                        bridge.close();
                        bridge.close();
                    }
                    tokio::time::timeout(Duration::from_secs(1), async {
                        loop {
                            if captured.lock().unwrap().len() >= 4 {
                                break;
                            }
                            tokio::task::yield_now().await;
                        }
                    }).await.expect("all enabled bridges must publish their final windows before runtime shutdown");
                    drop(remotes);
                    drop(bridges);
                });
        });
        let lines = captured.lock().unwrap();
        assert_eq!(
            lines.len(),
            5,
            "every enabled bridge retains all pending leg, periodic and final windows exactly once"
        );
        assert!(
            lines.iter().all(|(_, id, _)| id.contains("enabled-")),
            "default-off bridge must stay silent"
        );
        let initial_leg = lines
            .iter()
            .find(|(_, id, _)| id.contains("enabled-initial"))
            .expect("a leg report must not depend on a bridge counter sample");
        let initial_stats: serde_json::Value = serde_json::from_str(&initial_leg.2).unwrap();
        assert!(initial_stats["rx_packets_per_second"].is_null());
        assert_eq!(initial_stats["legs"][0]["leg_id"], "initial-leg");
        assert_eq!(
            initial_stats["legs"][0]["egress_report"]["jitter_ms"]["avg"],
            7.0
        );
        for id in ["enabled-a", "enabled-b"] {
            let per_call: Vec<_> = lines.iter().filter(|(_, bridge, _)| bridge.contains(id)).collect();
            assert_eq!(per_call.len(), 2, "each call must retain both windows");
            assert!(per_call[1].0.duration_since(per_call[0].0) < Duration::from_millis(1900),
                "the last report must survive closing before the next periodic window");
            let mut fingerprints = std::collections::BTreeMap::new();
            for (_, _, stats) in &per_call {
                assert!(!stats.contains('\n'), "quality stats must stay on one line");
                let stats: serde_json::Value = serde_json::from_str(stats)
                    .expect("quality log stats must be JSON");
                assert!(stats["window_ms"].as_u64().unwrap() > 0);
                assert!(
                    stats["observed_ms"].as_u64().unwrap() <= stats["window_ms"].as_u64().unwrap(),
                    "logs report their actual measured interval, including final short groups"
                );
                assert_eq!(stats["reports"][0]["side"], "caller");
                assert_eq!(stats["reports"][0]["direction"], "egress");
                let legs = stats["legs"].as_array().expect("window must retain exact per-leg measurements");
                assert_eq!(legs.len(), if id == "enabled-a" { 2 } else { 1 });
                assert_eq!(legs[0]["leg_id"], id);
                assert_eq!(legs[0]["side"], "caller");
                let packets = &legs[0]["audio_packet_samples"];
                let received = packets["ingress"]
                    .as_array()
                    .expect("enabled diagnostics must retain real ingress packet metadata");
                assert!(!received.is_empty(), "the peer delivered audio over UDP");
                assert!(received.len() <= 4, "packet evidence must remain bounded");
                for packet in received {
                    assert_eq!(
                        packet["payload_type"],
                        if id == "enabled-a" { 0 } else { 111 }
                    );
                    assert!(packet["payload_bytes"].as_u64().unwrap() > 0);
                    assert!(packet["ssrc"].as_u64().unwrap() > 0);
                    assert!(packet["sequence"].as_u64().is_some());
                    assert!(packet["timestamp"].as_u64().is_some());
                    let hash = packet["payload_hash"]
                        .as_str()
                        .expect("payload fingerprint");
                    assert_eq!(hash.len(), 16);
                    assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
                    fingerprints.insert(packet["sequence"].as_u64().unwrap(), hash.to_owned());
                    assert!(
                        packet.get("payload").is_none(),
                        "audio bytes must not enter logs"
                    );
                }
                if id == "enabled-a" {
                    let sent = packets["egress_attempts"]
                        .as_array()
                        .expect("plaintext output samples must be identified as pre-send attempts");
                    assert!(
                        !sent.is_empty(),
                        "the tone reached the egress observation point"
                    );
                    assert!(
                        packets.get("egress").is_none(),
                        "samples are not wire delivery acknowledgements"
                    );
                    assert!(sent.len() <= 4, "packet evidence must remain bounded");
                    assert!(
                        sent.iter()
                            .all(|packet| packet["payload_type"] == 0 && packet["payload_bytes"] == 160)
                    );
                }
                assert_eq!(legs[0]["egress_report"]["side"], "caller");
                assert_eq!(legs[0]["egress_report"]["direction"], "egress");
                let ingress = &legs[0]["ingress_report"];
                assert_eq!(ingress["clock_rate"], if id == "enabled-a" { 8000 } else { 48000 }, "missing ingress quality: {stats}");
                assert!(ingress["ssrc"].as_u64().unwrap() > 0);
                assert!(ingress["jitter_ms"]["avg"].as_f64().unwrap() > 0.0);
                assert_eq!(legs[0]["rx_packets_per_second"], stats["rx_packets_per_second"]);
                assert_eq!(legs[0]["tx_packets_per_second"], stats["tx_packets_per_second"]);
                if id == "enabled-a" {
                    assert_eq!(legs[1]["leg_id"], "idle-callee");
                    assert_eq!(legs[1]["side"], "callee");
                    assert_eq!(legs[1]["rx_packets_per_second"]["avg"], 0.0);
                    assert_eq!(legs[1]["tx_packets_per_second"]["avg"], 0.0);
                    assert!(legs[1]["egress_report"]["rtt_ms"].is_null());
                }
                assert!(stats["reports"][1]["rtt_ms"].is_null());
            }
            if id == "enabled-a" {
                let same_payload_a = fingerprints.get(&100).expect("first wire fixture packet");
                let same_payload_b = fingerprints.get(&102).expect("second wire fixture packet");
                let changed_payload = fingerprints.get(&101).expect("changed wire fixture packet");
                assert_eq!(
                    same_payload_a, same_payload_b,
                    "changing RTP sequence/timestamp must not change the payload fingerprint"
                );
                assert_ne!(
                    same_payload_a, changed_payload,
                    "changing a payload byte must change its diagnostic fingerprint"
                );
            }
            let initial: serde_json::Value = serde_json::from_str(&per_call[0].2).unwrap();
            assert_eq!(initial["counter_resets"], 0,
                "the first observed leg establishes a baseline, not a counter reset");
            assert_eq!(initial["sampling_gaps"], 0,
                "initializing a bridge must not report a lost sample");
            let stats: serde_json::Value = serde_json::from_str(&per_call[1].2).unwrap();
            assert_eq!(stats["counter_resets"], 0,
                "normal shutdown of a cleared selection must not invent a counter reset");
            assert_eq!(stats["sampling_gaps"], 0,
                "normal shutdown must retain the observed window without inventing a gap");
            assert!(stats["observed_ms"].as_u64().unwrap() > 0,
                "closing after clearing selection must retain observed transport coverage");
            assert!(initial["legs"][0]["ingress_report"]["loss_percent"]["max"].as_f64().unwrap() > 0.0,
                "a received RTP sequence hole must be observed on its own leg");
            assert!(stats["legs"][0]["ingress_report"]["loss_percent"].is_null(),
                "late packet recovery is not a measured zero-loss interval");
            assert_eq!(stats["legs"][0]["ingress_report"]["jitter_ms"]["max"].as_f64().unwrap(),
                expected_ingress.lock().unwrap()[id].1,
                "inbound RTP-clock jitter must be converted using the actual negotiated codec clock");
            let report = &stats["reports"][0];
            if id == "enabled-a" {
                assert_eq!(report["jitter_ms"]["avg"], 2.0);
                assert_eq!(report["loss_percent"]["avg"], 12.5);
                assert!(report["rtt_ms"]["avg"].as_f64().unwrap() > 0.0);
            } else {
                assert!(report["jitter_ms"].is_null());
                assert!(report["loss_percent"].is_null());
                assert!(report["rtt_ms"].is_null());
            }
        }
    }

    #[tokio::test]
    async fn switching_pair_preserves_detached_hold_playback_and_peers() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut peers = Vec::new();
        let mut remotes = Vec::new();
        for name in ["a", "b", "c"] {
            let peer = LegInner::new(name, &LegConfig::rtp_pcmu(), None).unwrap();
            let remote = LegInner::new(format!("remote-{name}"), &LegConfig::rtp_pcmu(), None).unwrap();
            let offer = peer.create_offer().await.unwrap();
            let answer = remote.answer(&offer).await.unwrap();
            peer.apply_remote_sdp(&answer, rustrtc::SdpType::Answer).await.unwrap();
            peer.accept();
            remote.accept();
            peers.push(peer);
            remotes.push(remote);
        }
        let mut bridge = MediaBridge::new("switch");
        bridge.select_pair(peers[0].clone(), peers[1].clone()).await.unwrap();
        bridge.bridge().await.unwrap();
        bridge.unbridge().await.unwrap();
        let interrupted = Arc::new(AtomicBool::new(false));
        let flag = interrupted.clone();
        peers[0].play(Box::new(crate::audio_source::ToneAudioSource::new(
            440, Duration::from_secs(1), 8000,
        ).unwrap()), true, Some(Arc::new(move |_| { flag.store(true, Ordering::SeqCst); }))).await.unwrap();
        bridge.clear_selection().await.unwrap();
        assert!(bridge.leg(LegSide::A).is_none() && bridge.leg(LegSide::B).is_none());
        assert!(!bridge.detached_for_playback());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!interrupted.load(Ordering::SeqCst), "Clearing selection interrupted caller playback");
        assert!(remotes[0].pc().received_rtp_packets() > 0, "Caller playback needs no selected pair");
        bridge.select_pair(peers[1].clone(), peers[2].clone()).await.unwrap();
        bridge.bridge().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!interrupted.load(Ordering::SeqCst), "B-C selection interrupted A hold music");
        assert!(remotes[0].pc().received_rtp_packets() > 0, "A must receive hold audio while B-C is bridged");
        bridge.select_pair(peers[0].clone(), peers[2].clone()).await.unwrap();
        bridge.bridge().await.unwrap();
        assert!(peers[1].pc().local_description().is_some());
        bridge.select_pair(peers[0].clone(), peers[1].clone()).await.unwrap();
        bridge.bridge().await.unwrap();
        assert!(bridge.is_bridged(), "B must be reusable after leaving the bridge");
        for peer in peers.into_iter().chain(remotes) { peer.stop(); }
    }

    #[tokio::test]
    async fn set_legs_and_close() {
        let mut mb = MediaBridge::new("s1");
        let a = LegInner::new("a", &LegConfig::rtp_pcmu(), None).unwrap();
        let b = LegInner::new("b", &LegConfig::rtp_pcmu(), None).unwrap();
        mb.replace_leg(LegSide::A, a).await;
        mb.replace_leg(LegSide::B, b).await;
        assert!(mb.leg(LegSide::A).is_some());
        assert!(mb.leg(LegSide::B).is_some());
        mb.close();
    }

    #[tokio::test]
    async fn dtmf_bus_forwards_ingress_and_ignores_egress() {
        use rustrtc::peer_connection::RtpObserver;
        use rustrtc::rtp::{RtpHeader, RtpPacket};

        let mut mb = MediaBridge::new("s4");
        let leg = LegInner::new("a", &LegConfig::rtp_pcmu(), None).unwrap();
        leg.ingress_tap().set_dtmf_payload_types(vec![101]);
        mb.replace_leg(LegSide::A, leg.clone()).await;
        let mut rx = mb.dtmf_bus();
        let addr: std::net::SocketAddr = "127.0.0.1:5000".parse().unwrap();

        let egress = RtpPacket::new(RtpHeader::new(101, 1, 100, 1234), vec![1, 0x80, 0, 160]);
        leg.ingress_tap().on_egress(&egress, addr);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "egress DTMF must not be published to the session bus"
        );

        let ingress = RtpPacket::new(RtpHeader::new(101, 2, 200, 1234), vec![2, 0x80, 0, 160]);
        leg.ingress_tap().on_ingress(&ingress, addr);
        let (side, event) = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("ingress DTMF bus timeout")
            .expect("ingress DTMF bus closed");
        assert_eq!(side.as_str(), "a");
        assert_eq!(event.digit, '2');
        assert_eq!(event.direction, PacketDirection::Ingress);

        mb.close();
    }

    #[tokio::test]
    async fn replace_leg_rebridges_active_route() {
        let mut mb = MediaBridge::new("s5");
        let a = LegInner::new("a", &LegConfig::rtp_pcmu(), None).unwrap();
        let b = LegInner::new("b", &LegConfig::rtp_pcmu(), None).unwrap();
        mb.replace_leg(LegSide::A, a).await;
        mb.replace_leg(LegSide::B, b).await;
        mb.close();
    }

    #[tokio::test]
    async fn rtp_legs_negotiate_and_bridge_fastpath() {
        let logs = RouteLogs::default();
        let captured = logs.0.clone();
        let _subscriber = tracing::subscriber::set_default(logs);


        // Two RTP legs negotiate UAC/UAS-style SDP with each other (no DTLS),
        // then the bridge activates the same-codec fast-path relay.
        let mut mb = MediaBridge::new("s6");
        let a = LegInner::new("a", &LegConfig::rtp_pcmu(), None).unwrap();
        let b = LegInner::new("b", &LegConfig::rtp_pcmu(), None).unwrap();

        let a_offer = a.create_offer().await.expect("a offer");
        let b_answer = b
            .answer(&a_offer)
            .await
            .expect("b answers a");
        a.apply_remote_sdp(&b_answer, rustrtc::SdpType::Answer)
            .await
            .expect("a applies answer");

        assert!(a.negotiated().is_some(), "leg A should be negotiated");
        assert!(b.negotiated().is_some(), "leg B should be negotiated");

        mb.replace_leg(LegSide::A, a).await;
        mb.replace_leg(LegSide::B, b).await;
        mb.accept(LegSide::A).await;
        mb.accept(LegSide::B).await;

        assert!(mb.is_bridged(), "route should be active after both answer");

        // Same codec (PCMU) → fast-path relay on both legs.
        for side in [LegSide::A, LegSide::B] {
            let leg = mb.leg(side).expect("leg");
            assert!(
                leg.egress_is_relay(),
                "leg {side:?} should use fast-path relay"
            );
        }

        // Re-bridging the same codec pair is a no-op (idempotent).
        let _ = mb.bridge().await;
        assert!(mb.is_bridged());
        let routes = captured.lock();
        assert_eq!(routes.len(), 1, "one compact route event per actual selection, not per sample");
        assert_eq!(routes[0]["session_id"], "s6");
        assert_eq!(routes[0]["leg_a"], "a");
        assert_eq!(routes[0]["leg_b"], "b");
        assert_eq!(routes[0]["a_codec"], "PCMU");
        assert_eq!(routes[0]["b_codec"], "PCMU");
        assert_eq!(routes[0]["mode"], "direct_rtp_forwarding");
        assert_eq!(routes[0]["phase"], "selected");
        assert!(routes[0].values().all(|value| !value.contains('\n')));
        drop(routes);
        mb.close();
    }

    #[tokio::test]
    async fn webrtc_legs_negotiate_and_bridge_fastpath() {

        // Two WebRTC (DTLS-SRTP) legs negotiate UAC/UAS-style SDP with each
        // other. Same codec (opus) → fast-path relay on both legs.
        let cfg = LegConfig {
            volume_stats: Default::default(),
            quality_stats: Default::default(),
            call_id: None,
            root_session_id: None,
            relay_ready_timeout: None,
            ice_servers: Vec::new(),
            relay_only: false,
            enable_ice_lite: false,
            transport: TransportMode::WebRtc,
            codecs: vec![CodecInfo {
                payload_type: 111,
                codec: audio_codec::CodecType::Opus,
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
            ingress_stall_warn_secs: 0,
        };
        let mut mb = MediaBridge::new("s7");
        let a = LegInner::new("a", &cfg, None).unwrap();
        let b = LegInner::new("b", &cfg, None).unwrap();

        let a_offer = a.create_offer().await.expect("a offer");
        let b_answer = b
            .answer(&a_offer)
            .await
            .expect("b answers a (webrtc)");
        a.apply_remote_sdp(&b_answer, rustrtc::SdpType::Answer)
            .await
            .expect("a applies webrtc answer");

        assert!(a.negotiated().is_some());
        assert!(b.negotiated().is_some());

        mb.replace_leg(LegSide::A, a).await;
        mb.replace_leg(LegSide::B, b).await;
        mb.accept(LegSide::A).await;
        mb.accept(LegSide::B).await;

        assert!(mb.is_bridged(), "route should be active after both answer");
        for side in [LegSide::A, LegSide::B] {
            assert!(
                mb.leg(side).expect("leg").egress_is_relay(),
                "WebRTC leg {side:?} should use fast-path relay"
            );
        }
        mb.close();
    }

    /// WebRTC legs with matching audio+video codecs relay on the fast path
    /// (audio + video rewritten at transport level, RTCP PLI/NACK relayed).
    /// In the unit-test environment the DTLS transports never come up, so the
    /// RTCP-forwarding tasks must degrade gracefully (no panic, no spin) while
    /// the RTP relay rules are still installed and both legs report fast-path.
    #[tokio::test]
    async fn webrtc_video_legs_bridge_fastpath_with_rtcp_relay() {

        let cfg = LegConfig {
            volume_stats: Default::default(),
            quality_stats: Default::default(),
            call_id: None,
            root_session_id: None,
            relay_ready_timeout: None,
            ice_servers: Vec::new(),
            relay_only: false,
            enable_ice_lite: false,
            transport: TransportMode::WebRtc,
            codecs: vec![CodecInfo {
                payload_type: 111,
                codec: audio_codec::CodecType::Opus,
                clock_rate: 48000,
                channels: 2,
                fmtp: None,
            }],
            video_codecs: crate::negotiate::tests::test_video_codecs(),
            rtp_port_range: None,
            external_ips: Vec::new(),
            bind_ips: Vec::new(),
            prefer_ipv6: false,
            cname: Some("webrtc-video".to_string()),
            comfort_noise: true,
            comfort_noise_level_db: -35.0,
            enable_latching: true,
            probation_max_packets: None,
            inband_dtmf: Default::default(),
            ingress_stall_warn_secs: 0,
        };
        let mut mb = MediaBridge::new("s-video-rtcp");
        let a = LegInner::new("a", &cfg, None).unwrap();
        let b = LegInner::new("b", &cfg, None).unwrap();

        let a_offer = a.create_offer().await.expect("a offer");
        let b_answer = b
            .answer(&a_offer)
            .await
            .expect("b answers a (webrtc video)");
        a.apply_remote_sdp(&b_answer, rustrtc::SdpType::Answer)
            .await
            .expect("a applies webrtc video answer");

        mb.replace_leg(LegSide::A, a).await;
        mb.replace_leg(LegSide::B, b).await;
        mb.accept(LegSide::A).await;
        mb.accept(LegSide::B).await;

        assert!(mb.is_bridged(), "route should be active after both answer");
        for side in [LegSide::A, LegSide::B] {
            let leg = mb.leg(side).expect("leg");
            assert!(
                leg.egress_is_relay(),
                "WebRTC leg {side:?} should use fast-path relay"
            );
        }

        // Give the RTCP-forwarding tasks a moment: with no DTLS transport in
        // the unit-test env they must time out quietly (never panic/spin).
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        mb.close();
    }

    #[tokio::test]
    async fn webrtc_rtp_cross_transport_bridge_transcodes() {
        let logs = RouteLogs::default();
        let captured = logs.0.clone();
        let _subscriber = tracing::subscriber::set_default(logs);


        // Cross-transport proxy scenario: leg A (WebRTC/opus) negotiates with
        // a WebRTC peer, leg B (RTP/PCMU) negotiates with an RTP peer, then the
        // bridge connects them. Different codecs → transcode (non-relay) route.
        let webrtc_cfg = LegConfig {
            volume_stats: Default::default(),
            quality_stats: Default::default(),
            call_id: None,
            root_session_id: None,
            relay_ready_timeout: None,
            ice_servers: Vec::new(),
            relay_only: false,
            enable_ice_lite: false,
            transport: TransportMode::WebRtc,
            codecs: vec![CodecInfo {
                payload_type: 111,
                codec: audio_codec::CodecType::Opus,
                clock_rate: 48000,
                channels: 2,
                fmtp: None,
            }],
            video_codecs: Vec::new(),
            rtp_port_range: None,
            external_ips: Vec::new(),
            bind_ips: Vec::new(),
            prefer_ipv6: false,
            cname: Some("x-transport".to_string()),
            comfort_noise: true,
            comfort_noise_level_db: -35.0,
            enable_latching: true,
            probation_max_packets: None,
            inband_dtmf: Default::default(),
            ingress_stall_warn_secs: 0,
        };

        let a = LegInner::new("a", &webrtc_cfg, None).unwrap();
        let a2 = LegInner::new("a2", &webrtc_cfg, None).unwrap();
        let a_offer = a.create_offer().await.expect("a offer");
        let a2_answer = a2
            .answer(&a_offer)
            .await
            .expect("a2 answers a");
        a.apply_remote_sdp(&a2_answer, rustrtc::SdpType::Answer)
            .await
            .expect("a applies answer");

        let mut b_cfg = LegConfig::rtp_pcmu();
        b_cfg.call_id = Some("s8-source".into());
        b_cfg.volume_stats.enabled = true;
        let b = LegInner::new("b", &b_cfg, None).unwrap();
        let b2 = LegInner::new("b2", &LegConfig::rtp_pcmu(), None).unwrap();
        let b_offer = b.create_offer().await.expect("b offer");
        let b2_answer = b2
            .answer(&b_offer)
            .await
            .expect("b2 answers b");
        b.apply_remote_sdp(&b2_answer, rustrtc::SdpType::Answer)
            .await
            .expect("b applies answer");

        assert!(a.negotiated().is_some());
        assert!(b.negotiated().is_some());

        let mut mb = MediaBridge::new("s8");
        mb.replace_leg(LegSide::A, a).await;
        mb.replace_leg(LegSide::B, b).await;
        mb.accept(LegSide::A).await;
        mb.accept(LegSide::B).await;

        assert!(mb.is_bridged(), "cross-transport route should be active");
        // Different codecs (opus vs PCMU) → transcode path, not fast-path relay.
        assert!(
            !mb.leg(LegSide::A).unwrap().egress_is_relay(),
            "leg A should use transcode (not relay)"
        );
        assert!(
            !mb.leg(LegSide::B).unwrap().egress_is_relay(),
            "leg B should use transcode (not relay)"
        );
        let routes = captured.lock();
        assert_eq!(routes.len(), 1, "one compact route event per actual selection, not per sample");
        assert_eq!(routes[0]["session_id"], "s8");
        assert_eq!(routes[0]["leg_a"], "a");
        assert_eq!(routes[0]["leg_b"], "b");
        assert_eq!(routes[0]["a_codec"], "Opus");
        assert_eq!(routes[0]["b_codec"], "PCMU");
        assert_eq!(routes[0]["mode"], "transcode");
        assert_eq!(routes[0]["phase"], "selected");
        assert!(routes[0].values().all(|value| !value.contains('\n')));
        drop(routes);

        b2.accept();
        b2.play(
            Box::new(crate::audio_source::ToneAudioSource::new(440, Duration::from_secs(1), 8000).unwrap()),
            true,
            None,
        ).await.unwrap();
        let outbound = get_audio_recv_track(a2.pc()).expect("WebRTC peer audio track");
        let mut decoder = audio_codec::create_decoder(audio_codec::CodecType::Opus);
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Ok(rustrtc::media::frame::MediaSample::Audio(frame)) = outbound.recv().await {
                if decoder.decode(&frame.data).iter().any(|sample| sample.unsigned_abs() > 2000) {
                    return;
                }
            }
            panic!("transcoded peer stopped before tone");
        }).await.expect("tone crossed the existing transcode path");
        mb.leg(LegSide::A).unwrap().finalize_volume().await.unwrap();
        let entries = captured.lock();
        let result = entries.iter().find(|entry| entry.get("message").is_some_and(|value|
            value == "PCM ingress volume window")).expect("source leg ingress volume was published");
        assert_eq!(result["session_id"], "s8-source");
        assert_eq!(result["leg_id"], "b");
        let volume: serde_json::Value = serde_json::from_str(&result["volume"]).unwrap();
        assert_eq!(volume["direction"], "ingress");
        assert_eq!(volume["measurement"], "pbx_pcm_post_decode");
        assert!(volume["rms"].as_f64().unwrap() > 1000.0);
        drop(entries);
        mb.close();
    }

    /// WebRTC Opus ↔ plain-RTP Opus uses the same-codec fast-path rewrite relay
    /// (with `strip_extensions` toward the RTP leg, see `strip_extensions_toward`).
    ///
    /// Dual Opus PeerConnections need a larger stack than the default test thread.
    #[test]
    fn webrtc_rtp_opus_cross_transport_uses_fast_path() {
        let handle = std::thread::Builder::new()
            .name("opus-xport-test".into())
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");
                rt.block_on(async {

                    let webrtc_cfg = LegConfig {
                        volume_stats: Default::default(),
                        quality_stats: Default::default(),
                        call_id: None,
                        root_session_id: None,
                        relay_ready_timeout: None,
                        ice_servers: Vec::new(),
                        relay_only: false,
                        enable_ice_lite: false,
                        transport: TransportMode::WebRtc,
                        codecs: vec![CodecInfo {
                            payload_type: 111,
                            codec: audio_codec::CodecType::Opus,
                            clock_rate: 48000,
                            channels: 2,
                            fmtp: None,
                        }],
                        video_codecs: Vec::new(),
                        rtp_port_range: None,
                        external_ips: Vec::new(),
                        bind_ips: Vec::new(),
                        prefer_ipv6: false,
                        cname: Some("x-opus-webrtc".to_string()),
                        comfort_noise: true,
                        comfort_noise_level_db: -35.0,
                        enable_latching: true,
                        probation_max_packets: None,
                        inband_dtmf: Default::default(),
            ingress_stall_warn_secs: 0,
                    };
                    let rtp_opus_cfg = LegConfig {
                        volume_stats: Default::default(),
                        quality_stats: Default::default(),
                        call_id: None,
                        root_session_id: None,
                        relay_ready_timeout: None,
                        ice_servers: Vec::new(),
                        relay_only: false,
                        enable_ice_lite: false,
                        transport: TransportMode::Rtp,
                        codecs: vec![CodecInfo {
                            payload_type: 111,
                            codec: audio_codec::CodecType::Opus,
                            clock_rate: 48000,
                            channels: 2,
                            fmtp: None,
                        }],
                        video_codecs: Vec::new(),
                        rtp_port_range: None,
                        external_ips: Vec::new(),
                        bind_ips: Vec::new(),
                        prefer_ipv6: false,
                        cname: Some("x-opus-rtp".to_string()),
                        comfort_noise: true,
                        comfort_noise_level_db: -35.0,
                        enable_latching: true,
                        probation_max_packets: None,
                        inband_dtmf: Default::default(),
            ingress_stall_warn_secs: 0,
                    };

                    let a = LegInner::new("a", &webrtc_cfg, None).unwrap();
                    let a2 = LegInner::new("a2", &webrtc_cfg, None).unwrap();
                    let a_offer = a.create_offer().await.expect("a offer");
                    let a2_answer = a2
                        .answer(&a_offer)
                        .await
                        .expect("a2 answers a");
                    a.apply_remote_sdp(&a2_answer, rustrtc::SdpType::Answer)
                        .await
                        .expect("a applies answer");
                    drop(a2);

                    let b = LegInner::new("b", &rtp_opus_cfg, None).unwrap();
                    let b2 = LegInner::new("b2", &rtp_opus_cfg, None).unwrap();
                    let b_offer = b.create_offer().await.expect("b offer");
                    let b2_answer = b2
                        .answer(&b_offer)
                        .await
                        .expect("b2 answers b");
                    b.apply_remote_sdp(&b2_answer, rustrtc::SdpType::Answer)
                        .await
                        .expect("b applies answer");
                    drop(b2);

                    let mut mb = MediaBridge::new("s-opus-xport");
                    mb.replace_leg(LegSide::A, a).await;
                    mb.replace_leg(LegSide::B, b).await;
                    mb.accept(LegSide::A).await;
                    mb.accept(LegSide::B).await;

                    assert!(mb.is_bridged());
                    assert!(
                        mb.leg(LegSide::A).unwrap().egress_is_relay(),
                        "WebRTC↔RTP Opus should use RewriteRelay"
                    );
                    assert!(
                        mb.leg(LegSide::B).unwrap().egress_is_relay(),
                        "leg B should use RewriteRelay"
                    );
                    mb.close();
                });
            })
            .expect("spawn");
        handle.join().expect("join");
    }

    /// A same-codec WebRTC↔RTP PCMU bridge uses the fast-path relay and must
    /// not wait for the WebRTC DTLS/SRTP transport before call setup can continue
    /// (the deferred-arming path arms the rewrite bridge in the background).
    /// Opus cross-transport also uses this fast path (see
    /// `webrtc_rtp_opus_cross_transport_uses_fast_path`).
    #[tokio::test]
    async fn fastpath_relay_does_not_block_on_unready_webrtc_transport() {

        let webrtc_cfg = LegConfig {
            volume_stats: crate::volume_stats::VolumeStatsConfig { enabled: true },
            quality_stats: crate::quality_stats::QualityStatsConfig {
                sample_interval_ms: 500, window_ms: 2000, log_interval_ms: 2000, ..Default::default()
            },
            call_id: None,
            root_session_id: None,
            relay_ready_timeout: None,
            ice_servers: Vec::new(),
            relay_only: false,
            enable_ice_lite: false,
            transport: TransportMode::WebRtc,
            codecs: vec![CodecInfo {
                payload_type: 0,
                codec: audio_codec::CodecType::PCMU,
                clock_rate: 8000,
                channels: 1,
                fmtp: None,
            }],
            video_codecs: Vec::new(),
            rtp_port_range: None,
            external_ips: Vec::new(),
            bind_ips: Vec::new(),
            prefer_ipv6: false,
            cname: Some("unready-webrtc".to_string()),
            comfort_noise: true,
            comfort_noise_level_db: -35.0,
            enable_latching: true,
            probation_max_packets: None,
            inband_dtmf: Default::default(),
            ingress_stall_warn_secs: 0,
        };
        let rtp_pcmu_cfg = LegConfig {
            volume_stats: crate::volume_stats::VolumeStatsConfig { enabled: true },
            quality_stats: crate::quality_stats::QualityStatsConfig {
                sample_interval_ms: 500, window_ms: 2000, log_interval_ms: 2000, ..Default::default()
            },
            call_id: None,
            root_session_id: None,
            relay_ready_timeout: None,
            ice_servers: Vec::new(),
            relay_only: false,
            enable_ice_lite: false,
            transport: TransportMode::Rtp,
            codecs: vec![CodecInfo {
                payload_type: 0,
                codec: audio_codec::CodecType::PCMU,
                clock_rate: 8000,
                channels: 1,
                fmtp: None,
            }],
            video_codecs: Vec::new(),
            rtp_port_range: None,
            external_ips: Vec::new(),
            bind_ips: Vec::new(),
            prefer_ipv6: false,
            cname: Some("rtp-pcmu".to_string()),
            comfort_noise: true,
            comfort_noise_level_db: -35.0,
            enable_latching: true,
            probation_max_packets: None,
            inband_dtmf: Default::default(),
            ingress_stall_warn_secs: 0,
        };

        // Leg A: WebRTC answerer whose remote (10.0.0.1) never connects, so its
        // SRTP transport stays unready even though the profile is negotiated.
        let webrtc_offer = "v=0\r\n\
            o=- 1 1 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            c=IN IP4 127.0.0.1\r\n\
            t=0 0\r\n\
            m=audio 5000 UDP/TLS/RTP/SAVPF 0\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtcp-mux\r\n\
            a=fingerprint:sha-256 F3:04:99:7A:51:6A:C4:D7:30:46:B5:69:82:2A:38:D3:37:D9:66:5B:B6:2F:AD:D3:77:DA:F5:09:2C:9E:DF:8B\r\n\
            a=setup:actpass\r\n\
            a=ice-ufrag:uv50\r\n\
            a=ice-pwd:ib8b\r\n\
            a=candidate:1 1 udp 2130706431 10.0.0.1 5000 typ host\r\n";
        let a = LegInner::new("a", &webrtc_cfg, None).unwrap();
        a.answer(webrtc_offer)
            .await
            .expect("a answers webrtc offer");
        assert!(
            a.negotiated().is_some(),
            "leg A profile should be negotiated"
        );

        // Leg B: RTP/PCMU — negotiated, transport ready.
        let b2 = LegInner::new("b2", &rtp_pcmu_cfg, None).unwrap();
        let b_offer = b2.create_offer().await.expect("b2 offer");
        let b = LegInner::new("b", &rtp_pcmu_cfg, None).unwrap();
        let b_answer = b.answer(&b_offer)
            .await
            .expect("b answers rtp offer");
        b2.apply_remote_sdp(&b_answer, rustrtc::SdpType::Answer).await.expect("RTP peer applies answer");
        assert!(
            b.negotiated().is_some(),
            "leg B profile should be negotiated"
        );

        let mut mb = MediaBridge::new_with_quality_stats("s-no-deadlock",
            crate::quality_stats::QualityStatsConfig {
                sample_interval_ms: 500, window_ms: 2000, ..Default::default()
            });
        mb.replace_leg(LegSide::A, a).await;
        mb.replace_leg(LegSide::B, b).await;

        // Same codec on both legs → fast-path relay, with arming deferred to a
        // background task so accept never blocks on the unready WebRTC peer.
        let mut initial_health = mb.health_rx();
        let start = std::time::Instant::now();
        mb.accept(LegSide::A).await;
        mb.accept(LegSide::B).await;
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "accept must not block on the unready WebRTC transport (took {elapsed:?})"
        );
        assert!(mb.is_bridged(), "route should be active after both answer");
        for side in [LegSide::A, LegSide::B] {
            assert!(
                mb.leg(side).unwrap().egress_is_relay(),
                "leg {side:?} should select the fast-path relay (armed in background)"
            );
        }

        // The WebRTC peer never connects → the deferred arming fails and the
        // bridge must surface it so the session can fall back to transcoding.
        let fallback = mb.relay_arm_failed_rx();
        let fired = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let mut rx = fallback;
            loop {
                if *rx.borrow_and_update() {
                    break;
                }
                if rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
        assert!(
            fired.is_ok(),
            "relay arming failure must be signaled for fallback to transcode"
        );

        if initial_health.borrow().is_none() {
            tokio::time::timeout(Duration::from_secs(6), initial_health.changed()).await
                .expect("first health sample must arrive").expect("bridge stays alive");
        }
        let first_health = initial_health.borrow_and_update().clone().unwrap();
        for leg in &first_health.legs {
            assert_eq!(leg.egress_mode, crate::media_health::MediaEgressMode::DirectRtpForwarding);
            assert!(leg.volume_egress.is_none(), "direct forwarding must not force PCM decode");
            let peer = mb.leg_for_id(&leg.leg_id.clone().into()).unwrap();
            assert!(serde_json::to_value(peer.quality_report(leg.side)).unwrap()["pcmEgress"].is_null(),
                "a pure direct relay must not invent a historical PCM measurement");
        }

        // Fallback must switch the session to transcode (relay un-selected).
        mb.force_transcode().await.expect("force transcode");
        for side in [LegSide::A, LegSide::B] {
            assert!(
                !mb.leg(side).unwrap().egress_is_relay(),
                "leg {side:?} should be on transcode after relay-arm fallback"
            );
        }

        b2.accept();
        b2.play(Box::new(crate::audio_source::ToneAudioSource::new(
            440, Duration::from_secs(1), 8000,
        ).unwrap()), true, None).await.expect("RTP peer sends real PCM audio");

        let mut health = mb.health_rx();
        health.borrow_and_update();
        tokio::time::timeout(Duration::from_secs(6), health.changed()).await
            .expect("next 5s health sample must arrive").expect("bridge stays alive");
        assert!(!health.borrow_and_update().as_ref().unwrap().relay_mode,
            "same negotiated codecs do not make forced PCM transcoding a direct relay");
        let sample = health.borrow_and_update().clone().unwrap();
        for observed in &sample.legs {
            assert!(matches!(observed.leg_id.as_str(), "a" | "b"));
            assert_eq!(observed.egress_mode, crate::media_health::MediaEgressMode::PcmPacing);
            if observed.leg_id == "b" {
                assert!(observed.volume_egress.is_none(), "unconnected WebRTC peer supplied no PCM");
                continue;
            }
            let volume = observed.volume_egress.as_ref().expect("decoded real RTP peer PCM must be projected");
            assert!(volume.sample_count > 0);
            assert_eq!(volume.window_ms, 2000);
            assert!(volume.window_start_micros < volume.window_end_micros);
            assert!(volume.observed_ms <= volume.window_ms);
            assert!(volume.window_end_micros - volume.window_start_micros <= volume.window_ms * 1000 + 1000);
        }

        // Duplicate relay-arm-failure notifications (e.g. from two monitors
        // subscribed to the same latch) must NOT re-run the unbridge/bridge
        // cycle: force_transcode is idempotent while the forced route is
        // active.
        let was_bridged = mb.is_bridged();
        mb.force_transcode().await.expect("repeat force transcode");
        assert_eq!(
            mb.is_bridged(),
            was_bridged,
            "repeat force_transcode must keep the route active and unchanged"
        );
        for side in [LegSide::A, LegSide::B] {
            assert!(
                !mb.leg(side).unwrap().egress_is_relay(),
                "leg {side:?} must stay on transcode after repeat force"
            );
        }
        mb.close();
    }

    /// End-to-end audio decode: a leg's ingress RTP reaches PCM via
    /// [`Leg::pcm_stream`] (the primitive live transcription / realtime
    /// bridges use). Two RTP legs negotiate + bridge; leg A plays a
    /// sine tone; the stream on leg B must emit non-silence PCM.
    #[tokio::test]
    async fn leg_pcm_stream_decodes_bridged_audio() {

        let mut mb = MediaBridge::new("pcm-stream");
        let a = LegInner::new("a", &LegConfig::rtp_pcmu(), None).unwrap();
        let b = LegInner::new("b", &LegConfig::rtp_pcmu(), None).unwrap();

        let a_offer = a.create_offer().await.expect("a offer");
        let b_answer = b
            .answer(&a_offer)
            .await
            .expect("b answers a");
        a.apply_remote_sdp(&b_answer, rustrtc::SdpType::Answer)
            .await
            .expect("a applies answer");

        mb.replace_leg(LegSide::A, a).await;
        mb.replace_leg(LegSide::B, b).await;
        mb.accept(LegSide::A).await;
        mb.accept(LegSide::B).await;
        assert!(mb.is_bridged(), "route should be active after both answer");

        // Subscribe to leg B's PCM before playing, so we catch frames early.
        let leg_b = mb.leg(LegSide::B).expect("leg B");
        let mut stream = leg_b
            .pcm_stream(tokio_util::sync::CancellationToken::new())
            .expect("leg B PCM stream");

        // Play a 440 Hz tone on leg A (egress → RTP → B ingress).
        mb.unbridge().await.expect("unbridge before tone");
        let handle = mb
            .play_tone_side_only(LegSide::A, "440,200", Duration::ZERO, false)
            .await
            .expect("play tone on A");

        // Drain leg B PCM until we see a non-silence frame.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut saw_audio = false;
        while tokio::time::Instant::now() < deadline {
            if let Some(frame) =
                tokio::time::timeout(std::time::Duration::from_millis(500), stream.recv())
                    .await
                    .ok()
                    .flatten()
            {
                assert_eq!(frame.frame.sample_rate, 8000, "PCMU leg decodes at 8 kHz");
                if !frame.silence && frame.frame.samples.iter().any(|&s| s != 0) {
                    saw_audio = true;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            saw_audio,
            "leg B PCM stream must decode the tone played on A"
        );
        let result = tokio::time::timeout(Duration::from_secs(1), handle.done)
            .await
            .expect("tone playback must finish")
            .expect("tone playback result");
        assert!(!result.interrupted, "tone must finish at its natural EOF");
        mb.close();
    }

    fn vcap(name: &str, pt: u8, fmtp: Option<&str>) -> NegotiatedVideoCodec {
        NegotiatedVideoCodec {
            name: name.to_string(),
            payload_type: pt,
            clock_rate: 90000,
            fmtp: fmtp.map(str::to_string),
            rtcp_fbs: vec![],
            rtx_payload_type: None,
        }
    }

    /// The fast-path relay must install a rewrite rule for EVERY negotiated
    /// video payload type, not just the first common codec. A browser may send
    /// video on any negotiated H264 profile; an unmatched
    /// PT falls to the audio catch-all, is stamped with the AUDIO SSRC, and is
    /// dropped by the peer — the one-way video failure.
    #[test]
    fn video_relay_rules_cover_all_negotiated_video_pts() {
        // Real browser negotiation (mirrors the H264 subset of a Chrome offer
        // → bridge answer) with several profiles at preserved PTs (96..=124).
        let a = vec![
            vcap(
                "H264",
                96,
                Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"),
            ),
            vcap(
                "H264",
                104,
                Some("level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42001f"),
            ),
            vcap(
                "H264",
                108,
                Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"),
            ),
            vcap(
                "H264",
                114,
                Some("level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42e01f"),
            ),
            vcap(
                "H264",
                116,
                Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4d001f"),
            ),
            vcap(
                "H264",
                39,
                Some("level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=4d001f"),
            ),
            vcap(
                "H264",
                118,
                Some("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64001f"),
            ),
        ];
        let b = a.clone();

        let (a_to_b, b_to_a) = video_relay_rules(
            &a, &b, 0xA0A0A0A0, // a_video_ssrc
            0xB0B0B0B0, // b_video_ssrc
            None, None, [None, None],
        );

        let a_to_b_by_pt: std::collections::HashMap<u8, RtpRewriteRule> = a_to_b
            .iter()
            .map(|r| (r.match_payload_type.unwrap(), r.clone()))
            .collect();
        let b_to_a_by_pt: std::collections::HashMap<u8, RtpRewriteRule> = b_to_a
            .iter()
            .map(|r| (r.match_payload_type.unwrap(), r.clone()))
            .collect();

        // Every video PT on leg A must have a relay rule, stamped with leg B's
        // video sender SSRC; mirror for B→A.
        for va in &a {
            let rule = a_to_b_by_pt
                .get(&va.payload_type)
                .unwrap_or_else(|| panic!("no A→B relay rule for video PT {}", va.payload_type));
            assert_eq!(
                rule.out_ssrc,
                0xB0B0B0B0,
                "A→B must use B's video SSRC"
            );
            assert_eq!(
                rule.out_payload_type,
                Some(va.payload_type),
                "PT preserved across legs"
            );
        }
        for vb in &b {
            let rule = b_to_a_by_pt
                .get(&vb.payload_type)
                .unwrap_or_else(|| panic!("no B→A relay rule for video PT {}", vb.payload_type));
            assert_eq!(
                rule.out_ssrc,
                0xA0A0A0A0,
                "B→A must use A's video SSRC"
            );
            assert_eq!(
                rule.out_payload_type,
                Some(vb.payload_type),
                "PT preserved across legs"
            );
        }
    }

    #[test]
    fn video_relay_rules_support_vp8_payload_rewrite() {
        let a = vec![vcap("VP8", 96, None)];
        let b = vec![vcap("vp8", 110, None)];

        let (a_to_b, b_to_a) =
            video_relay_rules(&a, &b, 0xA0A0A0A0, 0xB0B0B0B0, None, None, [None, None]);

        assert_eq!(a_to_b.len(), 1);
        assert_eq!(a_to_b[0].match_payload_type, Some(96));
        assert_eq!(a_to_b[0].out_payload_type, Some(110));
        assert_eq!(a_to_b[0].out_ssrc, 0xB0B0B0B0);
        assert_eq!(b_to_a.len(), 1);
        assert_eq!(b_to_a[0].match_payload_type, Some(110));
        assert_eq!(b_to_a[0].out_payload_type, Some(96));
        assert_eq!(b_to_a[0].out_ssrc, 0xA0A0A0A0);
    }

    #[test]
    fn video_relay_rules_prefer_rtx_for_an_identical_format() {
        let fmtp = "profile-level-id=42e01f;packetization-mode=1";
        let mut source = vcap("H264", 96, Some(fmtp));
        source.rtx_payload_type = Some(97);
        let mut other_level = vcap("H264", 110, Some("profile-level-id=42e015;packetization-mode=1"));
        other_level.rtx_payload_type = Some(111);
        let mut same_format = vcap("H264", 112, Some(fmtp));
        same_format.rtx_payload_type = Some(113);
        let a = [source];
        let b = [vcap("H264", 96, Some(fmtp)), other_level, same_format];
        let a_rtx = VideoRelayRtx {
            source_ssrcs: Some((10, 11)),
            sender: None,
        };
        let b_rtx = VideoRelayRtx {
            source_ssrcs: None,
            sender: Some((22, Arc::new(AtomicU16::new(500)))),
        };
        let rtx = [Some(&a_rtx), Some(&b_rtx)];
        let (a_to_b, _) = video_relay_rules(&a, &b, 1, 2, None, None, rtx);
        assert_eq!(a_to_b[0].out_payload_type, Some(112));
        let repair = a_to_b[0].rtx.as_ref().expect("equivalent codec supports RTX");
        assert_eq!(repair.source_payload_type, 97);
        assert_eq!(repair.source_ssrcs, Some((10, 11)));
        assert_eq!(repair.destination.rtx_payload_type, 113);
        assert_eq!(repair.destination.rtx_ssrc, 22);

        let (a_to_b, _) = video_relay_rules(&a, &b[..2], 1, 2, None, None, rtx);
        assert_eq!(a_to_b[0].out_payload_type, Some(96));
        assert!(a_to_b[0].rtx.is_none());

        // Reordered equivalent fmtp parameters on the peer must still select
        // the matching RTX-capable format rather than falling back to the
        // non-RTX entry.
        let mut reordered = vcap(
            "H264",
            114,
            Some("packetization-mode=1; profile-level-id=42E01F"),
        );
        reordered.rtx_payload_type = Some(115);
        let b_reordered = [vcap("H264", 110, Some("profile-level-id=42e015;packetization-mode=1")), reordered];
        let (a_to_b, _) = video_relay_rules(&a, &b_reordered, 1, 2, None, None, rtx);
        assert_eq!(a_to_b[0].out_payload_type, Some(114));
        assert_eq!(a_to_b[0].rtx.as_ref().unwrap().destination.rtx_payload_type, 115);
    }

    #[test]
    fn video_relay_rules_map_reused_rtp_pt_to_bundled_pt() {
        let rtp_video = vec![vcap("H264", 96, Some("profile-level-id=42801F"))];
        let webrtc_video = vec![
            vcap("H264", 96, Some("profile-level-id=42801F;packetization-mode=1")),
            vcap("H264", 97, Some("profile-level-id=42001f;packetization-mode=0")),
            vcap("H264", 98, Some("profile-level-id=42e01f;packetization-mode=0")),
        ];

        let (rtp_to_webrtc, webrtc_to_rtp) =
            video_relay_rules(&rtp_video, &webrtc_video, 1, 2, None, None, [None, None]);

        assert_eq!(rtp_to_webrtc.len(), 1);
        assert_eq!(rtp_to_webrtc[0].match_payload_type, Some(96));
        assert_eq!(rtp_to_webrtc[0].out_payload_type, Some(97));
        assert_eq!(webrtc_to_rtp.len(), 1);
        assert_eq!(webrtc_to_rtp[0].match_payload_type, Some(97));
        assert_eq!(webrtc_to_rtp[0].out_payload_type, Some(96));
    }

    #[test]
    fn audio_relay_rules_preserve_cn_and_same_pt_dtmf_when_voice_pts_differ() {
        let rules = audio_relay_rules(0xBEEF, (111, 96), &[], &None);
        // Catch-all must NEVER overwrite payload types (protects PT 13 CN and
        // same-PT DTMF 101 from being rewritten into Opus PT 96).
        let catch_all = rules
            .iter()
            .find(|r| r.match_payload_type.is_none())
            .expect("catch-all rule");
        assert_eq!(catch_all.out_ssrc, 0xBEEF);
        assert_eq!(catch_all.out_payload_type, None);

        // Voice PT rewrite is scoped strictly to the source voice PT (111 -> 96).
        let voice = rules
            .iter()
            .find(|r| r.match_payload_type == Some(111))
            .expect("exact voice PT rule");
        assert_eq!(voice.out_payload_type, Some(96));
        assert_eq!(rules.len(), 2);
    }

    #[test]
    fn dtmf_relay_maps_remaps_unmatched_and_multi_pt_webrtc_dtmf() {
        let mk_dtmf = |pt: u8, clock_rate: u32| crate::negotiate::NegotiatedCodec {
            codec: audio_codec::CodecType::TelephoneEvent,
            payload_type: pt,
            clock_rate,
            channels: 1,
            fmtp: None,
        };
        let webrtc_src = NegotiatedLegProfile {
            dtmf: Some(mk_dtmf(110, 48000)),
            dtmf_pts: vec![110, 126],
            ..Default::default()
        };
        let sip_dst = NegotiatedLegProfile {
            dtmf: Some(mk_dtmf(101, 8000)),
            dtmf_pts: vec![101],
            ..Default::default()
        };
        assert_eq!(
            dtmf_relay_maps(&webrtc_src, &sip_dst, 111),
            vec![(110, 101), (126, 101)]
        );

        // Shared PT (126) on both WebRTC legs stays untouched; only 110 -> 101 remaps.
        let webrtc_dst = NegotiatedLegProfile {
            dtmf: Some(mk_dtmf(101, 48000)),
            dtmf_pts: vec![101, 126],
            ..Default::default()
        };
        assert_eq!(
            dtmf_relay_maps(&webrtc_src, &webrtc_dst, 111),
            vec![(110, 101)]
        );
    }
}
