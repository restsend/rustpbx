//! RTP transport end-to-end tests (TestMediaHarness).
//! Validates the core media capabilities across all transport modes
//! (RTP / SRTP / WebRTC host-only) and both relay modes:
//!
//! - fast-path: `MediaBridge::bridge()` → `EgressSource::RewriteRelay`
//!   (transport-level zero-copy relay, same codec)
//! - transcoding: `MediaBridge::bridge()` → `EgressSource::TranscodePeer`
//!   (different codec, decode → auto-resample → re-encode)
//!
//! Topology (B2BUA):
//!
//! ```text
//! test_a ←SDP→ leg_a      leg_b ←SDP→ test_b
//!                   ↕ bridge
//! ```
//!
//! test_a sends audio → leg_a receives → bridge forwards → leg_b → test_b
//! receives. For transcoding the payload type changes to the target codec.

use std::time::Duration;

use audio_codec::CodecType;
use rustpbx_media::TransportMode;
use rustpbx_media::egress::EgressSource;
use rustpbx_media::leg::{LegConfig, LegInner};
use rustpbx_media::media_bridge::{LegSide, MediaBridge};
use rustpbx_media::negotiate::{CodecInfo, MediaNegotiator};
use rustrtc::config::BufferDropStrategy;
use rustrtc::media::MediaStreamTrack;
use rustrtc::media::frame::{AudioFrame, MediaSample};
use rustrtc::media::track::sample_track;
use rustrtc::peer_connection::RtpObserver;
use rustrtc::{PeerConnection, RtcConfiguration, SdpType, SessionDescription};

/// A standalone peer that faces one leg of the MediaBridge. Sends audio via a
/// track source; receives via its receiver track.
struct TestPeer {
    pc: PeerConnection,
    tx: rustrtc::media::track::SampleStreamSource,
    codec: CodecInfo,
    video_tx: Option<rustrtc::media::track::SampleStreamSource>,
    video_seq: std::sync::atomic::AtomicU16,
}

impl TestPeer {
    fn new(transport: TransportMode, codec: CodecInfo) -> Self {
        let cfg = rtc_config(transport, &codec);
        let pc = PeerConnection::new(cfg);
        let (tx, track, _) = sample_track(rustrtc::media::MediaKind::Audio, 500);
        pc.add_track(track, codec.to_params()).unwrap();
        Self {
            pc,
            tx,
            codec,
            video_tx: None,
            video_seq: std::sync::atomic::AtomicU16::new(0),
        }
    }

    /// Build a peer with an explicit media capability list (e.g. to also offer
    /// telephone-event so a DTMF payload type can be negotiated).
    fn with_caps(
        transport: TransportMode,
        codec: CodecInfo,
        caps: rustrtc::config::MediaCapabilities,
    ) -> Self {
        let mut cfg = rtc_config(transport, &codec);
        cfg.media_capabilities = Some(caps);
        let pc = PeerConnection::new(cfg);
        let (tx, track, _) = sample_track(rustrtc::media::MediaKind::Audio, 500);
        pc.add_track(track, codec.to_params()).unwrap();
        Self {
            pc,
            tx,
            codec,
            video_tx: None,
            video_seq: std::sync::atomic::AtomicU16::new(0),
        }
    }

    /// Add a video sender track (so the peer can relay video end-to-end). The
    /// PC is rebuilt with video capabilities so the offer carries a video m-line.
    fn with_video(mut self, caps: &[rustrtc::config::VideoCapability]) -> Self {
        let mut cfg = rtc_config(TransportMode::of(self.pc.config()), &self.codec);
        cfg.media_capabilities.as_mut().unwrap().video = caps.to_vec();
        self.pc.close();
        self.pc = PeerConnection::new(cfg);
        let (tx, track, _) = sample_track(rustrtc::media::MediaKind::Audio, 500);
        self.pc.add_track(track, self.codec.to_params()).unwrap();
        self.tx = tx;
        if let Some(first) = caps.first() {
            let (vtx, vtrack, _) = sample_track(rustrtc::media::MediaKind::Video, 100);
            let vparams = rustrtc::RtpCodecParameters {
                payload_type: first.payload_type,
                name: first.codec_name.clone(),
                clock_rate: first.clock_rate,
                channels: 0,
            };
            self.pc.add_track(vtrack, vparams).unwrap();
            self.video_tx = Some(vtx);
        }
        self
    }

    /// Push an audio frame (already encoded in `codec`) to the remote peer.
    fn send_audio(&self, payload: Vec<u8>, ts: u32) {
        self.tx
            .send(MediaSample::Audio(AudioFrame {
                data: bytes::Bytes::from(payload),
                payload_type: Some(self.codec.payload_type),
                rtp_timestamp: ts,
                clock_rate: self.codec.clock_rate,
                ..Default::default()
            }))
            .unwrap();
    }

    /// Receive one audio frame from the remote peer (via the bridge).
    async fn recv_audio(&self, timeout_ms: u64) -> Option<AudioFrame> {
        let track = self
            .pc
            .get_transceivers()
            .into_iter()
            .find(|t| t.kind() == rustrtc::MediaKind::Audio)?
            .receiver()?
            .track();
        tokio::time::timeout(Duration::from_millis(timeout_ms), track.recv())
            .await
            .ok()?
            .ok()
            .and_then(|s| match s {
                MediaSample::Audio(f) => Some(f),
                _ => None,
            })
    }

    /// Push a raw H264 access-unit frame to the remote peer (via the bridge).
    fn send_video(&self, payload: Vec<u8>, ts: u32) {
        if let Some(vtx) = &self.video_tx {
            let seq = self.video_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            vtx.send(MediaSample::Video(rustrtc::media::frame::VideoFrame {
                data: bytes::Bytes::from(payload),
                payload_type: None,
                rtp_timestamp: ts,
                width: 640,
                height: 480,
                format: rustrtc::media::frame::VideoPixelFormat::I420,
                rotation_deg: 0,
                is_last_packet: true,
                header_extension: None,
                csrcs: Vec::new(),
                sequence_number: Some(seq),
                source_addr: None,
                raw_packet: None,
            }))
            .unwrap();
        }
    }

    /// Receive one video frame from the remote peer (via the bridge).
    async fn recv_video(&self, timeout_ms: u64) -> Option<rustrtc::media::frame::VideoFrame> {
        let track = self
            .pc
            .get_transceivers()
            .into_iter()
            .find(|t| t.kind() == rustrtc::MediaKind::Video)?
            .receiver()?
            .track();
        tokio::time::timeout(Duration::from_millis(timeout_ms), track.recv())
            .await
            .ok()?
            .ok()
            .and_then(|s| match s {
                MediaSample::Video(f) => Some(f),
                _ => None,
            })
    }
}

/// Observer that records inbound RTP packets (post-SRTP-unprotect) — used to
/// assert RFC 2833 telephone-event packets arrive from a leg's `send_dtmf`.
#[derive(Default)]
struct DtmfCapture {
    /// (payload_type, digit_code, end_flag, ssrc) of each telephone-event.
    events: std::sync::Mutex<Vec<(u8, u8, bool, u32)>>,
}

impl RtpObserver for DtmfCapture {
    fn on_ingress(&self, packet: &rustrtc::rtp::RtpPacket, _src: std::net::SocketAddr) {
        let payload = packet.payload.as_ref();
        if payload.len() == 4 && matches!(payload[0], 0..=15) {
            let end = payload[1] & 0x80 != 0;
            self.events.lock().unwrap().push((
                packet.header.payload_type,
                payload[0],
                end,
                packet.header.ssrc,
            ));
        }
    }

    fn on_egress(&self, packet: &rustrtc::rtp::RtpPacket, _dst: std::net::SocketAddr) {
        let payload = packet.payload.as_ref();
        if payload.len() == 4 && matches!(payload[0], 0..=15) {
            let end = payload[1] & 0x80 != 0;
            self.events.lock().unwrap().push((
                packet.header.payload_type,
                payload[0],
                end,
                packet.header.ssrc,
            ));
        }
    }
}

impl Drop for TestPeer {
    fn drop(&mut self) {
        // Best-effort close, guarded against runtime-shutdown panics so a test
        // failure doesn't cascade into a double-panic → SIGABRT.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if tokio::runtime::Handle::try_current().is_ok() {
                self.pc.close();
            }
        }));
    }
}

/// B2BUA test harness: two legs in a MediaBridge, each faced by a TestPeer.
struct TestMediaHarness {
    mb: MediaBridge,
    recording: rustpbx_media::media_recorder::RecordingSession,
    test_a: TestPeer,
    test_b: TestPeer,
    /// Whether send_and_receive / send_b_to_a_receive may periodically re-run
    /// `bridge()` to re-arm the relay (needed for WebRTC stability under
    /// parallel load). MUST stay false in lifecycle tests: the self-healing
    /// re-bridge masks exactly the "forgot to resume after play/hold" bug
    /// class those tests exist to catch.
    auto_rebridge: bool,
}

/// Build an RtcConfiguration restricted to a single audio codec so both sides
/// negotiate exactly that codec (rustrtc's default capabilities otherwise
/// include Opus + PCMU, causing an unpredictable first-choice codec).
fn rtc_config(transport: TransportMode, codec: &CodecInfo) -> RtcConfiguration {
    let mut media_caps = rustrtc::config::MediaCapabilities::default();
    if let Some(audio_cap) = codec.to_audio_capability() {
        media_caps.audio = vec![audio_cap];
    }
    RtcConfiguration {
        bind_ips: vec!["127.0.0.1".parse().unwrap()],
        // host-only ICE: no STUN/TURN → fast localhost gathering
        ice_servers: vec![],
        enable_latching: true,
        buffer_drop_strategy: BufferDropStrategy::DropOldest,
        rtp_buffer_capacity: 500,
        media_capabilities: Some(media_caps),
        runtime_handle: Some(tokio::runtime::Handle::current()),
        ..transport.rtc_configuration(false)
    }
}

/// SDP exchange between a TestPeer (UAC offerer) and a Leg (UAS answerer).
/// Uses the leg's own SDP methods so its `negotiated()` profile is populated.
/// Follows rustrtc's gathering pattern: prime → wait → re-create → set local.
async fn negotiate(test_peer: &TestPeer, leg: &LegInner) {
    // ── Offer side (TestPeer) ──
    let _ = test_peer.pc.create_offer().await.unwrap();
    test_peer.pc.wait_for_gathering_complete().await;
    let offer = test_peer.pc.create_offer().await.unwrap();
    test_peer.pc.set_local_description(offer.clone()).unwrap();
    let mut offer_sdp = offer.to_sdp_string();
    // RTP and SRTP test peers stand for SIP phones without BUNDLE: they
    // ignore the group (RFC 8843), so the leg gives each m-line a transport.
    if TransportMode::of(test_peer.pc.config()) != TransportMode::WebRtc {
        offer_sdp = offer_sdp
            .split("\r\n")
            .filter(|line| !line.starts_with("a=group:BUNDLE"))
            .collect::<Vec<_>>()
            .join("\r\n");
    }

    // ── Answer side (Leg) — leg.answer() does its own gathering ──
    let answer_sdp = leg.answer(&offer_sdp).await.unwrap();
    let answer = SessionDescription::parse(SdpType::Answer, &answer_sdp).unwrap();
    test_peer.pc.set_remote_description(answer).await.unwrap();

    // RTP / SRTP use a direct transport (no ICE) → wait for the RTP transport
    // to be ready. WebRTC needs ICE+DTLS → wait for Connected.
    let transport = TransportMode::of(test_peer.pc.config());
    match transport {
        TransportMode::WebRtc => {
            match tokio::time::timeout(Duration::from_secs(10), test_peer.pc.wait_for_connected())
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => panic!("test peer failed to connect: {e}"),
                Err(_) => panic!(
                    "test peer connection timed out (codec {:?})",
                    test_peer.codec
                ),
            }
        }
        _ => {
            tokio::time::timeout(
                Duration::from_secs(10),
                test_peer
                    .pc
                    .wait_for_rtp_transport_ready(Duration::from_secs(10)),
            )
            .await
            .expect("transport ready timeout")
            .expect("transport ready error");
        }
    }
}

impl TestMediaHarness {
    async fn create(
        transport_a: TransportMode,
        codec_a: CodecType,
        transport_b: TransportMode,
        codec_b: CodecType,
    ) -> Self {
        Self::create_inner(transport_a, codec_a, transport_b, codec_b, None).await
    }

    async fn create_with_recorder(
        transport_a: TransportMode,
        codec_a: CodecType,
        transport_b: TransportMode,
        codec_b: CodecType,
        recorder: Box<dyn rustpbx_media::media_recorder::MediaRecorder>,
    ) -> Self {
        Self::create_inner(transport_a, codec_a, transport_b, codec_b, Some(recorder)).await
    }

    async fn create_inner(
        transport_a: TransportMode,
        codec_a: CodecType,
        transport_b: TransportMode,
        codec_b: CodecType,
        recorder: Option<Box<dyn rustpbx_media::media_recorder::MediaRecorder>>,
    ) -> Self {
        let codec_a = MediaNegotiator::codec_info_for_type(codec_a);
        let codec_b = MediaNegotiator::codec_info_for_type(codec_b);
        let mut mb = MediaBridge::new("rtp-test");
        let mut recording = rustpbx_media::media_recorder::RecordingSession::default();
        let recorder_sender = if recorder.is_some() {
            Some(recording.setup_recorder_task().unwrap())
        } else {
            None
        };

        let leg_a = LegInner::from_rtc_config(
            "a",
            rtc_config(transport_a.clone(), &codec_a),
            vec![codec_a.clone()],
            true,
            -35.0,
            None,
            recorder_sender,
        )
        .unwrap();
        let leg_b = LegInner::from_rtc_config(
            "b",
            rtc_config(transport_b.clone(), &codec_b),
            vec![codec_b.clone()],
            true,
            -35.0,
            None,
            None,
        )
        .unwrap();

        // test_a ↔ leg_a, test_b ↔ leg_b
        let test_a = TestPeer::new(transport_a.clone(), codec_a.clone());
        let test_b = TestPeer::new(transport_b.clone(), codec_b.clone());
        negotiate(&test_a, &leg_a).await;
        negotiate(&test_b, &leg_b).await;

        // Ensure both legs' RTP transports (and their SRTP sessions) are ready
        // before bridging — otherwise the rewrite bridge drops packets while
        // DTLS/SRTP setup is still in flight (flaky under parallel load).
        for leg in [&leg_a, &leg_b] {
            let _ = leg
                .pc()
                .wait_for_rtp_transport_ready(Duration::from_secs(10))
                .await;
            // WebRTC: also wait for the full DTLS handshake (SRTP keys ready).
            if TransportMode::of(leg.pc().config()) == TransportMode::WebRtc {
                let _ =
                    tokio::time::timeout(Duration::from_secs(10), leg.pc().wait_for_connected())
                        .await;
            }
        }

        mb.replace_leg(LegSide::A, leg_a.clone()).await;
        mb.replace_leg(LegSide::B, leg_b.clone()).await;
        if let Some(recorder) = recorder {
            recording.set_recorder(recorder, None).await.unwrap();
        }

        Self {
            mb,
            recording,
            test_a,
            test_b,
            auto_rebridge: true,
        }
    }

    /// Explicitly tear down the bridge (stops legs + PCs) before the test ends.
    fn close(&mut self) {
        self.mb.close();
        self.recording = Default::default();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if tokio::runtime::Handle::try_current().is_ok() {
                self.test_a.pc.close();
                self.test_b.pc.close();
            }
        }));
    }

    /// Bridge + accept both legs → activates fast-path or transcoding.
    async fn bridge_and_accept(&mut self) {
        self.mb.accept(LegSide::A).await;
        self.mb.accept(LegSide::B).await;
        assert!(
            self.mb.is_bridged(),
            "route must be active after both accept"
        );
    }

    /// Assert both legs are (or are not) on the zero-copy fast-path relay.
    fn assert_relay(&self, expected: bool) {
        for side in [LegSide::A, LegSide::B] {
            let leg = self.mb.leg(side).expect("leg");
            assert_eq!(
                leg.egress_is_relay(),
                expected,
                "leg {side:?} relay mode mismatch (expected relay={expected})"
            );
        }
    }

    /// Continuously send real codec frames from test_a and poll test_b for a
    /// non-empty frame until the timeout. WebRTC loopback SRTP/DTLS can take a
    /// moment to stabilize under load, so frames are fed for the whole window.
    async fn send_and_receive(
        &mut self,
        send_codec: CodecType,
        recv_timeout_ms: u64,
    ) -> Option<AudioFrame> {
        let frames = encode_codec_frames(send_codec, 20);
        assert!(
            !frames.is_empty(),
            "must have encoded frames for {send_codec:?}"
        );
        let rate = send_codec.samplerate();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(recv_timeout_ms);
        let mut idx = 0usize;
        let mut ts = 0u32;
        let mut last_rebridge = tokio::time::Instant::now();

        loop {
            // Feed a few frames each ~30ms for the whole window.
            for _ in 0..2 {
                self.test_a
                    .send_audio(frames[idx % frames.len()].clone(), ts);
                ts = ts.wrapping_add(rate / 50);
                idx += 1;
            }
            if let Some(frame) = self.test_b.recv_audio(25).await {
                if !frame.data.is_empty() {
                    return Some(frame);
                }
            }
            // Under parallel load the WebRTC relay may take a moment to fully
            // establish; re-run bridge() periodically to re-arm it.
            if self.auto_rebridge
                && tokio::time::Instant::now() - last_rebridge >= Duration::from_secs(2)
            {
                let _ = self.mb.bridge().await;
                last_rebridge = tokio::time::Instant::now();
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Mirror of [`Self::send_and_receive`] for the B→A direction: test_b
    /// (baresip / agent) sends encoded frames → relayed through the bridge
    /// → test_a (caller) receives.
    async fn send_b_to_a_receive(
        &mut self,
        send_codec: CodecType,
        recv_timeout_ms: u64,
    ) -> Option<AudioFrame> {
        let frames = encode_codec_frames(send_codec, 20);
        assert!(
            !frames.is_empty(),
            "must have encoded frames for {send_codec:?}"
        );
        let rate = send_codec.samplerate();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(recv_timeout_ms);
        let mut ts = 0u32;
        let mut last_rebridge = tokio::time::Instant::now();

        loop {
            for _ in 0..2 {
                self.test_b.send_audio(frames[0].clone(), ts);
                ts = ts.wrapping_add(rate / 50);
            }
            if let Some(frame) = self.test_a.recv_audio(25).await {
                if !frame.data.is_empty() {
                    return Some(frame);
                }
            }
            if self.auto_rebridge
                && tokio::time::Instant::now() - last_rebridge >= Duration::from_secs(2)
            {
                let _ = self.mb.bridge().await;
                last_rebridge = tokio::time::Instant::now();
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

// ── Real audio fixtures (from fixtures/sample.wav) ───────────────────────

/// Load `fixtures/sample.wav` (16 kHz mono s16) into PCM i16 samples.
/// Embedded at compile time so the path is relative to this source file.
const SAMPLE_WAV: &[u8] = include_bytes!("../../../fixtures/sample.wav");

fn load_sample_pcm() -> Vec<i16> {
    let bytes = SAMPLE_WAV;
    // RIFF/WAVE header: data chunk starts after 44 bytes for this file.
    let pcm: Vec<i16> = bytes[44..]
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();
    pcm
}

/// Resample mono PCM from 16 kHz to `codec`'s sample rate, then encode into
/// `frame_ms`-sized frames of the given codec. Returns a list of encoded
/// payloads (one per ptime frame).
fn encode_codec_frames(codec: CodecType, frame_ms: u64) -> Vec<Vec<u8>> {
    let pcm = load_sample_pcm();
    let src_rate = 16000u32;
    let dst_rate = codec.samplerate();
    // Resample 16k → codec rate (audio_codec::resample is a free fn).
    let resampled = audio_codec::resample(&pcm, src_rate, dst_rate);
    let samples_per_frame = (dst_rate as u64 * frame_ms / 1000) as usize;

    let mut encoder = audio_codec::create_encoder(codec);
    resampled
        .chunks(samples_per_frame)
        .map(|chunk| {
            let mut frame = vec![0i16; samples_per_frame];
            frame[..chunk.len()].copy_from_slice(chunk);
            encoder.encode(&frame)
        })
        .filter(|f| !f.is_empty())
        .collect()
}

// ── C1: Fast-path (same codec, RewriteRelay) ─────────────────────────────

#[tokio::test]
async fn fast_path_rtp_pcmu_rtp_pcmu() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMU,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(true);
    let frame = h
        .send_and_receive(CodecType::PCMU, 5000)
        .await
        .expect("B must receive audio");
    assert_eq!(frame.payload_type, Some(0), "same codec → PT 0");
    assert!(!frame.data.is_empty());
    h.close();
    // Let background tasks (ICE/DTLS/sender loops) drain before the test
    // runtime drops — sync close() cannot await task completion.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

#[tokio::test]
async fn fast_path_rtp_g722_rtp_g722() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::G722,
        TransportMode::Rtp,
        CodecType::G722,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(true);
    let frame = h
        .send_and_receive(CodecType::G722, 5000)
        .await
        .expect("B must receive audio");
    assert!(!frame.data.is_empty());
    h.close();
    // Let background tasks (ICE/DTLS/sender loops) drain before the test
    // runtime drops — sync close() cannot await task completion.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

#[tokio::test]
async fn fast_path_srtp_pcmu_srtp_pcmu() {
    let mut h = TestMediaHarness::create(
        TransportMode::Srtp,
        CodecType::PCMU,
        TransportMode::Srtp,
        CodecType::PCMU,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(true);
    let frame = h
        .send_and_receive(CodecType::PCMU, 5000)
        .await
        .expect("B must receive audio over SDES-SRTP");
    assert_eq!(frame.payload_type, Some(0));
    assert!(!frame.data.is_empty());
    h.close();
    // Let background tasks (ICE/DTLS/sender loops) drain before the test
    // runtime drops — sync close() cannot await task completion.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

#[tokio::test]
async fn fast_path_webrtc_pcmu_webrtc_pcmu() {
    let mut h = TestMediaHarness::create(
        TransportMode::WebRtc,
        CodecType::PCMU,
        TransportMode::WebRtc,
        CodecType::PCMU,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(true);
    let frame = h
        .send_and_receive(CodecType::PCMU, 8000)
        .await
        .expect("B must receive audio over DTLS-SRTP");
    assert_eq!(frame.payload_type, Some(0));
    assert!(!frame.data.is_empty());
    h.close();
    // Let background tasks (ICE/DTLS/sender loops) drain before the test
    // runtime drops — sync close() cannot await task completion.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

#[tokio::test]
async fn fast_path_cross_transport_rtp_to_webrtc() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::WebRtc,
        CodecType::PCMU,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(true);
    let frame = h
        .send_and_receive(CodecType::PCMU, 8000)
        .await
        .expect("B must receive audio across RTP→WebRTC");
    assert_eq!(frame.payload_type, Some(0));
    assert!(!frame.data.is_empty());
    h.close();
    // Let background tasks (ICE/DTLS/sender loops) drain before the test
    // runtime drops — sync close() cannot await task completion.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

/// Local playback frames sent to a WebRTC leg must carry the SDES-MID
/// header extension (rustrtc's sender stamps it on every outbound RTP packet).
/// Without MID, Chrome cannot attribute even local playback to the audio track.
#[tokio::test]
async fn local_playback_to_webrtc_carries_mid() {
    let mut h = TestMediaHarness::create(
        TransportMode::WebRtc,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMU,
    )
    .await;
    h.bridge_and_accept().await;
    let playback_ssrc = playback_ssrc(&h, LegSide::A);
    let relay_ssrc = relay_ssrc(&h, LegSide::A);
    assert_eq!(playback_ssrc, relay_ssrc);

    h.mb.leg(LegSide::A)
        .unwrap()
        .play(Box::new(TestBeep::new(8000)), true, None)
        .await
        .expect("play beep on WebRTC leg");
    let control_track = h
        .test_a
        .pc
        .get_transceivers()
        .into_iter()
        .find(|t| t.kind() == rustrtc::MediaKind::Audio)
        .and_then(|t| t.receiver())
        .map(|r| r.track())
        .expect("test_a audio receiver track");
    let frame = tokio::time::timeout(Duration::from_secs(2), control_track.recv())
        .await
        .expect("playback frame timeout")
        .expect("playback frame");
    let MediaSample::Audio(frame) = frame else {
        panic!("expected audio");
    };
    let raw = frame.raw_packet.as_ref().expect("raw packet");
    assert_eq!(
        raw.header.ssrc, playback_ssrc,
        "local playback must stay on the sender SSRC"
    );
    assert_eq!(raw.header.ssrc, relay_ssrc);
    assert!(
        raw.header.extension.is_some(),
        "local playback to WebRTC must carry the MID header extension for browser attribution"
    );

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// IVR (paced sender) then fast-path relay on a WebRTC leg must keep one
/// outbound SSRC timeline: sequence continues and timestamps do not jump
/// backwards / by a random offset.
#[tokio::test]
async fn webrtc_ivr_then_relay_keeps_outbound_timeline() {
    let mut h = TestMediaHarness::create(
        TransportMode::WebRtc,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMU,
    )
    .await;
    let a_playback = playback_ssrc(&h, LegSide::A);
    // Accept A only so IVR can play before the bridge arms rewrite.
    h.mb.accept(LegSide::A).await;

    h.mb.leg(LegSide::A)
        .unwrap()
        .play(Box::new(TestBeep::new(8000)), true, None)
        .await
        .expect("IVR play");

    let control_track = h
        .test_a
        .pc
        .get_transceivers()
        .into_iter()
        .find(|t| t.kind() == rustrtc::MediaKind::Audio)
        .and_then(|t| t.receiver())
        .map(|r| r.track())
        .expect("test_a audio track");

    let mut last_seq: Option<u16> = None;
    let mut last_ts: Option<u32> = None;
    for _ in 0..5 {
        let frame = tokio::time::timeout(Duration::from_secs(2), control_track.recv())
            .await
            .expect("IVR frame timeout")
            .expect("IVR frame");
        let MediaSample::Audio(frame) = frame else {
            panic!("expected audio");
        };
        let raw = frame.raw_packet.as_ref().expect("raw");
        assert_eq!(raw.header.ssrc, a_playback);
        if let (Some(seq), Some(ts)) = (last_seq, last_ts) {
            assert_eq!(
                raw.header.sequence_number,
                seq.wrapping_add(1),
                "IVR sequence must be contiguous"
            );
            assert_eq!(
                raw.header.timestamp,
                ts.wrapping_add(160),
                "IVR timestamp must advance one PCMU ptime"
            );
        }
        last_seq = Some(raw.header.sequence_number);
        last_ts = Some(raw.header.timestamp);
    }

    // Accept B + bridge → RewriteRelay on both legs.
    h.mb.accept(LegSide::B).await;
    assert!(h.mb.is_bridged(), "bridge must activate after both accept");
    tokio::time::sleep(Duration::from_millis(150)).await;
    h.assert_relay(true);

    // Inject from RTP peer B; rewrite delivers to WebRTC A on playback SSRC.
    let relay_frame = h
        .send_b_to_a_receive(CodecType::PCMU, 8000)
        .await
        .expect("relay after IVR");
    let raw = relay_frame.raw_packet.as_ref().expect("raw");
    assert_eq!(
        raw.header.ssrc, a_playback,
        "relay to WebRTC must keep the IVR/SDP SSRC"
    );
    let ivr_seq = last_seq.expect("ivr seq");
    let ivr_ts = last_ts.expect("ivr ts");
    let seq_delta = raw.header.sequence_number.wrapping_sub(ivr_seq);
    assert!(
        (1..=500).contains(&seq_delta),
        "relay seq {} must continue after IVR seq {} (delta={})",
        raw.header.sequence_number,
        ivr_seq,
        seq_delta
    );
    let ts_delta = raw.header.timestamp.wrapping_sub(ivr_ts);
    assert!(
        ts_delta > 0 && ts_delta < 8000 * 10,
        "relay ts {} must continue forward from IVR ts {} (delta={})",
        raw.header.timestamp,
        ivr_ts,
        ts_delta
    );

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// WebRTC←RTP Opus fast-path must preserve ~20ms timestamp steps (960 @ 48kHz).
#[tokio::test]
async fn webrtc_opus_fastpath_timestamp_steps_are_ptime() {
    let mut h = TestMediaHarness::create(
        TransportMode::WebRtc,
        CodecType::Opus,
        TransportMode::Rtp,
        CodecType::Opus,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(true);

    let track = h
        .test_a
        .pc
        .get_transceivers()
        .into_iter()
        .find(|t| t.kind() == rustrtc::MediaKind::Audio)
        .and_then(|t| t.receiver())
        .map(|r| r.track())
        .expect("track");

    // Prime the relay with a few frames, then sample consecutive timestamps.
    let _ = h.send_b_to_a_receive(CodecType::Opus, 5000).await;
    let frames = encode_codec_frames(CodecType::Opus, 20);
    let mut send_ts = 10_000u32;
    let mut stamps = Vec::new();
    for _ in 0..8 {
        h.test_b.send_audio(frames[0].clone(), send_ts);
        send_ts = send_ts.wrapping_add(960);
        if let Ok(Ok(MediaSample::Audio(frame))) =
            tokio::time::timeout(Duration::from_millis(200), track.recv()).await
        {
            if let Some(raw) = frame.raw_packet.as_ref() {
                stamps.push(raw.header.timestamp);
            }
        }
    }
    assert!(
        stamps.len() >= 3,
        "need several relayed Opus packets, got {stamps:?}"
    );
    // The first received packet may still be pre-bridge CNG/IVR on the same
    // SSRC; after the handoff pin, steps must be exactly one Opus ptime.
    let mut saw_stable = false;
    for w in stamps.windows(2) {
        let delta = w[1].wrapping_sub(w[0]);
        if delta == 960 {
            saw_stable = true;
        } else if saw_stable {
            panic!("Opus timestamp step broke after stabilizing: {delta} from {stamps:?}");
        }
    }
    assert!(
        saw_stable,
        "expected contiguous 960 Opus timestamp steps, got {stamps:?}"
    );

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

fn first_audio_ssrc_from_sdp(sdp: &str) -> Option<u32> {
    let mut in_audio = false;
    for line in sdp.lines() {
        if let Some(rest) = line.strip_prefix("m=") {
            in_audio = rest.starts_with("audio");
            continue;
        }
        if !in_audio {
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=ssrc:") {
            let token = rest.split_whitespace().next()?;
            return token.parse().ok();
        }
    }
    None
}

/// Browser contract (IVR / announcements): Chrome binds the receiver to the
/// `a=ssrc` advertised in the answer. Local playback MUST use that same SSRC.
/// Both local playback and relay use the advertised sender SSRC.
#[tokio::test]
async fn webrtc_local_playback_ssrc_matches_sdp_advertised() {
    let mut h = TestMediaHarness::create(
        TransportMode::WebRtc,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMU,
    )
    .await;
    // Do NOT bridge: IVR plays on a single answered WebRTC leg.
    h.mb.accept(LegSide::A).await;
    h.mb.accept(LegSide::B).await;

    let answer_sdp = h
        .test_a
        .pc
        .remote_description()
        .expect("test_a has remote answer")
        .to_sdp_string();
    let advertised = first_audio_ssrc_from_sdp(&answer_sdp)
        .expect("WebRTC answer must advertise a=ssrc for audio");
    let playback = playback_ssrc(&h, LegSide::A);
    let relay = relay_ssrc(&h, LegSide::A);
    assert_eq!(advertised, playback, "SDP a=ssrc must be the playback SSRC");
    assert_eq!(
        advertised, relay,
        "relay must use the advertised sender SSRC"
    );

    h.mb.leg(LegSide::A)
        .unwrap()
        .play(Box::new(TestBeep::new(8000)), true, None)
        .await
        .expect("play beep on WebRTC leg");

    let control_track = h
        .test_a
        .pc
        .get_transceivers()
        .into_iter()
        .find(|t| t.kind() == rustrtc::MediaKind::Audio)
        .and_then(|t| t.receiver())
        .map(|r| r.track())
        .expect("test_a audio receiver track");
    let frame = tokio::time::timeout(Duration::from_secs(2), control_track.recv())
        .await
        .expect("playback frame timeout")
        .expect("playback frame");
    let MediaSample::Audio(frame) = frame else {
        panic!("expected audio");
    };
    let raw = frame.raw_packet.as_ref().expect("raw packet");

    assert_eq!(
        raw.header.ssrc, advertised,
        "local IVR/playback RTP SSRC must equal SDP a=ssrc (browser contract); \
         got packet ssrc={} playback={} relay={}",
        raw.header.ssrc, playback, relay
    );

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// Fast-path relay into a WebRTC destination must rewrite to the destination's
/// playback/SDP SSRC (same SSRC IVR uses), not a distinct relay SSRC.
#[tokio::test]
async fn webrtc_fastpath_relay_uses_playback_ssrc() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::WebRtc,
        CodecType::PCMU,
    )
    .await;
    let b_playback = playback_ssrc(&h, LegSide::B);
    let b_relay = relay_ssrc(&h, LegSide::B);
    assert_eq!(b_playback, b_relay);
    h.bridge_and_accept().await;
    h.assert_relay(true);

    let a_to_b = h
        .send_and_receive(CodecType::PCMU, 10000)
        .await
        .expect("A→B into WebRTC");
    let raw = a_to_b.raw_packet.as_ref().expect("raw packet");
    assert_eq!(
        raw.header.ssrc, b_playback,
        "relay→WebRTC must use playback/SDP SSRC"
    );
    assert_eq!(raw.header.ssrc, b_relay);
    assert!(
        raw.header.extension.is_some(),
        "WebRTC destination should still receive SDES-MID"
    );

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

#[tokio::test]
async fn fast_path_webrtc_opus_webrtc_opus() {
    let mut h = TestMediaHarness::create(
        TransportMode::WebRtc,
        CodecType::Opus,
        TransportMode::WebRtc,
        CodecType::Opus,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(true);
    let frame = h
        .send_and_receive(CodecType::Opus, 8000)
        .await
        .expect("B must receive Opus audio");
    assert!(!frame.data.is_empty());
    h.close();
    // Let background tasks (ICE/DTLS/sender loops) drain before the test
    // runtime drops — sync close() cannot await task completion.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

#[tokio::test]
async fn fast_path_webrtc_opus_rtp_opus() {
    let mut h = TestMediaHarness::create(
        TransportMode::WebRtc,
        CodecType::Opus,
        TransportMode::Rtp,
        CodecType::Opus,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(true);
    let frame = h
        .send_and_receive(CodecType::Opus, 8000)
        .await
        .expect("B must receive Opus audio across WebRTC→RTP");
    assert!(!frame.data.is_empty());
    h.close();
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

// ── Video fast-path (relay-only) ─────────────────────────────────────────

fn h264_caps(pt: u8) -> Vec<rustrtc::config::VideoCapability> {
    vec![rustrtc::config::VideoCapability {
        payload_type: pt,
        codec_name: "H264".to_string(),
        clock_rate: 90000,
        fmtp: Some("packetization-mode=1;profile-level-id=42e01f".to_string()),
        rtcp_fbs: vec![],
        rtx_payload_type: None,
    }]
}

fn vp8_caps(pt: u8) -> Vec<rustrtc::config::VideoCapability> {
    vec![rustrtc::config::VideoCapability {
        payload_type: pt,
        codec_name: "VP8".to_string(),
        clock_rate: 90000,
        fmtp: None,
        rtcp_fbs: vec![],
        rtx_payload_type: None,
    }]
}

/// B2BUA harness for video: two legs (each with audio PCMU + the given video
/// caps) bridged in a MediaBridge, each faced by a video-capable TestPeer.
struct VideoTestHarness {
    mb: MediaBridge,
    test_a: TestPeer,
    test_b: TestPeer,
}

impl VideoTestHarness {
    /// Assert both legs are on the zero-copy fast-path relay.
    fn assert_relay(&self, expected: bool) {
        for side in [LegSide::A, LegSide::B] {
            let leg = self.mb.leg(side).expect("leg");
            assert_eq!(
                leg.egress_is_relay(),
                expected,
                "leg {side:?} relay mode mismatch (expected relay={expected})"
            );
        }
    }
}

fn media_transports_are_bundled(pc: &PeerConnection) -> bool {
    let transport_for = |kind| {
        pc.get_transceivers()
            .into_iter()
            .find(|transceiver| transceiver.kind() == kind)
            .and_then(|transceiver| transceiver.sender())
            .and_then(|sender| sender.transport())
            .expect("negotiated media transport")
    };
    let audio = transport_for(rustrtc::MediaKind::Audio);
    let video = transport_for(rustrtc::MediaKind::Video);
    std::sync::Arc::ptr_eq(&audio, &video)
}

async fn create_video_harness(
    transport_a: TransportMode,
    transport_b: TransportMode,
    caps_a: Vec<rustrtc::config::VideoCapability>,
    caps_b: Vec<rustrtc::config::VideoCapability>,
) -> VideoTestHarness {
    let codec = MediaNegotiator::codec_info_for_type(CodecType::PCMU);
    let mk_leg = |name: &str,
                  transport: TransportMode,
                  caps: Vec<rustrtc::config::VideoCapability>| {
        let mut cfg = rtc_config(transport, &codec);
        cfg.media_capabilities.as_mut().unwrap().video = caps;
        LegInner::from_rtc_config(name, cfg, vec![codec.clone()], true, -35.0, None, None).unwrap()
    };
    let leg_a = mk_leg("a", transport_a.clone(), caps_a.clone());
    let leg_b = mk_leg("b", transport_b.clone(), caps_b.clone());

    let test_a = TestPeer::new(transport_a.clone(), codec.clone()).with_video(&caps_a);
    let test_b = TestPeer::new(transport_b.clone(), codec.clone()).with_video(&caps_b);
    negotiate(&test_a, &leg_a).await;
    negotiate(&test_b, &leg_b).await;

    // Both legs must have negotiated video (a common codec) for relay to arm.
    assert!(
        !leg_a
            .negotiated()
            .map(|p| p.video.is_empty())
            .unwrap_or(true)
    );
    assert!(
        !leg_b
            .negotiated()
            .map(|p| p.video.is_empty())
            .unwrap_or(true)
    );

    // Ensure both legs' RTP transports (and DTLS for WebRTC) are ready before
    // bridging so the deferred relay arming succeeds promptly.
    for leg in [&leg_a, &leg_b] {
        let _ = leg
            .pc()
            .wait_for_rtp_transport_ready(Duration::from_secs(10))
            .await;
        if TransportMode::of(leg.pc().config()) == TransportMode::WebRtc {
            let _ =
                tokio::time::timeout(Duration::from_secs(10), leg.pc().wait_for_connected()).await;
        }
    }

    let mut mb = MediaBridge::new("video-harness");
    mb.replace_leg(LegSide::A, leg_a.clone()).await;
    mb.replace_leg(LegSide::B, leg_b.clone()).await;
    mb.accept(LegSide::A).await;
    mb.accept(LegSide::B).await;
    assert!(mb.is_bridged(), "route must be active after both accept");

    VideoTestHarness { mb, test_a, test_b }
}

impl VideoTestHarness {
    /// Feed video frames from `sender` until `receiver` gets one, or timeout.
    async fn relay_video(&self, sender: &TestPeer, receiver: &TestPeer) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(8000);
        let mut ts = 1000u32;
        while tokio::time::Instant::now() < deadline {
            sender.send_video(
                vec![
                    0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00, 0x00, 0x00, 0x00,
                ],
                ts,
            );
            ts = ts.wrapping_add(3000);
            if let Some(frame) = receiver.recv_video(100).await {
                return !frame.data.is_empty();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    /// Assert video does NOT cross the bridge within the window (codec mismatch
    /// → relay-only degradation), while audio still does.
    async fn assert_video_not_relayed(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
        let mut ts = 5000u32;
        while tokio::time::Instant::now() < deadline {
            self.test_a
                .send_video(vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88], ts);
            ts = ts.wrapping_add(3000);
            if self.test_b.recv_video(50).await.is_some() {
                panic!("video must NOT cross the bridge when codecs mismatch");
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    /// Feed audio frames from test_a until test_b receives one (verifies the
    /// audio path stays up in the degraded / transcoded mode).
    async fn relay_audio_a_to_b(&mut self, timeout_ms: u64) -> Option<AudioFrame> {
        let frames = encode_codec_frames(CodecType::PCMU, 20);
        assert!(!frames.is_empty(), "must have PCMU frames");
        let rate = CodecType::PCMU.samplerate();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut ts = 0u32;
        loop {
            for _ in 0..2 {
                self.test_a.send_audio(frames[0].clone(), ts);
                ts = ts.wrapping_add(rate / 50);
            }
            if let Some(frame) = self.test_b.recv_audio(25).await {
                if !frame.data.is_empty() {
                    return Some(frame);
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn close(&mut self) {
        self.mb.close();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if tokio::runtime::Handle::try_current().is_ok() {
                self.test_a.pc.close();
                self.test_b.pc.close();
            }
        }));
    }
}

/// H264 video relay over non-BUNDLE RTP: audio and video use separate sockets,
/// so each source leg must install independent audio and video bridges.
#[tokio::test]
async fn fast_path_rtp_h264_rtp_h264_video_relay() {
    let mut h = create_video_harness(
        TransportMode::Rtp,
        TransportMode::Rtp,
        h264_caps(96),
        h264_caps(96),
    )
    .await;
    assert!(
        !media_transports_are_bundled(&h.test_a.pc),
        "RTP source A must exercise separate audio/video transports"
    );
    assert!(
        !media_transports_are_bundled(&h.test_b.pc),
        "RTP source B must exercise separate audio/video transports"
    );
    h.assert_relay(true);
    assert!(
        h.relay_video(&h.test_a, &h.test_b).await,
        "B must receive A's video"
    );
    assert!(
        h.relay_video(&h.test_b, &h.test_a).await,
        "A must receive B's video"
    );
    h.close();
    // Let background tasks (ICE/DTLS/sender loops) drain before the test
    // runtime drops — sync close() cannot await task completion.
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// VP8 is also a pass-through codec: when both RTP legs offered it, the
/// non-BUNDLE video sockets must be bridged exactly like H264.
#[tokio::test]
async fn fast_path_rtp_vp8_rtp_vp8_video_relay() {
    let mut h = create_video_harness(
        TransportMode::Rtp,
        TransportMode::Rtp,
        vp8_caps(96),
        vp8_caps(110),
    )
    .await;
    assert!(!media_transports_are_bundled(&h.test_a.pc));
    assert!(!media_transports_are_bundled(&h.test_b.pc));
    h.assert_relay(true);
    assert!(
        h.relay_video(&h.test_a, &h.test_b).await,
        "B must receive A's VP8 video"
    );
    assert!(
        h.relay_video(&h.test_b, &h.test_a).await,
        "A must receive B's VP8 video"
    );
    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// WebRTC (DTLS-SRTP) video relay: the same payload-type-aware rewrite relay
/// must carry video over SRTP once ICE+DTLS complete, and the deferred relay
/// arming (background task waiting for the SRTP transport) must come up.
#[tokio::test]
async fn fast_path_webrtc_h264_webrtc_h264_video_relay() {
    let mut h = create_video_harness(
        TransportMode::WebRtc,
        TransportMode::WebRtc,
        h264_caps(96),
        h264_caps(96),
    )
    .await;
    assert!(
        media_transports_are_bundled(&h.test_a.pc),
        "WebRTC source must exercise a bundled audio/video transport"
    );
    assert!(
        media_transports_are_bundled(&h.test_b.pc),
        "WebRTC source B must exercise a bundled audio/video transport"
    );
    h.assert_relay(true);
    assert!(
        h.relay_video(&h.test_a, &h.test_b).await,
        "B must receive A's WebRTC video"
    );
    assert!(
        h.relay_video(&h.test_b, &h.test_a).await,
        "A must receive B's WebRTC video"
    );
    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// Cross-transport BUNDLE ↔ non-BUNDLE video relay (browser ↔ SIP phone).
/// Exercises optional video-target dispatch from the bundled WebRTC source,
/// and two independent source bridges in the reverse RTP direction.
#[tokio::test]
async fn fast_path_webrtc_h264_rtp_h264_video_relay() {
    let mut h = create_video_harness(
        TransportMode::WebRtc,
        TransportMode::Rtp,
        h264_caps(96),
        h264_caps(96),
    )
    .await;
    assert!(
        media_transports_are_bundled(&h.test_a.pc),
        "WebRTC source must exercise a bundled audio/video transport"
    );
    assert!(
        !media_transports_are_bundled(&h.test_b.pc),
        "Legacy SIP RTP source must exercise separate audio/video transports"
    );
    h.assert_relay(true);
    assert!(
        h.relay_video(&h.test_a, &h.test_b).await,
        "RTP peer must receive WebRTC peer's video"
    );
    assert!(
        h.relay_video(&h.test_b, &h.test_a).await,
        "WebRTC peer must receive RTP peer's video"
    );
    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// Relay-only degradation: when the legs share no video codec (H264 vs VP8),
/// video must NOT cross the bridge while audio still flows.
#[tokio::test]
async fn video_codec_mismatch_degrades_to_audio_only() {
    let mut h = create_video_harness(
        TransportMode::Rtp,
        TransportMode::Rtp,
        h264_caps(96),
        vp8_caps(98),
    )
    .await;
    h.assert_video_not_relayed().await;
    // Audio must keep flowing on fast-path relay after the video degradation,
    // without forcing software transcoding when audio codecs match.
    h.assert_relay(true);
    let audio = h.relay_audio_a_to_b(3000).await;
    assert!(audio.is_some(), "audio must survive the video degradation");
    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

// ── C2: Transcoding (different codec, TranscodePeer) ─────────────────────

#[tokio::test]
async fn transcode_rtp_pcmu_to_rtp_pcma() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMA,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(false);
    let frame = h
        .send_and_receive(CodecType::PCMU, 8000)
        .await
        .expect("B must receive transcoded audio");
    assert_eq!(frame.payload_type, Some(8), "PCMU→PCMA must emit PT 8");
    assert!(
        !frame.data.is_empty(),
        "transcoded payload must be non-empty"
    );
    h.close();
    // Let background tasks (ICE/DTLS/sender loops) drain before the test
    // runtime drops — sync close() cannot await task completion.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

#[tokio::test]
async fn transcode_rtp_pcmu_to_webrtc_opus() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::WebRtc,
        CodecType::Opus,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(false);
    let frame = h
        .send_and_receive(CodecType::PCMU, 8000)
        .await
        .expect("B must receive PCMU→Opus transcoded audio");
    let pt = frame.payload_type.expect("frame must carry a payload type");
    assert!(
        pt != 0,
        "transcoded audio must NOT be PCMU (PT 0); got PT {pt}"
    );
    assert!(!frame.data.is_empty(), "Opus payload must be non-empty");
    h.close();
    // Let background tasks (ICE/DTLS/sender loops) drain before the test
    // runtime drops — sync close() cannot await task completion.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

#[tokio::test]
async fn transcode_webrtc_opus_to_rtp_pcmu() {
    let mut h = TestMediaHarness::create(
        TransportMode::WebRtc,
        CodecType::Opus,
        TransportMode::Rtp,
        CodecType::PCMU,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(false);
    let frame = h
        .send_and_receive(CodecType::Opus, 8000)
        .await
        .expect("B must receive Opus→PCMU transcoded audio");
    assert_eq!(frame.payload_type, Some(0), "Opus→PCMU must emit PT 0");
    assert!(!frame.data.is_empty());
    h.close();
    // Let background tasks (ICE/DTLS/sender loops) drain before the test
    // runtime drops — sync close() cannot await task completion.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

#[tokio::test]
async fn transcode_rtp_g722_to_webrtc_opus() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::G722,
        TransportMode::WebRtc,
        CodecType::Opus,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(false);
    let frame = h
        .send_and_receive(CodecType::G722, 8000)
        .await
        .expect("B must receive G722→Opus transcoded audio");
    let pt = frame.payload_type.expect("frame must carry a payload type");
    assert_ne!(pt, 9, "G722→Opus must not keep G722 PT 9; got PT {pt}");
    assert!(!frame.data.is_empty());
    h.close();
    // Let background tasks (ICE/DTLS/sender loops) drain before the test
    // runtime drops — sync close() cannot await task completion.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

// ── G729 (RTP and WebRTC) ─────────────────────────────────────────────────

/// G729 fast-path: same codec on both RTP legs → transport-level rewrite relay.
#[tokio::test]
async fn fast_path_rtp_g729_rtp_g729() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::G729,
        TransportMode::Rtp,
        CodecType::G729,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(true);
    let frame = h
        .send_and_receive(CodecType::G729, 8000)
        .await
        .expect("B must receive G729 audio");
    assert_eq!(frame.payload_type, Some(18), "G729 must keep PT 18");
    assert!(!frame.data.is_empty());
    h.close();
}

/// G729 across a WebRTC leg: RTP G729 caller → WebRTC G729 agent must fast-path
/// relay with PT 18 preserved. This pins the contract that negotiation and the
/// media plane agree a WebRTC (DTLS-SRTP) leg can carry G729 — the guarantee
/// behind no longer stripping G729 from generated WebRTC offers.
#[tokio::test]
async fn fast_path_rtp_g729_to_webrtc_g729() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::G729,
        TransportMode::WebRtc,
        CodecType::G729,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(true);
    let frame = h
        .send_and_receive(CodecType::G729, 8000)
        .await
        .expect("WebRTC leg must receive G729 audio");
    assert_eq!(
        frame.payload_type,
        Some(18),
        "G729 must keep PT 18 over the WebRTC leg"
    );
    assert!(!frame.data.is_empty());
    h.close();
}

/// G729 → PCMU transcoding (different codec → TranscodePeer).
#[tokio::test]
async fn transcode_rtp_g729_to_rtp_pcmu() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::G729,
        TransportMode::Rtp,
        CodecType::PCMU,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(false);
    let frame = h
        .send_and_receive(CodecType::G729, 8000)
        .await
        .expect("B must receive G729→PCMU transcoded audio");
    assert_eq!(frame.payload_type, Some(0), "G729→PCMU must emit PT 0");
    assert!(!frame.data.is_empty());
    h.close();
}

/// G729 → Opus transcoding across transport (RTP G729 → WebRTC Opus).
#[tokio::test]
async fn transcode_rtp_g729_to_webrtc_opus() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::G729,
        TransportMode::WebRtc,
        CodecType::Opus,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(false);
    let frame = h
        .send_and_receive(CodecType::G729, 8000)
        .await
        .expect("B must receive G729→Opus transcoded audio");
    let pt = frame.payload_type.expect("frame must carry a payload type");
    assert_ne!(pt, 18, "G729→Opus must not keep G729 PT 18; got PT {pt}");
    assert!(!frame.data.is_empty());
    h.close();
}

/// Same-codec fast-path uses the same sender SSRC as local playback on leg B.
#[tokio::test]
async fn fast_path_rtp_pcmu_uses_sender_ssrc() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMU,
    )
    .await;
    let playback_ssrc =
        h.mb.leg(LegSide::B)
            .unwrap()
            .pc()
            .get_transceivers()
            .into_iter()
            .find(|t| t.kind() == rustrtc::MediaKind::Audio)
            .and_then(|t| t.sender())
            .map(|s| s.ssrc())
            .expect("leg B audio sender");
    h.bridge_and_accept().await;
    h.assert_relay(true);
    let frame = h
        .send_and_receive(CodecType::PCMU, 8000)
        .await
        .expect("B must receive audio");
    let raw = frame
        .raw_packet
        .as_ref()
        .expect("received frame must carry the raw RTP packet");
    assert_eq!(
        raw.header.ssrc, playback_ssrc,
        "playback and relay share the destination sender SSRC"
    );
    assert_eq!(raw.header.payload_type, 0);
    h.close();
}

// ── Full-duplex relay connectivity (all 4 transport-mode combos) ──────────
//
// Each test verifies audio flow in BOTH directions (caller→agent and
// agent→caller) and asserts the SSRC attribution rule:
//   - relay to a WebRTC destination uses the leg's playback/SDP SSRC and MID.
//   - relay to a plain RTP destination also uses the sender SSRC, without MID.

/// RTP ↔ RTP: both legs are plain RTP. Relay SSRC matches the
/// destination's playback SSRC in both directions.
#[tokio::test]
async fn relay_full_duplex_rtp_rtp() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMU,
    )
    .await;
    let a_playback = playback_ssrc(&h, LegSide::A);
    let b_playback = playback_ssrc(&h, LegSide::B);
    h.bridge_and_accept().await;
    h.assert_relay(true);

    // A→B: caller voice → agent
    let a_to_b = h
        .send_and_receive(CodecType::PCMU, 8000)
        .await
        .expect("A→B");
    assert!(!a_to_b.data.is_empty(), "A→B: agent must receive audio");
    let raw_a_b = a_to_b.raw_packet.as_ref().expect("raw packet");
    assert_eq!(raw_a_b.header.payload_type, 0, "A→B: PT must be PCMU");
    assert_eq!(
        raw_a_b.header.ssrc, b_playback,
        "RTP destination: relay must use playback SSRC"
    );
    assert_no_mid(raw_a_b);

    // B→A: agent voice → caller
    let b_to_a = h
        .send_b_to_a_receive(CodecType::PCMU, 8000)
        .await
        .expect("B→A");
    assert!(!b_to_a.data.is_empty(), "B→A: caller must receive audio");
    let raw_b_a = b_to_a.raw_packet.as_ref().expect("raw packet");
    assert_eq!(raw_b_a.header.payload_type, 0, "B→A: PT must be PCMU");
    assert_eq!(
        raw_b_a.header.ssrc, a_playback,
        "RTP destination: relay must use playback SSRC"
    );
    assert_no_mid(raw_b_a);

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// WebRTC ↔ WebRTC: relayed packets use each destination leg's playback/SDP
/// SSRC and carry its SDES-MID.
#[tokio::test]
async fn relay_full_duplex_webrtc_webrtc() {
    let mut h = TestMediaHarness::create(
        TransportMode::WebRtc,
        CodecType::PCMU,
        TransportMode::WebRtc,
        CodecType::PCMU,
    )
    .await;
    let a_playback = playback_ssrc(&h, LegSide::A);
    let b_playback = playback_ssrc(&h, LegSide::B);
    let a_relay = relay_ssrc(&h, LegSide::A);
    let b_relay = relay_ssrc(&h, LegSide::B);
    assert_eq!(a_playback, a_relay);
    assert_eq!(b_playback, b_relay);
    h.bridge_and_accept().await;
    h.assert_relay(true);

    let a_to_b = h
        .send_and_receive(CodecType::PCMU, 10000)
        .await
        .expect("A→B");
    assert!(!a_to_b.data.is_empty());
    let raw = a_to_b.raw_packet.as_ref().expect("raw packet");
    assert_eq!(raw.header.ssrc, b_playback);
    assert_eq!(raw.header.ssrc, b_relay);
    assert_has_mid(
        raw,
        "WebRTC destination: relay must stamp MID for browser attribution",
    );

    let b_to_a = h
        .send_b_to_a_receive(CodecType::PCMU, 10000)
        .await
        .expect("B→A");
    assert!(!b_to_a.data.is_empty());
    let raw = b_to_a.raw_packet.as_ref().expect("raw packet");
    assert_eq!(raw.header.ssrc, a_playback);
    assert_eq!(raw.header.ssrc, a_relay);
    assert_has_mid(
        raw,
        "WebRTC destination: relay must stamp MID for browser attribution",
    );

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// WebRTC(A) ↔ RTP(B): caller uses WebRTC, agent is plain RTP.
/// A→B: RTP destination → sender SSRC, no MID.
/// B→A: WebRTC destination → playback/SDP SSRC and MID present.
#[tokio::test]
async fn relay_full_duplex_webrtc_rtp() {
    let mut h = TestMediaHarness::create(
        TransportMode::WebRtc,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMU,
    )
    .await;
    let a_playback = playback_ssrc(&h, LegSide::A);
    let b_playback = playback_ssrc(&h, LegSide::B);
    let a_relay = relay_ssrc(&h, LegSide::A);
    h.bridge_and_accept().await;
    h.assert_relay(true);

    // A→B: WebRTC caller → plain RTP agent
    let a_to_b = h
        .send_and_receive(CodecType::PCMU, 10000)
        .await
        .expect("A→B");
    assert!(!a_to_b.data.is_empty());
    let raw = a_to_b.raw_packet.as_ref().expect("raw packet");
    assert_eq!(
        raw.header.ssrc, b_playback,
        "RTP destination: relay must use playback SSRC"
    );
    assert_no_mid(raw);

    // B→A: plain RTP agent → WebRTC caller
    let b_to_a = h
        .send_b_to_a_receive(CodecType::PCMU, 10000)
        .await
        .expect("B→A");
    assert!(!b_to_a.data.is_empty());
    let raw = b_to_a.raw_packet.as_ref().expect("raw packet");
    assert_eq!(raw.header.ssrc, a_playback);
    assert_eq!(raw.header.ssrc, a_relay);
    assert_has_mid(
        raw,
        "WebRTC destination: relay must stamp MID (the original 'bitrate but no audio' bug)",
    );

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// RTP(A) ↔ WebRTC(B): caller is plain RTP, agent is WebRTC.
/// A→B: WebRTC destination → playback/SDP SSRC and MID present.
/// B→A: RTP destination → sender SSRC, no MID.
#[tokio::test]
async fn relay_full_duplex_rtp_webrtc() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::WebRtc,
        CodecType::PCMU,
    )
    .await;
    let a_playback = playback_ssrc(&h, LegSide::A);
    let b_playback = playback_ssrc(&h, LegSide::B);
    let b_relay = relay_ssrc(&h, LegSide::B);
    h.bridge_and_accept().await;
    h.assert_relay(true);

    // A→B: plain RTP caller → WebRTC agent
    let a_to_b = h
        .send_and_receive(CodecType::PCMU, 10000)
        .await
        .expect("A→B");
    assert!(!a_to_b.data.is_empty());
    let raw = a_to_b.raw_packet.as_ref().expect("raw packet");
    assert_eq!(raw.header.ssrc, b_playback);
    assert_eq!(raw.header.ssrc, b_relay);
    assert_has_mid(raw, "WebRTC destination: relay must stamp MID");

    // B→A: WebRTC agent → plain RTP caller
    let b_to_a = h
        .send_b_to_a_receive(CodecType::PCMU, 10000)
        .await
        .expect("B→A");
    assert!(!b_to_a.data.is_empty());
    let raw = b_to_a.raw_packet.as_ref().expect("raw packet");
    assert_eq!(
        raw.header.ssrc, a_playback,
        "RTP destination: relay must use playback SSRC"
    );
    assert_no_mid(raw);

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// The rewrite bridge stamps MID on relayed packets when the destination is
/// WebRTC (`!strip_extensions`); RTP destinations never receive extensions.
fn assert_has_mid(raw: &rustrtc::rtp::RtpPacket, msg: &str) {
    assert!(
        raw.header.extension.is_some(),
        "{}: relay to WebRTC must carry a header extension (MID)",
        msg,
    );
}

/// RTP destinations must never carry MID (or any) extensions.
fn assert_no_mid(raw: &rustrtc::rtp::RtpPacket) {
    assert!(
        raw.header.extension.is_none(),
        "RTP destination: relayed packet must have no header extensions"
    );
}

fn playback_ssrc(h: &TestMediaHarness, side: LegSide) -> u32 {
    rustpbx_media::leg::sender_ssrc_for_kind(
        h.mb.leg(side).unwrap().pc(),
        rustrtc::MediaKind::Audio,
    )
}

fn relay_ssrc(h: &TestMediaHarness, side: LegSide) -> u32 {
    h.mb.leg(side).unwrap().outbound_audio_ssrc()
}

/// Outbound RFC 2833 telephone-event (DTMF) from a leg must reach the facing
/// peer on the negotiated telephone-event payload type, with start (E=0) and
/// end (E=1) packets per digit.
#[tokio::test]
async fn leg_send_dtmf_emits_telephone_events_to_peer() {
    // Build a PCMU + telephone-event(101) codec list so both sides negotiate a
    // DTMF payload type.
    let mut pcmu = MediaNegotiator::codec_info_for_type(CodecType::PCMU);
    pcmu.payload_type = 0;
    let te = CodecInfo {
        payload_type: 101,
        codec: CodecType::TelephoneEvent,
        clock_rate: 8000,
        channels: 1,
        fmtp: None,
    };
    let codecs = vec![pcmu.clone(), te.clone()];

    let leg_caps = {
        let mut c = rustrtc::config::MediaCapabilities::default();
        c.audio = vec![
            rustrtc::config::AudioCapability {
                payload_type: 0,
                codec_name: "PCMU".into(),
                clock_rate: 8000,
                channels: 1,
                fmtp: None,
                rtcp_fbs: vec![],
            },
            rustrtc::config::AudioCapability {
                payload_type: 101,
                codec_name: "telephone-event".into(),
                clock_rate: 8000,
                channels: 1,
                fmtp: None,
                rtcp_fbs: vec![],
            },
        ];
        c
    };
    let mut leg_cfg = rtc_config(TransportMode::Rtp, &pcmu);
    leg_cfg.media_capabilities = Some(leg_caps);
    let leg = LegInner::from_rtc_config("a", leg_cfg, codecs.clone(), true, -35.0, None, None).unwrap();

    // Peer: offer PCMU + telephone-event so the leg's DTMF PT gets negotiated.
    let mut caps = rustrtc::config::MediaCapabilities::default();
    caps.audio = vec![
        rustrtc::config::AudioCapability {
            payload_type: 0,
            codec_name: "PCMU".into(),
            clock_rate: 8000,
            channels: 1,
            fmtp: None,
            rtcp_fbs: vec![],
        },
        rustrtc::config::AudioCapability {
            payload_type: 101,
            codec_name: "telephone-event".into(),
            clock_rate: 8000,
            channels: 1,
            fmtp: None,
            rtcp_fbs: vec![],
        },
    ];
    let test_a = TestPeer::with_caps(TransportMode::Rtp, pcmu.clone(), caps);
    negotiate(&test_a, &leg).await;

    // Wait for the leg's RTP transport + SRTP session to be ready so the raw
    // DTMF send does not error on "transport not ready".
    leg.pc()
        .wait_for_rtp_transport_ready(Duration::from_secs(10))
        .await
        .expect("leg transport ready");
    assert!(
        leg.negotiated().is_some_and(|p| p.dtmf.is_some()),
        "leg must negotiate a telephone-event codec"
    );

    // Capture what arrives at the peer.
    let cap = std::sync::Arc::new(DtmfCapture::default());
    test_a.pc.add_observer(cap.clone());

    leg.send_dtmf("12").await.expect("send_dtmf must succeed");

    // Give the packets time to traverse the loopback transport.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let events = cap.events.lock().unwrap();
        if events.len() >= 4 {
            break;
        }
        drop(events);
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let events = cap.events.lock().unwrap();
    // 2 digits × (start + end) = 4 telephone-event packets, all on PT 101.
    assert!(
        events.len() >= 4,
        "expected >=4 DTMF packets, got {:?}",
        *events
    );
    let playback_ssrc =
        rustpbx_media::leg::sender_ssrc_for_kind(leg.pc(), rustrtc::MediaKind::Audio);
    for &(pt, code, _end, ssrc) in events.iter() {
        assert_eq!(pt, 101, "telephone-event must use negotiated PT 101");
        assert!(code == 1 || code == 2, "digit code must be 1 or 2");
        assert_eq!(ssrc, playback_ssrc, "local DTMF follows playback SSRC");
        assert_eq!(ssrc, leg.outbound_audio_ssrc());
    }
    let starts: Vec<_> = events.iter().filter(|(_, _, e, _)| !e).collect();
    let ends: Vec<_> = events.iter().filter(|(_, _, e, _)| *e).collect();
    assert_eq!(starts.len(), 2, "2 start packets expected");
    assert_eq!(ends.len(), 2, "2 end packets expected");

    leg.stop();
    test_a.pc.close();
}

// ── Recording: A-leg only (regression for the recording-stutter bug) ─────

use rustpbx_media::ingress_tap::PacketDirection;
use rustpbx_media::media_recorder::{MediaRecorder, SipflowRecorder};
use rustpbx_sipflow::{SipFlowBackend, SipFlowItem, SipFlowMediaStats};

struct CaptureBackend {
    tx: tokio::sync::mpsc::UnboundedSender<SipFlowItem>,
}

#[async_trait::async_trait]
impl SipFlowBackend for CaptureBackend {
    fn record(&self, _call_id: std::borrow::Cow<'_, str>, item: SipFlowItem) -> anyhow::Result<()> {
        let _ = self.tx.send(item);
        Ok(())
    }

    async fn flush(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn query_flow(
        &self,
        _call_id: &str,
        _start_time: chrono::DateTime<chrono::Local>,
        _end_time: chrono::DateTime<chrono::Local>,
    ) -> anyhow::Result<Vec<SipFlowItem>> {
        Ok(Vec::new())
    }

    async fn query_media_stats(
        &self,
        _call_id: &str,
        _start_time: chrono::DateTime<chrono::Local>,
        _end_time: chrono::DateTime<chrono::Local>,
    ) -> anyhow::Result<Vec<SipFlowMediaStats>> {
        Ok(Vec::new())
    }

    async fn query_media(
        &self,
        _call_id: &str,
        _start_time: chrono::DateTime<chrono::Local>,
        _end_time: chrono::DateTime<chrono::Local>,
    ) -> anyhow::Result<Vec<u8>> {
        Ok(Vec::new())
    }
}

fn recorder_capture(
    call_id: &str,
) -> (
    Box<dyn MediaRecorder>,
    tokio::sync::mpsc::UnboundedReceiver<SipFlowItem>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let backend = std::sync::Arc::new(CaptureBackend { tx });
    (
        Box::new(SipflowRecorder::new(backend, call_id.to_string())),
        rx,
    )
}

/// Drain a recorder sender's channel into a list of (direction, PT) tuples
/// for inspection. Returns the captured items collected over `window_ms`.
async fn drain_sipflow_items(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<SipFlowItem>,
    window_ms: u64,
) -> Vec<(PacketDirection, u8)> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(window_ms);
    let mut out = Vec::new();
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            Ok(Some(item)) => {
                let direction = match item.leg {
                    Some(0) => PacketDirection::Ingress,
                    Some(1) => PacketDirection::Egress,
                    leg => panic!("unexpected recording leg: {leg:?}"),
                };
                let payload_type = item
                    .payload
                    .get(1)
                    .map(|value| value & 0x7f)
                    .expect("captured item must contain an RTP header");
                out.push((direction, payload_type));
            }
            Ok(None) => break,
            Err(_) => continue,
        }
    }
    out
}

/// On a bridged P2P call with the recorder mounted on leg A only, verify
/// that **exactly** the A leg's two directions are captured and the B leg
/// contributes nothing.
///
/// The assertions are direction-presence/absence based (deterministic, not
/// packet-count based) so they cleanly distinguish the fix from the bug:
///
/// | Phase               | Fix (A-only)         | Bug (both legs)               |
/// |---------------------|----------------------|-------------------------------|
/// | send test_a only    | Ingress ✓, Egress ✗ | Ingress ✓, Egress ✓ (B.on_eg) |
/// | send test_b only    | Egress ✓, Ingress ✗ | Egress ✓, Ingress ✓ (B.on_in) |
///
/// In the relay fast-path `fire_ingress` fires on the receiving transport and
/// `target.fire_egress` fires on the *destination* transport, so only A's tap
/// (which holds the recorder) ever produces items.
#[tokio::test]
async fn recording_captures_a_leg_only_not_b_leg() {
    let (recorder, mut rx) = recorder_capture("a-leg-only");
    let mut h = TestMediaHarness::create_with_recorder(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMU,
        recorder,
    )
    .await;
    h.bridge_and_accept().await;

    let frames = encode_codec_frames(CodecType::PCMU, 20);
    let rate = CodecType::PCMU.samplerate();

    // ── Phase 1: send from test_a (caller → leg A ingress) only ──────────
    // Relay forwards to leg B; B's tap has no recorder so NO egress item is
    // produced. With the bug (both legs recorded) B.on_egress WOULD fire.
    let mut ts = 0u32;
    for _ in 0..10 {
        h.test_a.send_audio(frames[0].clone(), ts);
        ts = ts.wrapping_add(rate / 50);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let phase1 = drain_sipflow_items(&mut rx, 400).await;
    let p1_ingress = phase1.iter().any(|(d, _)| *d == PacketDirection::Ingress);
    let p1_egress = phase1.iter().any(|(d, _)| *d == PacketDirection::Egress);
    assert!(
        p1_ingress,
        "Phase 1 (test_a): A-ingress must be recorded, got {:?}",
        phase1
    );
    assert!(
        !p1_egress,
        "Phase 1 (test_a): NO egress expected (B has no recorder), got {:?}",
        phase1
    );

    // ── Phase 2: send from test_b (callee → leg B → relay → leg A egress) ─
    // B's tap fires ingress (no recorder → dropped). The relay targets A's
    // transport → A.on_egress fires → recorded. With the bug B.on_ingress
    // WOULD also fire and produce an Ingress item.
    let mut ts = 0u32;
    for _ in 0..10 {
        h.test_b.send_audio(frames[0].clone(), ts);
        ts = ts.wrapping_add(rate / 50);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let phase2 = drain_sipflow_items(&mut rx, 400).await;
    let p2_egress = phase2.iter().any(|(d, _)| *d == PacketDirection::Egress);
    let p2_ingress = phase2.iter().any(|(d, _)| *d == PacketDirection::Ingress);
    assert!(
        p2_egress,
        "Phase 2 (test_b): A-egress (relayed callee) must be recorded, got {:?}",
        phase2
    );
    assert!(
        !p2_ingress,
        "Phase 2 (test_b): NO ingress expected (B has no recorder), got {:?}",
        phase2
    );

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// Locally-generated IVR audio (played via `play_file` on the A leg) must be
/// recorded as A-leg egress. This directly validates the concern that "IVR is
/// sent-out audio and won't be captured by sipflow": the IngressTap observes
/// egress at the transport plaintext boundary (`send_rtp → fire_egress`), so
/// the egress pipeline's frames DO reach the recorder.
#[tokio::test]
async fn ivr_playback_is_recorded_as_a_leg_egress() {
    use rustpbx_media::audio_source::FileAudioSource;

    let (recorder, mut rx) = recorder_capture("ivr-egress");
    let mut h = TestMediaHarness::create_with_recorder(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMU,
        recorder,
    )
    .await;
    // Only the A leg + test_a are needed for IVR playback; do not bridge.
    h.mb.accept(LegSide::A).await;

    // Play a real WAV (the same fixture used by the codec tests) on the A leg.
    // The egress pipeline encodes it to PCMU and pushes frames through the
    // RtpSender → transport.send_rtp → fire_egress → A tap.on_egress.
    let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("sample.wav");
    let audio = FileAudioSource::new(wav_path.to_string_lossy().to_string(), false)
        .await
        .expect("load sample.wav");
    let _handle = h.mb.play(LegSide::A, Box::new(audio), false).await;

    let captured = drain_sipflow_items(&mut rx, 600).await;
    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let has_egress = captured.iter().any(|(d, _)| *d == PacketDirection::Egress);
    assert!(
        has_egress,
        "IVR/locally-generated audio must be recorded as A-leg egress, got {:?}",
        captured.iter().map(|(d, _)| *d).collect::<Vec<_>>()
    );
}

/// Mid-call re-INVITE codec change must resync the leg's egress encoder AND
/// sender PT.
///
/// Regression: `Leg::apply_profile_from_sdp` (the session's re-INVITE answer
/// path) used to only update the negotiated profile, leaving the egress
/// encoder on the old codec while the answer promised the new one. rustrtc's
/// sender stamps the track's params PT (not the frame's), so the wire then
/// carried e.g. a PCMU payload under the PCMA PT — the remote decoded the
/// playback as silence/garbage. After the fix the same function updates the
/// egress codec + sender PT, so locally-generated audio goes out in the new
/// codec.
#[tokio::test]
async fn reinvite_profile_resyncs_egress_codec_and_sender_pt() {
    let (recorder, mut rx) = recorder_capture("reinvite-pt");
    let mut h = TestMediaHarness::create_with_recorder(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMU,
        recorder,
    )
    .await;
    h.mb.accept(LegSide::A).await;

    // The session's re-INVITE answer changes the A leg's negotiated codec to
    // PCMA. In the real flow this answer is built outside `Leg::answer` and
    // surfaced onto the media-bridge leg via `apply_profile_from_sdp`.
    let pcma_answer_sdp = concat!(
        "v=0\r\n",
        "o=- 1 1 IN IP4 127.0.0.1\r\n",
        "s=-\r\n",
        "c=IN IP4 127.0.0.1\r\n",
        "t=0 0\r\n",
        "m=audio 10000 RTP/AVP 8\r\n",
        "a=rtpmap:8 PCMA/8000\r\n",
        "a=sendrecv\r\n",
    )
    .to_string();
    let leg_a = h.mb.leg(LegSide::A).expect("leg A");
    leg_a
        .apply_profile_from_sdp(&pcma_answer_sdp)
        .await
        .expect("apply_profile_from_sdp");

    // The negotiated profile is renegotiated to PCMA...
    let profile = leg_a.negotiated().expect("negotiated profile");
    let audio = profile.audio.as_ref().expect("audio codec");
    assert_eq!(audio.codec, CodecType::PCMA);
    assert_eq!(audio.payload_type, 8);

    // ...and the sender's wire PT is synced to the new codec.
    let sender_pt = leg_a
        .pc()
        .get_transceivers()
        .into_iter()
        .find(|t| t.kind() == rustrtc::MediaKind::Audio)
        .and_then(|t| t.sender())
        .map(|s| s.params().payload_type);
    assert_eq!(
        sender_pt,
        Some(8),
        "sender PT must follow the renegotiated codec"
    );

    // Locally-generated playback must be encoded with the NEW codec (PCMA) —
    // observed as PT 8 on the wire, not stale PCMU (PT 0).
    let _handle =
        h.mb.play(LegSide::A, Box::new(TestBeep::new(8000)), true)
            .await
            .expect("play");
    let captured = drain_sipflow_items(&mut rx, 600).await;
    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;

    assert!(
        captured
            .iter()
            .any(|(d, pt)| *d == PacketDirection::Egress && *pt == 8),
        "re-INVITE'd leg must send playback as PCMA (PT 8), got {:?}",
        captured
    );
    assert!(
        !captured
            .iter()
            .any(|(d, pt)| *d == PacketDirection::Egress && *pt == 0),
        "must not keep sending PCMU (PT 0) after re-INVITE codec change, got {:?}",
        captured
    );
}

#[tokio::test]
async fn reinvite_with_same_codec_rebuilds_relay_payload_mapping() {
    // Start with audio-only legs so a same-peer rearm requesting unconfigured
    // video fails fast without tearing down the active audio route.
    let codec = MediaNegotiator::codec_info_for_type(CodecType::Opus);
    let config = LegConfig {
        codecs: vec![codec.clone()],
        bind_ips: vec!["127.0.0.1".parse().unwrap()],
        ..LegConfig::rtp_pcmu()
    };
    let leg_a = LegInner::new("a", &config, None).unwrap();
    let leg_b = LegInner::new("b", &config, None).unwrap();
    let test_a = TestPeer::new(TransportMode::Rtp, codec.clone());
    let test_b = TestPeer::new(TransportMode::Rtp, codec);
    negotiate(&test_a, &leg_a).await;
    negotiate(&test_b, &leg_b).await;
    let mut bridge = MediaBridge::new("rtp-reinvite");
    bridge.select_pair(leg_a.clone(), leg_b.clone()).await.unwrap();
    bridge.accept(LegSide::A).await;
    bridge.accept(LegSide::B).await;
    assert!(leg_a.egress_is_relay());
    assert!(leg_b.egress_is_relay());

    let original = leg_b.negotiated().unwrap().audio.unwrap();
    let voice = encode_codec_frames(CodecType::Opus, 20);
    test_a.send_audio(voice[0].clone(), 0);
    let initial = test_b.recv_audio(2000).await.expect("original relay packet");
    assert_eq!(initial.payload_type, Some(original.payload_type));

    // A same-peer rearm requesting an unconfigured video transport fails fast
    // without tearing down the active audio route.
    let before = {
        let rearm = leg_b
            .set_egress_source(EgressSource::RewriteRelay {
                peer_pc: leg_a.pc().clone(),
                options: Default::default(),
                routes: vec![
                    (rustrtc::MediaKind::Audio, Vec::new()),
                    (rustrtc::MediaKind::Video, Vec::new()),
                ],
                on_arm_failed: None,
            })
            .await;
        assert!(
            rearm.is_err(),
            "expected rearm with unconfigured video transport to fail fast"
        );
        test_a.send_audio(voice[0].clone(), 960);
        let during = test_b
            .recv_audio(2000)
            .await
            .expect("relay packet after failed video rearm");
        assert_eq!(during.payload_type, initial.payload_type);
        assert_eq!(
            during.sequence_number,
            initial.sequence_number.map(|seq| seq.wrapping_add(1))
        );
        during
    };

    let new_pt = 109;
    let mut offer = test_b.pc.create_offer().await.unwrap();
    let audio = offer.media_sections.iter_mut().find(|m| m.kind == rustrtc::MediaKind::Audio).unwrap();
    let old_format = original.payload_type.to_string();
    let format = audio.formats.iter_mut().find(|f| **f == old_format).unwrap();
    *format = new_pt.to_string();
    for attr in &mut audio.attributes {
        if matches!(attr.key.as_str(), "rtpmap" | "fmtp" | "rtcp-fb")
            && let Some(value) = attr.value.as_mut()
            && let Some((pt, params)) = value.split_once(' ')
            && pt == old_format
        {
            *value = format!("{new_pt} {params}");
        }
    }
    test_b.pc.set_local_description(offer.clone()).unwrap();
    let answer = leg_b.answer(&offer.to_sdp_string()).await.unwrap();
    let audio = leg_b.negotiated().unwrap().audio.unwrap();
    assert_eq!(audio.codec, original.codec);
    assert_eq!(audio.payload_type, new_pt);
    test_b.pc
        .set_remote_description(SessionDescription::parse(SdpType::Answer, &answer).unwrap())
        .await.unwrap();
    bridge.bridge().await.unwrap();

    test_a.send_audio(voice[0].clone(), 1920);
    let after = test_b.recv_audio(2000).await.expect("relay packet after re-INVITE");
    assert_eq!(after.payload_type, Some(new_pt));
    assert_eq!(after.sequence_number, before.sequence_number.map(|seq| seq.wrapping_add(1)));
    assert_eq!(after.rtp_timestamp.wrapping_sub(before.rtp_timestamp), 960);
    assert_eq!(after.raw_packet.unwrap().header.ssrc, before.raw_packet.unwrap().header.ssrc);
    bridge.close();
}

/// Transcoded call recording (the exact scenario of the reported stutter bug
/// `0duu44tqb5hs0f8rii8n`: WebRTC-Opus caller ↔ RTP-PCMU callee).
///
/// With the recorder on leg A only:
/// - A-ingress = caller Opus (PT 111) — caller voice.
/// - A-egress = callee PCMU transcoded → Opus (PT 111) sent to caller.
/// Both directions are in the **caller's codec** (Opus), single stream each —
/// no mixing, no timeline corruption.
///
/// B-leg (PCMU) contributes nothing: B's tap has no recorder, and the
/// transcode egress pipeline on B fires `send_rtp → fire_egress` on B's
/// transport only.
#[tokio::test]
async fn recording_transcoded_call_captures_both_speakers_on_a_leg() {
    let (recorder, mut rx) = recorder_capture("transcoded-call");
    let mut h = TestMediaHarness::create_with_recorder(
        TransportMode::Rtp,
        CodecType::Opus,
        TransportMode::Rtp,
        CodecType::PCMU,
        recorder,
    )
    .await;
    h.bridge_and_accept().await;

    // Caller audio (Opus, PT 111): test_a → leg A ingress.
    let opus_frames = encode_codec_frames(CodecType::Opus, 20);
    assert!(!opus_frames.is_empty(), "must have opus frames");
    let opus_rate = CodecType::Opus.samplerate();
    let mut ts = 0u32;
    for _ in 0..10 {
        h.test_a.send_audio(opus_frames[0].clone(), ts);
        ts = ts.wrapping_add(opus_rate / 50);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let phase1 = drain_sipflow_items(&mut rx, 500).await;
    // A-ingress must be Opus (PT 111 = caller's codec).
    let p1_ingress_opus = phase1
        .iter()
        .any(|(d, pt)| *d == PacketDirection::Ingress && *pt == 111);
    assert!(
        p1_ingress_opus,
        "Phase 1 (caller): A-ingress must be Opus PT 111, got {:?}",
        phase1
    );

    // Callee audio (PCMU, PT 0): test_b → leg B → transcode → leg A egress.
    let pcmu_frames = encode_codec_frames(CodecType::PCMU, 20);
    assert!(!pcmu_frames.is_empty(), "must have pcmu frames");
    let pcmu_rate = CodecType::PCMU.samplerate();
    let mut ts = 0u32;
    for _ in 0..10 {
        h.test_b.send_audio(pcmu_frames[0].clone(), ts);
        ts = ts.wrapping_add(pcmu_rate / 50);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let phase2 = drain_sipflow_items(&mut rx, 500).await;
    // A-egress must be Opus (PT 111): callee's PCMU is transcoded to the
    // caller's codec before being sent to (and observed on) leg A.
    let p2_egress_opus = phase2
        .iter()
        .any(|(d, pt)| *d == PacketDirection::Egress && *pt == 111);
    assert!(
        p2_egress_opus,
        "Phase 2 (callee): A-egress must be transcoded Opus PT 111, got {:?}",
        phase2
    );
    // B-leg ingress (raw PCMU PT 0) must NOT leak into the recorder.
    let p2_ingress_pcmu = phase2
        .iter()
        .any(|(d, pt)| *d == PacketDirection::Ingress && *pt == 0);
    assert!(
        !p2_ingress_pcmu,
        "Phase 2 (callee): B-ingress PCMU must NOT be recorded (B has no recorder), got {:?}",
        phase2
    );

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

// ── helpers ──────────────────────────────────────────────────────────────

/// A constant-amplitude looping PCM source used to produce real playable
/// frames (control case: local playback to a WebRTC leg carries MID).
struct TestBeep {
    rate: u32,
    pos: usize,
}

impl TestBeep {
    fn new(rate: u32) -> Self {
        Self { rate, pos: 0 }
    }
}

impl rustpbx_media::audio_source::AudioSource for TestBeep {
    fn read_samples(&mut self, buffer: &mut [i16]) -> usize {
        for (i, s) in buffer.iter_mut().enumerate() {
            *s = ((self.pos + i) as i32 * 1000) as i16;
        }
        self.pos += buffer.len();
        buffer.len()
    }
    fn sample_rate(&self) -> u32 {
        self.rate
    }
    fn channels(&self) -> u16 {
        1
    }
    fn has_data(&self) -> bool {
        true
    }
    fn reset(&mut self) -> anyhow::Result<()> {
        self.pos = 0;
        Ok(())
    }
}

// ── helpers ──────────────────────────────────────────────────────────────

// ── Lifecycle media canary (auto-rebridge DISABLED) ───────────────────────
//
// The tests above assert packet flow only on freshly bridged legs, and
// send_and_receive historically re-ran bridge() every 2s — self-healing that
// masks exactly the "forgot to resume after a temporary media state" bug
// class (e.g. the console-API insert-play leaving both sides deaf). These
// canaries pin the full lifecycle with the self-heal switched OFF: media must
// flow before, be blocked during, and flow again after restore.

fn temp_wav_silence(sample_rate: u32, frames: u32) -> String {
    use std::io::Write;
    let path = std::env::temp_dir().join(format!(
        "rtp_canary_{}.wav",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let data_len = frames * 2; // 16-bit mono
    let mut f = std::fs::File::create(&path).unwrap();
    f.write_all(b"RIFF").unwrap();
    f.write_all(&(36 + data_len).to_le_bytes()).unwrap();
    f.write_all(b"WAVEfmt ").unwrap();
    f.write_all(&16u32.to_le_bytes()).unwrap();
    f.write_all(&1u16.to_le_bytes()).unwrap();
    f.write_all(&1u16.to_le_bytes()).unwrap();
    f.write_all(&sample_rate.to_le_bytes()).unwrap();
    f.write_all(&(sample_rate * 2).to_le_bytes()).unwrap();
    f.write_all(&2u16.to_le_bytes()).unwrap();
    f.write_all(&16u16.to_le_bytes()).unwrap();
    f.write_all(b"data").unwrap();
    f.write_all(&data_len.to_le_bytes()).unwrap();
    f.write_all(&vec![0u8; data_len as usize]).unwrap();
    path.to_string_lossy().to_string()
}

/// True when a PCMU frame carries (near-)silence. μ-law zero codes are
/// 0xFF/0x7F; the egress pipeline's comfort-noise silence and the
/// silence-file prompt both sit within a few quantization steps of them,
/// while relayed speech from the fixtures does not. SSRCs cannot be used for
/// this (the relay arms/re-arms with fresh random SSRCs).
fn pcmu_frame_is_near_silent(frame: &AudioFrame) -> bool {
    if frame.data.is_empty() {
        return true;
    }
    let near = |b: u8, c: u8| b.abs_diff(c) <= 8;
    let quiet = frame
        .data
        .iter()
        .filter(|&&b| near(b, 0xFF) || near(b, 0x7F))
        .count();
    quiet * 100 >= frame.data.len() * 95
}

/// Both-leg announcement lifecycle: bridged → play_file_both (route torn,
/// relay blocked) → natural EOF on both handles → resume() → bidirectional
/// relay must flow again with no self-heal re-bridge.
#[tokio::test]
async fn canary_media_resumes_bidirectionally_after_play_file_both() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMU,
    )
    .await;
    h.auto_rebridge = false;
    h.bridge_and_accept().await;
    h.assert_relay(true);

    // Baseline: bidirectional media flows before the announcement.
    h.send_and_receive(CodecType::PCMU, 3000)
        .await
        .expect("A→B must flow before playback");
    h.send_b_to_a_receive(CodecType::PCMU, 3000)
        .await
        .expect("B→A must flow before playback");

    // ~300ms prompt on both legs.
    let wav = temp_wav_silence(8000, 2400);
    let mut handles = h.mb.play_file_both(&wav, false).await.expect("play both");
    let ha = handles.pop().expect("leg A handle");
    let hb = handles.pop().expect("leg B handle");
    assert!(!h.mb.is_bridged(), "play_file_both must tear the route");

    // During playback the peers may only see the local (silent) prompt —
    // a loud frame would mean the relay leaked and peer audio is still
    // being forwarded.
    if let Some(f) = h.send_and_receive(CodecType::PCMU, 300).await {
        assert!(
            pcmu_frame_is_near_silent(&f),
            "no relayed A→B audio may flow while the prompt plays"
        );
    }
    if let Some(f) = h.send_b_to_a_receive(CodecType::PCMU, 300).await {
        assert!(
            pcmu_frame_is_near_silent(&f),
            "no relayed B→A audio may flow while the prompt plays"
        );
    }

    let ra = tokio::time::timeout(Duration::from_secs(5), ha.done)
        .await
        .expect("leg A handle must finish")
        .expect("done channel must resolve");
    let rb = tokio::time::timeout(Duration::from_secs(5), hb.done)
        .await
        .expect("leg B handle must finish")
        .expect("done channel must resolve");
    assert!(
        !ra.interrupted && !rb.interrupted,
        "both-leg prompt must run to natural EOF"
    );

    // What the session layer does on ResumeMedia. Without it (the original
    // bug) this test's final canaries fail.
    h.mb.resume().await.expect("resume");

    h.send_and_receive(CodecType::PCMU, 5000)
        .await
        .expect("A→B must flow again after resume (no self-heal re-bridge)");
    h.send_b_to_a_receive(CodecType::PCMU, 5000)
        .await
        .expect("B→A must flow again after resume (no self-heal re-bridge)");
    assert!(h.mb.is_bridged());

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// Stop lifecycle: looping prompt on both legs → stop_play each → resume()
/// → bidirectional relay must flow again (no self-heal re-bridge).
#[tokio::test]
async fn canary_media_resumes_after_stop_play_loop() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMU,
    )
    .await;
    h.auto_rebridge = false;
    h.bridge_and_accept().await;
    h.assert_relay(true);

    h.send_and_receive(CodecType::PCMU, 3000)
        .await
        .expect("A→B must flow before playback");

    // Tiny looping prompt on both legs.
    let wav = temp_wav_silence(8000, 160); // 20ms, loops
    let mut handles = h.mb.play_file_both(&wav, true).await.expect("play both");
    let ha = handles.pop().expect("leg A handle");
    let hb = handles.pop().expect("leg B handle");
    assert!(!h.mb.is_bridged());
    tokio::time::sleep(Duration::from_millis(150)).await;

    h.mb.stop_play(LegSide::A).await.expect("stop A");
    h.mb.stop_play(LegSide::B).await.expect("stop B");
    let ra = tokio::time::timeout(Duration::from_secs(5), ha.done)
        .await
        .expect("leg A handle must resolve on stop")
        .expect("done channel must resolve");
    let rb = tokio::time::timeout(Duration::from_secs(5), hb.done)
        .await
        .expect("leg B handle must resolve on stop")
        .expect("done channel must resolve");
    assert!(ra.interrupted && rb.interrupted);

    h.mb.resume().await.expect("resume");
    h.send_and_receive(CodecType::PCMU, 5000)
        .await
        .expect("A→B must flow again after stop+resume");
    h.send_b_to_a_receive(CodecType::PCMU, 5000)
        .await
        .expect("B→A must flow again after stop+resume");

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// Hold lifecycle: hold with silence → resume() → bidirectional relay must
/// flow again (no self-heal re-bridge).
#[tokio::test]
async fn canary_media_resumes_after_hold_resume() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMU,
    )
    .await;
    h.auto_rebridge = false;
    h.bridge_and_accept().await;
    h.assert_relay(true);

    h.send_and_receive(CodecType::PCMU, 3000)
        .await
        .expect("A→B must flow before hold");

    h.mb.hold(LegSide::A, None).await.expect("hold");
    assert!(!h.mb.is_bridged(), "hold must tear the route");
    // While on hold, test_b may only see near-silence — a loud frame would
    // mean the relay leaked and test_a audio is still being forwarded.
    if let Some(f) = h.send_and_receive(CodecType::PCMU, 300).await {
        assert!(
            pcmu_frame_is_near_silent(&f),
            "no relayed A→B audio may flow while on hold"
        );
    }

    h.mb.resume().await.expect("resume");
    h.send_and_receive(CodecType::PCMU, 5000)
        .await
        .expect("A→B must flow again after unhold");
    h.send_b_to_a_receive(CodecType::PCMU, 5000)
        .await
        .expect("B→A must flow again after unhold");

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

// ── Transcode duration matrix (accumulator regression guards) ────────────
//
// The transcode egress accumulates decoded PCM between pacing ticks
// (`transcode_pending`): peers whose ptime differs from the leg's ptime must
// neither lose frames (pre-fix: receiver-ring overflow dropped every other
// frame) nor stretch/duplicate them (pre-fix: one frame per tick with
// zero-fill, and zero-padded partials folded into the next frame).
//
// The property asserted here, for EVERY ordered codec pair among
// g729 / opus / pcmu / pcma / g722, through REAL RTP transports: feed one
// second of speech, the peer receives (≈) that same duration of VOICED
// audio. Frames are counted by decoding the received RTP and measuring
// energy, so the egress's silence/comfort-noise cadence keepers (expected on
// an idle link) never inflate the measurement.

/// Codec set under test (the codecs production deployments negotiate).
const TRANSCODE_MATRIX_CODECS: [CodecType; 5] = [
    CodecType::PCMU,
    CodecType::PCMA,
    CodecType::G722,
    CodecType::G729,
    CodecType::Opus,
];

/// Amplitude above which a decoded chunk counts as tone (comfort noise at
/// -35 dBFS ≈ 583 peak, codec dither and μ/A-law quantization noise stay far
/// below this; the fed tone rides at 12000).
const VOICED_SAMPLE_THRESHOLD: i16 = 3000;

/// `total_frames` × `frame_ms` of a loud 440 Hz tone at `rate`, so every fed
/// chunk is unambiguously detectable after any codec round-trip.
fn encode_tone_frames(codec: CodecType, frame_ms: u64, total_frames: usize) -> Vec<Vec<u8>> {
    let rate = codec.samplerate();
    let samples_per_frame = (rate as usize * frame_ms as usize) / 1000;
    let mut encoder = audio_codec::create_encoder(codec);
    (0..total_frames)
        .map(|f| {
            let pcm: Vec<i16> = (0..samples_per_frame)
                .map(|i| {
                    let t = (f * samples_per_frame + i) as f32;
                    (12000.0 * (2.0 * std::f32::consts::PI * 440.0 * t / rate as f32).sin()) as i16
                })
                .collect();
            encoder.encode(&pcm)
        })
        .filter(|f| !f.is_empty())
        .collect()
}

/// Push `total_frames` frames of `frame_ms` (encoded with `send_codec`),
/// optionally paced `pace_ms` apart in wall-clock (matching a real peer's
/// media clock), then drain the receiving peer and measure the total
/// voiced-audio duration that came out the other side. The receiver's chunks
/// are decoded with `recv_codec` and timed by SAMPLE COUNT (chunk granularity
/// follows RTP packetization, not the egress ptime).
async fn transcode_voiced_duration(
    sender: &TestPeer,
    send_codec: CodecType,
    receiver: &TestPeer,
    recv_codec: CodecType,
    frame_ms: u64,
    total_frames: usize,
    pace_ms: Option<u64>,
) -> Duration {
    let frames = encode_tone_frames(send_codec, frame_ms, total_frames);
    assert!(!frames.is_empty(), "must encode frames for {send_codec:?}");
    let rate = send_codec.samplerate();
    let mut decoder = audio_codec::create_decoder(recv_codec);
    let clock_rate = recv_codec.samplerate() as u64;
    let mut voiced_samples = 0u64;

    // Count one received chunk: decode, and if it carries tone (not the
    // egress's silence/comfort-noise keepers), credit its sample count.
    let mut count_chunk = |frame: &AudioFrame, voiced_samples: &mut u64| {
        if frame.data.is_empty() {
            return;
        }
        let pcm = decoder.decode(&frame.data);
        if pcm.iter().any(|s| s.abs() > VOICED_SAMPLE_THRESHOLD) {
            *voiced_samples += pcm.len() as u64;
        }
    };

    let mut ts = 0u32;
    for i in 0..total_frames {
        sender.send_audio(frames[i % frames.len()].clone(), ts);
        ts = ts.wrapping_add(rate * frame_ms as u32 / 1000);
        if let Some(pace) = pace_ms {
            // Drain during the feed too — chunks must be counted, not
            // discarded, or the measurement loses the whole first half.
            while let Some(frame) = receiver.recv_audio(1).await {
                count_chunk(&frame, &mut voiced_samples);
            }
            tokio::time::sleep(Duration::from_millis(pace)).await;
        }
    }

    let deadline = tokio::time::Instant::now()
        + Duration::from_millis(total_frames as u64 * frame_ms * 3 + 2000);
    while tokio::time::Instant::now() < deadline {
        match receiver.recv_audio(25).await {
            Some(frame) => count_chunk(&frame, &mut voiced_samples),
            None => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
    Duration::from_millis(voiced_samples * 1000 / clock_rate)
}

fn assert_voiced_duration_preserved(fed_ms: u64, got: Duration, context: &str) {
    assert!(
        got >= Duration::from_millis(fed_ms - 250)
            && got <= Duration::from_millis(fed_ms + 350),
        "{context}: fed {fed_ms} ms of speech but received {got:?} of voiced \
         audio — loss (accumulator drop), time-stretch (one frame per tick) \
         or duplication must not happen"
    );
}

macro_rules! transcode_matrix_test {
    ($fn_name:ident, $src:expr) => {
        #[tokio::test]
        async fn $fn_name() {
            for dst in TRANSCODE_MATRIX_CODECS {
                if dst == $src {
                    continue; // same codec = fast-path relay, not transcode
                }
                let context = format!("transcode {:?} → {:?}", $src, dst);
                let mut h =
                    TestMediaHarness::create(TransportMode::Rtp, $src, TransportMode::Rtp, dst)
                        .await;
                h.bridge_and_accept().await;
                h.assert_relay(false);

                // 50 × 20 ms = one second of speech, both directions, so both
                // egress pipelines of the pair are exercised.
                let fed_ab = transcode_voiced_duration(
                    &h.test_a, $src, &h.test_b, dst, 20, 50, None,
                )
                .await;
                assert_voiced_duration_preserved(1000, fed_ab, &context);

                let fed_ba = transcode_voiced_duration(
                    &h.test_b, dst, &h.test_a, $src, 20, 50, None,
                )
                .await;
                assert_voiced_duration_preserved(
                    1000,
                    fed_ba,
                    &format!("{context} (reverse direction)"),
                );

                h.close();
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
        }
    };
}

transcode_matrix_test!(transcode_matrix_from_pcmu, CodecType::PCMU);
transcode_matrix_test!(transcode_matrix_from_pcma, CodecType::PCMA);
transcode_matrix_test!(transcode_matrix_from_g722, CodecType::G722);
transcode_matrix_test!(transcode_matrix_from_g729, CodecType::G729);
transcode_matrix_test!(transcode_matrix_from_opus, CodecType::Opus);

/// Recording through a transcoded call: the recorder is mounted on leg A
/// (G729). One second fed A→B must land as ≈50 × 20 ms voiced G729 INGRESS
/// items, and one second fed B→A (PCMA speech, transcoded to G729 for A) as
/// ≈50 × 20 ms voiced G729 EGRESS items. Wrong PT, a shortened capture or a
/// stretched capture means the recording no longer matches the call.
#[tokio::test]
async fn transcode_recording_preserves_both_directions_g729_pcma() {
    let (recorder, mut rx) = recorder_capture("transcode-rec");
    let mut h = TestMediaHarness::create_with_recorder(
        TransportMode::Rtp,
        CodecType::G729,
        TransportMode::Rtp,
        CodecType::PCMA,
        recorder,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(false);

    let g729_pt = CodecType::G729.payload_type();

    // A speaks for one second (PCMA listener on B receives it transcoded).
    let fed_ab = transcode_voiced_duration(
        &h.test_a,
        CodecType::G729,
        &h.test_b,
        CodecType::PCMA,
        20,
        50,
        Some(20),
    )
    .await;
    assert_voiced_duration_preserved(1000, fed_ab, "A→B G729→PCMA");

    // B speaks for one second (transcoded to G729 on the way to A).
    let fed_ba = transcode_voiced_duration(
        &h.test_b,
        CodecType::PCMA,
        &h.test_a,
        CodecType::G729,
        20,
        50,
        Some(20),
    )
    .await;
    assert_voiced_duration_preserved(1000, fed_ba, "B→A PCMA→G729");

    // Let the recorder task flush, then inspect everything captured.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut decoder = audio_codec::create_decoder(CodecType::G729);
    let (mut ingress_voiced, mut egress_voiced) = (0usize, 0usize);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
    while tokio::time::Instant::now() < deadline {
        let mut item = match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            Ok(Some(item)) => item,
            _ => continue,
        };
        let direction = match item.leg {
            Some(0) => PacketDirection::Ingress,
            Some(1) => PacketDirection::Egress,
            leg => panic!("unexpected recording leg: {leg:?}"),
        };
        let pt = item
            .payload
            .get(1)
            .map(|value| value & 0x7f)
            .expect("captured item must contain an RTP header");
        assert_eq!(
            pt, g729_pt,
            "recorded stream must stay in the recorded leg's codec (G729)"
        );
        let payload = item.payload.split_off(12);
        let pcm = decoder.decode(&payload);
        if pcm.iter().any(|s| s.abs() > VOICED_SAMPLE_THRESHOLD) {
            match direction {
                PacketDirection::Ingress => ingress_voiced += 1,
                PacketDirection::Egress => egress_voiced += 1,
            }
        }
    }
    for (label, count) in [("ingress", ingress_voiced), ("egress", egress_voiced)] {
        // Wide enough for receiver-PLC / comfort-noise excursions under
        // parallel load, tight enough to catch halved (accumulator drop)
        // or doubled (duplication) captures.
        assert!(
            (30..=80).contains(&count),
            "A-leg {label} capture must be ≈1s (50×20ms voiced), got {count} frames"
        );
    }

    h.close();
    tokio::time::sleep(Duration::from_millis(80)).await;
}

/// Relay-to-hold must anchor after the newest sampling time, even when the
/// final arrival on the relay is an older packet from the same source.
#[tokio::test]
async fn relay_late_tail_does_not_rewind_paced_hold_clock() {
    use rustpbx_media::audio_source::ToneAudioSource;
    use rustrtc::rtp::{RtpHeader, RtpPacket};
    use std::sync::{Arc, Mutex};

    struct Capture {
        packets: Mutex<Vec<(RtpHeader, Vec<u8>)>>,
        changed: tokio::sync::Notify,
    }
    impl RtpObserver for Capture {
        fn on_ingress(&self, packet: &RtpPacket, _: std::net::SocketAddr) {
            self.packets
                .lock()
                .unwrap()
                .push((packet.header.clone(), packet.payload.to_vec()));
            self.changed.notify_one();
        }
    }

    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::PCMU,
        TransportMode::Rtp,
        CodecType::PCMU,
    )
    .await;
    h.auto_rebridge = false;
    let capture = Arc::new(Capture {
        packets: Mutex::new(Vec::new()),
        changed: tokio::sync::Notify::new(),
    });
    h.test_b.pc.add_observer(capture.clone());
    h.bridge_and_accept().await;
    h.assert_relay(true);
    let leg = h.mb.leg(LegSide::B).unwrap().clone();
    let output_ssrc = leg.outbound_audio_ssrc();

    let mut received = Vec::new();
    for (seq, timestamp, tag) in [(1, 10000, 0x11), (96, 25200, 0x22), (2, 10160, 0x33)] {
        h.test_a
            .pc
            .send_raw_rtp(RtpPacket::new(
                RtpHeader::new(0, seq, timestamp, 0x1234),
                vec![tag; 160],
            ))
            .await
            .unwrap();
        let header = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some((header, _)) =
                    capture
                        .packets
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|(header, payload)| {
                            header.ssrc == output_ssrc && payload == &vec![tag; 160]
                        })
                {
                    break header.clone();
                }
                capture.changed.notified().await;
            }
        })
        .await
        .expect("each raw relayed payload reaches the real UDP receiver");
        received.push(header);
    }
    assert_eq!(
        received[1].timestamp.wrapping_sub(received[0].timestamp),
        15200
    );
    assert_eq!(
        received[2].timestamp.wrapping_sub(received[0].timestamp),
        160,
        "initial rewrite fix keeps the late packet's real sampling time"
    );
    let high_water = received[1].timestamp;
    let count_before_hold = capture.packets.lock().unwrap().len();
    h.mb.unbridge().await.unwrap();
    leg.play_media(
        Box::new(ToneAudioSource::new(660, Duration::from_secs(1), 8000).unwrap()),
        true,
    )
    .await
    .unwrap();
    let resumed = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some((header, _)) = capture
                .packets
                .lock()
                .unwrap()
                .iter()
                .skip(count_before_hold)
                .find(|(header, _)| header.ssrc == output_ssrc)
            {
                break header.clone();
            }
            capture.changed.notified().await;
        }
    })
    .await
    .expect("paced hold output reaches the real UDP receiver");
    eprintln!(
        "relay currentTS={high_water} lateTS={} pacedTS={} seq={}->{}",
        received[2].timestamp,
        resumed.timestamp,
        received[2].sequence_number,
        resumed.sequence_number
    );
    h.close();
    assert_eq!(
        resumed.sequence_number,
        received[1].sequence_number.wrapping_add(1),
        "late arrivals must not rewind or reuse outgoing sequence numbers"
    );
    assert_eq!(
        resumed.timestamp.wrapping_sub(high_water),
        160,
        "relay-to-paced must anchor to the output high-water sampling time"
    );
}

/// Minimal looping tone source standing in for the hold-music file source.
struct TestHoldMusicSource {
    pos: usize,
}

impl rustpbx_media::audio_source::AudioSource for TestHoldMusicSource {
    fn read_samples(&mut self, buffer: &mut [i16]) -> usize {
        for (i, sample) in buffer.iter_mut().enumerate() {
            let t = (self.pos + i) as f32 / 8000.0;
            *sample = (4000.0 * (2.0 * std::f32::consts::PI * 500.0 * t).sin()) as i16;
        }
        self.pos += buffer.len();
        buffer.len()
    }
    fn sample_rate(&self) -> u32 {
        8000
    }
    fn channels(&self) -> u16 {
        1
    }
    fn has_data(&self) -> bool {
        true
    }
    fn reset(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Hold → unhold on a transcoded bridge must keep the audio intact.
///
/// Production incident 2026-11-13 (cluster call `c8935420…`): a G729↔PCMA
/// transcode bridge carried clean audio after call setup, but after the peer
/// placed the call on hold and resumed it the far end heard broadband noise.
/// The hold path detaches the bridge route (`unbridge` → both egresses go
/// silent, hold music takes over); the resume path rebuilds the route via
/// `bridge()`, which creates **fresh decoders** (`create_decoder`) that must
/// pick up both RTP streams **mid-stream** — the streams never stopped during
/// hold (each UA kept sending real frames, seq continuous).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hold_unhold_route_rebuild_keeps_transcoded_audio_intact() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::G729,
        TransportMode::Rtp,
        CodecType::PCMA,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(false);

    // Baseline: both directions carry the fed tone losslessly on the freshly
    // built transcode pipeline (matches the 25 s of clean audio the production
    // call carried between transfer and hold).
    let fed_ab = transcode_voiced_duration(
        &h.test_a,
        CodecType::G729,
        &h.test_b,
        CodecType::PCMA,
        20,
        50,
        Some(20),
    )
    .await;
    assert_voiced_duration_preserved(1000, fed_ab, "baseline A→B G729→PCMA");
    let fed_ba = transcode_voiced_duration(
        &h.test_b,
        CodecType::PCMA,
        &h.test_a,
        CodecType::G729,
        20,
        50,
        Some(20),
    )
    .await;
    assert_voiced_duration_preserved(1000, fed_ba, "baseline B→A PCMA→G729");

    // Hold: the session detaches the route (hold music takes the egress) —
    // but the UAs keep streaming real frames for the whole hold window, so
    // feed both directions while the route is down. Feed MORE frames than the
    // receiver track's ring holds (~100): the production hold lasted 2.7 s
    // (≈135 frames @20 ms) and overflowed the un-consumed ring, which is the
    // state the rebuilt pipeline inherits. The held leg also plays looping
    // hold music during this window (propagate_hold_to_leg's play_media),
    // so the egress history is relay→silence→media→transcode_peer.
    h.mb.unbridge().await.expect("unbridge");
    let held_leg = h.mb.leg(LegSide::A).expect("caller leg").clone();
    held_leg
        .play_media(Box::new(TestHoldMusicSource { pos: 0 }), true)
        .await
        .expect("hold music");
    let _hold_ab = transcode_voiced_duration(
        &h.test_a,
        CodecType::G729,
        &h.test_b,
        CodecType::PCMA,
        20,
        160,
        Some(20),
    )
    .await;
    let _hold_ba = transcode_voiced_duration(
        &h.test_b,
        CodecType::PCMA,
        &h.test_a,
        CodecType::G729,
        20,
        160,
        Some(20),
    )
    .await;
    held_leg.stop_playback().await.expect("stop hold music");

    // Resume: the session re-arms the route — fresh decoders attach to both
    // mid-stream flows.
    h.bridge_and_accept().await;

    // Post-resume audio must still be intact in both directions. The
    // production defect surfaced exactly here: broadband noise instead of the
    // peer's audio.
    let post_ab = transcode_voiced_duration(
        &h.test_a,
        CodecType::G729,
        &h.test_b,
        CodecType::PCMA,
        20,
        50,
        Some(20),
    )
    .await;
    assert_voiced_duration_preserved(1000, post_ab, "post-resume A→B G729→PCMA");
    let post_ba = transcode_voiced_duration(
        &h.test_b,
        CodecType::PCMA,
        &h.test_a,
        CodecType::G729,
        20,
        50,
        Some(20),
    )
    .await;
    assert_voiced_duration_preserved(1000, post_ba, "post-resume B→A PCMA→G729");
}

/// Acceptance scenario "保持再取回" is usually exercised more than once per
/// call — every cycle rebuilds the route, so each must stay clean.
/// The production caller was a WebRTC (DTLS-SRTP) leg; rerun the rebuild
/// sequence with a WebRTC leg A to cover the latching/jitter-buffer path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hold_unhold_rebuild_webrtc_leg_keeps_transcoded_audio_intact() {
    let mut h = TestMediaHarness::create(
        TransportMode::WebRtc,
        CodecType::G729,
        TransportMode::Rtp,
        CodecType::PCMA,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(false);

    let fed_ba = transcode_voiced_duration(
        &h.test_b,
        CodecType::PCMA,
        &h.test_a,
        CodecType::G729,
        20,
        50,
        Some(20),
    )
    .await;
    assert_voiced_duration_preserved(1000, fed_ba, "baseline B→A PCMA→G729 (webrtc)");

    h.mb.unbridge().await.expect("unbridge");
    let _hold_ba = transcode_voiced_duration(
        &h.test_b,
        CodecType::PCMA,
        &h.test_a,
        CodecType::G729,
        20,
        160,
        Some(20),
    )
    .await;
    h.bridge_and_accept().await;

    let post_ba = transcode_voiced_duration(
        &h.test_b,
        CodecType::PCMA,
        &h.test_a,
        CodecType::G729,
        20,
        50,
        Some(20),
    )
    .await;
    assert_voiced_duration_preserved(1000, post_ba, "post-resume B→A PCMA→G729 (webrtc)");
    let post_ab = transcode_voiced_duration(
        &h.test_a,
        CodecType::G729,
        &h.test_b,
        CodecType::PCMA,
        20,
        50,
        Some(20),
    )
    .await;
    assert_voiced_duration_preserved(1000, post_ab, "post-resume A→B G729→PCMA (webrtc)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_hold_unhold_cycles_keep_transcoded_audio_intact() {
    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::G729,
        TransportMode::Rtp,
        CodecType::PCMA,
    )
    .await;
    h.bridge_and_accept().await;

    for cycle in 0..2 {
        h.mb.unbridge().await.expect("unbridge");
        let _hold = transcode_voiced_duration(
            &h.test_a,
            CodecType::G729,
            &h.test_b,
            CodecType::PCMA,
            20,
            25,
            Some(20),
        )
        .await;
        h.bridge_and_accept().await;

        let post_ab = transcode_voiced_duration(
            &h.test_a,
            CodecType::G729,
            &h.test_b,
            CodecType::PCMA,
            20,
            50,
            Some(20),
        )
        .await;
        assert_voiced_duration_preserved(1000, post_ab, &format!("cycle{cycle} A→B"));
        let post_ba = transcode_voiced_duration(
            &h.test_b,
            CodecType::PCMA,
            &h.test_a,
            CodecType::G729,
            20,
            50,
            Some(20),
        )
        .await;
        assert_voiced_duration_preserved(1000, post_ba, &format!("cycle{cycle} B→A"));
    }
}


/// Network jitter (frames arriving AFTER the egress tick's deadline) must not
/// punch silent slots into the transcoded output: a late frame is decoded on
/// the next tick and carried by the accumulator, so the far end hears a
/// continuous tone. Production incident 2026-11-13 (G729↔PCMA calls heard
/// broadband noise after hold/resume under real-network jitter; localhost
/// tests never reproduced it because frames arrived with zero jitter).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn jittered_frame_arrival_keeps_transcode_output_gap_free() {
    use tokio::time::{Instant, sleep_until, timeout_at};

    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::G729,
        TransportMode::Rtp,
        CodecType::PCMA,
    )
    .await;
    h.bridge_and_accept().await;
    h.assert_relay(false);

    // Prime the pipeline with evenly-paced frames first.
    let _prime = transcode_voiced_duration(
        &h.test_b,
        CodecType::PCMA,
        &h.test_a,
        CodecType::G729,
        20,
        25,
        Some(20),
    )
    .await;

    // Drain the prime tail so it does not pollute the jitter-window stats.
    let drain_until = tokio::time::Instant::now() + Duration::from_millis(400);
    while tokio::time::Instant::now() < drain_until {
        match h.test_a.recv_audio(25).await {
            Some(_) => {}
            None => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }

    // Send at a 20 ms average cadence, with four 16 ms intervals and one
    // 36 ms interval per cycle. Absolute deadlines keep receive waits from
    // making the sender fall behind its RTP clock.
    let packet_ms = 20;
    let packet_count = 120;
    let codec_frame_ms = 10;
    let frames = encode_tone_frames(CodecType::PCMA, packet_ms, packet_count);
    assert_eq!(frames.len(), packet_count);
    let start = Instant::now();
    let receive_until = start + Duration::from_millis(packet_count as u64 * packet_ms + 300);
    let send = async {
        let mut send_at = start;
        let mut timestamp = 10_000u32;
        for (i, frame) in frames.into_iter().enumerate() {
            sleep_until(send_at).await;
            h.test_b.send_audio(frame, timestamp);
            timestamp = timestamp.wrapping_add(CodecType::PCMA.samplerate() * packet_ms as u32 / 1000);
            send_at += Duration::from_millis(if i % 5 == 4 { 36 } else { 16 });
        }
    };

    let receive = async {
        let mut decoder = audio_codec::create_decoder(CodecType::G729);
        let rate = CodecType::G729.samplerate();
        // G.729 uses 10 ms codec frames. Measure the 440 Hz component in
        // each one so that a single loud sample cannot hide a quiet frame.
        let codec_frame_samples = rate as usize * codec_frame_ms as usize / 1000;
        let tone_basis: Vec<_> = (0..codec_frame_samples)
            .map(|i| (std::f64::consts::TAU * 440.0 * i as f64 / f64::from(rate)).sin_cos())
            .collect();
        let mut has_tone = Vec::new();
        let mut previous_sequence: Option<u16> = None;
        while let Ok(received) = timeout_at(receive_until, h.test_a.recv_audio(50)).await {
            let Some(frame) = received else { continue };
            let sequence = frame.sequence_number.expect("RTP audio sequence number");
            if let Some(previous) = previous_sequence.replace(sequence) {
                assert_eq!(sequence, previous.wrapping_add(1), "RTP audio packet gap");
            }
            let pcm = decoder.decode(&frame.data);
            for chunk in pcm.chunks_exact(codec_frame_samples) {
                let (sin, cos) = chunk.iter().zip(&tone_basis).fold(
                    (0.0, 0.0),
                    |(sin_sum, cos_sum), (&sample, &(sin, cos))| {
                        let sample = f64::from(sample);
                        (sin_sum + sample * sin, cos_sum + sample * cos)
                    },
                );
                let amplitude = 2.0 * sin.hypot(cos) / codec_frame_samples as f64;
                has_tone.push(amplitude > f64::from(VOICED_SAMPLE_THRESHOLD));
            }
        }
        has_tone
    };
    let ((), has_tone) = tokio::join!(send, receive);

    // The drain catches buffered tone after the last send. Count gaps only
    // inside the tone, and check its recovered duration independently.
    let first = has_tone.iter().position(|&tone| tone).expect("received tone");
    let last = has_tone.iter().rposition(|&tone| tone).unwrap();
    let active = &has_tone[first..=last];
    let tone_frames = active.iter().filter(|&&tone| tone).count();
    let expected_tone_frames = packet_count * (packet_ms / codec_frame_ms) as usize;
    assert!(
        tone_frames * 100 >= active.len() * 95,
        "jittered feed produced {tone_frames}/{} tone frames during active audio",
        active.len(),
    );
    assert!(
        tone_frames * 100 >= expected_tone_frames * 95,
        "jittered feed recovered {tone_frames}/{expected_tone_frames} tone frames",
    );
}

/// Feedback addresses the producer's SSRC and sequence space, not the relay's.
#[tokio::test]
async fn video_feedback_translates_nack_gaps_and_keyframe_targets() {
    use rustrtc::rtp::{
        FirRequest, FullIntraRequest, GenericNack, PictureLossIndication,
        RtcpPacket, RtpHeader, RtpPacket,
    };
    let mut h = create_video_harness(
        TransportMode::Rtp, TransportMode::Rtp, h264_caps(96), h264_caps(110),
    ).await;
    let video_sender = |pc: &PeerConnection| pc.get_transceivers().into_iter()
        .find(|t| t.kind() == rustrtc::MediaKind::Video).unwrap().sender().unwrap();
    let upstream = video_sender(&h.test_a.pc);
    let downstream = video_sender(&h.test_b.pc);
    let mut feedback = upstream.subscribe_rtcp();
    let mut received = Vec::new();
    // Start on a higher SSRC to ensure feedback still reaches the active
    // producer even though the tap remembers the previous source for this PT.
    for (ssrc, seq) in [(u32::MAX, 9), (upstream.ssrc(), 10), (upstream.ssrc(), 12)] {
        let mut header = RtpHeader::new(96, seq, 9000 + u32::from(seq - 9) * 3600, ssrc);
        header.marker = true;
        upstream.transport().unwrap().send_rtp(
            RtpPacket::new(header, vec![0x65, 1, 2, 3]),
        ).await.unwrap();
        let frame = h.test_b.recv_video(2000).await.expect("relayed video");
        received.push(frame);
    }
    let first = received[1].raw_packet.as_ref().unwrap().header.clone();
    let last = received[2].raw_packet.as_ref().unwrap().header.clone();
    assert_eq!(last.sequence_number, first.sequence_number.wrapping_add(2));
    downstream.transport().unwrap().send_rtcp(&[
        RtcpPacket::GenericNack(GenericNack {
            sender_ssrc: downstream.ssrc(), media_ssrc: first.ssrc,
            lost_packets: vec![first.sequence_number.wrapping_add(1), last.sequence_number.wrapping_add(1000)],
        }),
        RtcpPacket::PictureLossIndication(PictureLossIndication {
            sender_ssrc: downstream.ssrc(), media_ssrc: first.ssrc,
        }),
        RtcpPacket::FullIntraRequest(FullIntraRequest {
            sender_ssrc: downstream.ssrc(),
            requests: vec![FirRequest { ssrc: first.ssrc, sequence_number: 55 }],
        }),
    ]).await.unwrap();
    let mut seen = [false; 3];
    tokio::time::timeout(Duration::from_secs(2), async {
        while seen != [true; 3] {
            match feedback.recv().await.unwrap() {
                RtcpPacket::GenericNack(nack) => {
                    assert_eq!(nack.media_ssrc, upstream.ssrc());
                    assert_eq!(nack.lost_packets, vec![11], "lost upstream packet must be reverse-mapped; unknown numbers omitted");
                    seen[0] = true;
                }
                RtcpPacket::PictureLossIndication(pli) => {
                    assert_eq!(pli.media_ssrc, upstream.ssrc());
                    seen[1] = true;
                }
                RtcpPacket::FullIntraRequest(fir) => {
                    assert_eq!(fir.requests.len(), 1);
                    assert_eq!(fir.requests[0].ssrc, upstream.ssrc());
                    assert_eq!(fir.requests[0].sequence_number, 55);
                    seen[2] = true;
                }
                _ => {}
            }
        }
    }).await.expect("translated feedback reaches original producer");
    h.close();
}

#[tokio::test]
async fn video_relay_translates_rtx_repairs_between_negotiated_streams() {
    use rustrtc::rtp::{GenericNack, RtcpPacket, RtpHeader, RtpPacket};
    use rustrtc::rtx::{RtxSenderConfig, decode_osn, wrap_rtx_packet};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    struct Capture {
        primary_pt: u8,
        repair_pt: u8,
        packets: mpsc::UnboundedSender<RtpPacket>,
    }

    impl RtpObserver for Capture {
        fn on_ingress(&self, packet: &RtpPacket, _: std::net::SocketAddr) {
            if [self.primary_pt, self.repair_pt].contains(&packet.header.payload_type) {
                let _ = self.packets.send(packet.clone());
            }
        }
    }

    for (transport_a, transport_b) in [
        (TransportMode::WebRtc, TransportMode::Rtp),
        (TransportMode::WebRtc, TransportMode::WebRtc),
        (TransportMode::Rtp, TransportMode::Rtp),
    ] {
        let mut caps_a = h264_caps(96);
        caps_a[0].rtx_payload_type = Some(97);
        caps_a[0].rtcp_fbs.push("nack".into());
        let mut caps_b = h264_caps(110);
        caps_b[0].rtx_payload_type = Some(111);
        caps_b[0].rtcp_fbs.push("nack".into());
        let mut h = create_video_harness(transport_a, transport_b, caps_a, caps_b).await;
        h.assert_relay(true);

        for (source, target, target_side, src_pt, src_rtx_pt, dst_pt, dst_rtx_pt) in [
            (&h.test_a, &h.test_b, LegSide::B, 96, 97, 110, 111),
            (&h.test_b, &h.test_a, LegSide::A, 110, 111, 96, 97),
        ] {
            let video = |pc: &PeerConnection| {
                pc.get_transceivers()
                    .into_iter()
                    .find(|transceiver| transceiver.kind() == rustrtc::MediaKind::Video)
                    .unwrap()
            };
            let source_video = video(&source.pc);
            let source_sender = source_video.sender().unwrap();
            let target_sender = video(&target.pc).sender().unwrap();
            let source_transport = source_sender.transport().unwrap();
            let target_transport = target_sender.transport().unwrap();
            let target_leg = h.mb.leg(target_side).unwrap();
            let target_video = video(target_leg.pc());
            let target_primary_ssrc = target_video.sender().unwrap().ssrc();
            let target_rtx_ssrc = target_video.sender_rtx_ssrc().unwrap();
            let source_rtx = RtxSenderConfig {
                rtx_ssrc: source_video.sender_rtx_ssrc().unwrap(),
                rtx_payload_type: src_rtx_pt,
            };
            let (capture, mut received) = mpsc::unbounded_channel();
            target.pc.add_observer(Arc::new(Capture {
                primary_pt: dst_pt,
                repair_pt: dst_rtx_pt,
                packets: capture,
            }));
            let mut upstream_feedback = source_sender.subscribe_rtcp();
            let mut primary = Vec::new();
            let packet = |seq: u16| {
                let mut header = RtpHeader::new(
                    src_pt,
                    seq,
                    9_000 + u32::from(seq - 100) * 3_600,
                    source_sender.ssrc(),
                );
                header.marker = true;
                RtpPacket::new(header, vec![0x65, 1, 2, seq as u8])
            };
            for seq in [100, 102, 104] {
                source_transport.send_rtp(packet(seq)).await.unwrap();
                let received = tokio::time::timeout(Duration::from_secs(2), received.recv())
                    .await
                    .expect("primary crosses the relay")
                    .unwrap();
                assert_eq!(received.header.payload_type, dst_pt);
                assert_eq!(received.header.ssrc, target_primary_ssrc);
                primary.push(received.header);
            }

            let start = primary[0].sequence_number;
            assert_eq!(primary[2].sequence_number, start.wrapping_add(4));
            target_transport
                .send_rtcp(&[RtcpPacket::GenericNack(GenericNack {
                    sender_ssrc: target_sender.ssrc(),
                    media_ssrc: target_primary_ssrc,
                    lost_packets: vec![start.wrapping_add(1), start.wrapping_add(3)],
                })])
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let RtcpPacket::GenericNack(nack) = upstream_feedback.recv().await.unwrap()
                        && nack.lost_packets == [101, 103]
                    {
                        assert_eq!(nack.media_ssrc, source_sender.ssrc());
                        break;
                    }
                }
            })
            .await
            .expect("NACK is translated into the original sequence space");

            let mut repair_sequences = Vec::new();
            for (original, repair_seq) in [(101, 50), (103, 53)] {
                let repair = wrap_rtx_packet(&packet(original), &source_rtx, repair_seq);
                source_transport.send_rtp(repair).await.unwrap();
                let received = tokio::time::timeout(Duration::from_secs(2), received.recv())
                    .await
                    .expect("RTX crosses the relay")
                    .unwrap();
                assert_eq!(received.header.payload_type, dst_rtx_pt);
                assert_eq!(received.header.ssrc, target_rtx_ssrc);
                assert_eq!(
                    decode_osn(&received.payload),
                    Some(start.wrapping_add(original - 100))
                );
                assert_eq!(
                    received.header.timestamp,
                    primary[0].timestamp.wrapping_add(u32::from(original - 100) * 3_600)
                );
                assert!(received.header.marker);
                assert_eq!(&received.payload[2..], packet(original).payload.as_ref());
                repair_sequences.push(received.header.sequence_number);
            }
            assert_eq!(repair_sequences[1], repair_sequences[0].wrapping_add(1));
            source_transport.send_rtp(packet(105)).await.unwrap();
            let next = tokio::time::timeout(Duration::from_secs(2), received.recv())
                .await
                .expect("primary relay remains active after RTX")
                .unwrap();
            assert_eq!(next.header.sequence_number, start.wrapping_add(5));
            assert_eq!(next.header.timestamp, primary[0].timestamp.wrapping_add(5 * 3_600));
        }
        h.close();
    }
}

/// End-to-end MediaBridge transcode (G.729 + DTMF 101 ↔ PCMU + DTMF 101) under
/// DTX:
/// - G.729 speech → 22-byte speech+SID → standalone 2-byte SIDs → 4-byte RFC 3389
///   PT 13 Comfort Noise → real PT 101 DTMF → resumed G.729 speech.
/// - Verifies PT 13 CN (4 bytes) never spoofs PT 101 DTMF on leg B, real PT 101
///   DTMF still relays, and leg B receives clean digital silence during DTX.
#[tokio::test]
async fn transcode_g729_dtx_and_cn_do_not_spoof_dtmf_or_leak_cng() {
    use rustrtc::rtp::{RtpHeader, RtpPacket};

    let g729 = MediaNegotiator::codec_info_for_type(CodecType::G729);
    let pcmu = MediaNegotiator::codec_info_for_type(CodecType::PCMU);
    let dtmf = CodecInfo {
        payload_type: 101,
        codec: CodecType::TelephoneEvent,
        clock_rate: 8000,
        channels: 1,
        fmtp: Some("0-16".into()),
    };
    let caps_for = |audio: &CodecInfo| {
        let mut caps = rustrtc::config::MediaCapabilities::default();
        caps.audio = vec![
            audio.to_audio_capability().unwrap(),
            dtmf.to_audio_capability().unwrap(),
        ];
        caps
    };

    let mut cfg_a = rtc_config(TransportMode::Rtp, &g729);
    cfg_a.media_capabilities = Some(caps_for(&g729));
    let mut cfg_b = rtc_config(TransportMode::Rtp, &pcmu);
    cfg_b.media_capabilities = Some(caps_for(&pcmu));

    // Disable comfort noise on leg B so DTX silence is exact PCMU digital silence (0xFF).
    let leg_a = LegInner::from_rtc_config(
        "a",
        cfg_a,
        vec![g729.clone(), dtmf.clone()],
        false,
        -35.0,
        None,
        None,
    )
    .unwrap();
    let leg_b = LegInner::from_rtc_config(
        "b",
        cfg_b,
        vec![pcmu.clone(), dtmf.clone()],
        false,
        -35.0,
        None,
        None,
    )
    .unwrap();

    let test_a = TestPeer::with_caps(TransportMode::Rtp, g729.clone(), caps_for(&g729));
    let test_b = TestPeer::with_caps(TransportMode::Rtp, pcmu.clone(), caps_for(&pcmu));
    negotiate(&test_a, &leg_a).await;
    negotiate(&test_b, &leg_b).await;

    let mut mb = MediaBridge::new("transcode-dtx-e2e");
    mb.replace_leg(LegSide::A, leg_a).await;
    mb.replace_leg(LegSide::B, leg_b).await;
    mb.accept(LegSide::A).await;
    mb.accept(LegSide::B).await;
    assert!(!mb.leg(LegSide::B).unwrap().egress_is_relay());

    let pcmu_silence: Vec<u8> = audio_codec::create_encoder(CodecType::PCMU).encode(&vec![0i16; 160]);
    let tone: Vec<i16> = (0..160)
        .map(|i| ((i as f32 * 440.0 * std::f32::consts::TAU / 8000.0).sin() * 12_000.0) as i16)
        .collect();
    let g729_speech = audio_codec::create_encoder(CodecType::G729).encode(&tone);
    assert_eq!(g729_speech.len(), 20);
    let mut g729_mixed = g729_speech.clone();
    g729_mixed.extend_from_slice(&[0x12, 0x34]);

    let ssrc = test_a
        .pc
        .get_transceivers()
        .into_iter()
        .find(|t| t.kind() == rustrtc::MediaKind::Audio)
        .and_then(|t| t.sender())
        .unwrap()
        .ssrc();
    let send_raw = |pt: u8, seq: u16, ts: u32, payload: Vec<u8>| {
        let pc = test_a.pc.clone();
        async move {
            pc.send_raw_rtp(RtpPacket::new(RtpHeader::new(pt, seq, ts, ssrc), payload))
                .await
                .unwrap();
        }
    };

    // 1. Send 3 speech packets + 22 B mixed speech+SID to prime, arm, and enter DTX.
    send_raw(18, 1, 160, g729_speech.clone()).await;
    send_raw(18, 2, 320, g729_speech.clone()).await;
    send_raw(18, 3, 480, g729_speech.clone()).await;
    send_raw(18, 4, 640, g729_mixed).await;

    // 2. Send standalone 2 B SIDs and a 4-byte RFC 3389 PT 13 CN packet (event-like
    //    byte 0 = 5, length = 4) that previously spoofed PT 101 DTMF digit '5'.
    tokio::time::sleep(Duration::from_millis(60)).await;
    send_raw(18, 5, 1120, vec![0x12, 0x34]).await;
    send_raw(13, 6, 1280, vec![5, 0x8a, 0x00, 0xA0]).await;
    send_raw(18, 7, 1440, vec![0x12, 0x34]).await;

    // Wait for transcoded speech and subsequent DTX silence on leg B; assert
    // zero spoofed PT 101 packets before we send a real digit.
    let mut saw_speech = false;
    let mut consecutive_silence = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && !(saw_speech && consecutive_silence >= 4) {
        if let Some(frame) = test_b.recv_audio(150).await {
            assert_eq!(
                frame.payload_type,
                Some(0),
                "PT 13 CN must never be emitted as PT 101 DTMF; got PT {:?}",
                frame.payload_type
            );
            if frame.data.as_ref() == pcmu_silence.as_slice() {
                if saw_speech {
                    consecutive_silence += 1;
                }
            } else {
                saw_speech = true;
                consecutive_silence = 0;
            }
        }
    }
    assert!(saw_speech, "leg B must receive transcoded G.729 speech");
    assert!(
        consecutive_silence >= 4,
        "leg B must receive clean digital silence during G.729B/CN DTX, got {consecutive_silence}"
    );

    // 3. Real negotiated PT 101 DTMF still crosses transcode cleanly.
    send_raw(101, 8, 2400, vec![7, 0x8a, 0x00, 0xA0]).await;
    let mut saw_real_dtmf = false;
    let dtmf_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < dtmf_deadline {
        if let Some(frame) = test_b.recv_audio(150).await
            && frame.payload_type == Some(101)
            && frame.data.first() == Some(&7)
        {
            saw_real_dtmf = true;
            break;
        }
    }
    assert!(saw_real_dtmf, "negotiated PT 101 DTMF must still relay across transcode");

    mb.close();
}

/// Pure relay (`RewriteRelay`) with mismatched voice PTs (Opus PT 111 ↔ PT 96)
/// and shared DTMF PT (101):
/// - Voice & Opus DTX packets on PT 111 must be rewritten to PT 96.
/// - RFC 3389 PT 13 Comfort Noise must stay PT 13 (never rewritten to PT 96).
/// - Shared PT 101 DTMF must stay PT 101 (never rewritten to PT 96).
#[tokio::test]
async fn relay_mismatched_voice_pt_preserves_pt13_cn_and_same_pt_dtmf() {
    use rustrtc::rtp::{RtpHeader, RtpPacket};

    #[derive(Default)]
    struct WireCapture(std::sync::Mutex<Vec<(u8, Vec<u8>)>>);
    impl RtpObserver for WireCapture {
        fn on_ingress(&self, packet: &RtpPacket, _src: std::net::SocketAddr) {
            self.0
                .lock()
                .unwrap()
                .push((packet.header.payload_type, packet.payload.to_vec()));
        }
    }

    let opus_a = CodecInfo {
        payload_type: 111,
        codec: CodecType::Opus,
        clock_rate: 48_000,
        channels: 2,
        fmtp: Some("minptime=10;useinbandfec=1".into()),
    };
    let opus_b = CodecInfo {
        payload_type: 96,
        codec: CodecType::Opus,
        clock_rate: 48_000,
        channels: 2,
        fmtp: Some("minptime=10;useinbandfec=1".into()),
    };
    let dtmf = CodecInfo {
        payload_type: 101,
        codec: CodecType::TelephoneEvent,
        clock_rate: 48_000,
        channels: 1,
        fmtp: Some("0-16".into()),
    };
    let caps_for = |audio: &CodecInfo| {
        let mut caps = rustrtc::config::MediaCapabilities::default();
        caps.audio = vec![
            audio.to_audio_capability().unwrap(),
            dtmf.to_audio_capability().unwrap(),
        ];
        caps
    };

    let mut cfg_a = rtc_config(TransportMode::Rtp, &opus_a);
    cfg_a.media_capabilities = Some(caps_for(&opus_a));
    let mut cfg_b = rtc_config(TransportMode::Rtp, &opus_b);
    cfg_b.media_capabilities = Some(caps_for(&opus_b));

    let leg_a = LegInner::from_rtc_config("a", cfg_a, vec![opus_a.clone(), dtmf.clone()], false, -35.0, None, None).unwrap();
    let leg_b = LegInner::from_rtc_config("b", cfg_b, vec![opus_b.clone(), dtmf.clone()], false, -35.0, None, None).unwrap();
    let test_a = TestPeer::with_caps(TransportMode::Rtp, opus_a.clone(), caps_for(&opus_a));
    let test_b = TestPeer::with_caps(TransportMode::Rtp, opus_b.clone(), caps_for(&opus_b));
    let capture_b = std::sync::Arc::new(WireCapture::default());
    test_b.pc.add_observer(capture_b.clone());

    negotiate(&test_a, &leg_a).await;
    negotiate(&test_b, &leg_b).await;

    let mut mb = MediaBridge::new("relay-pt-preserve");
    mb.replace_leg(LegSide::A, leg_a).await;
    mb.replace_leg(LegSide::B, leg_b).await;
    mb.accept(LegSide::A).await;
    mb.accept(LegSide::B).await;
    assert!(mb.leg(LegSide::B).unwrap().egress_is_relay());

    let ssrc = test_a
        .pc
        .get_transceivers()
        .into_iter()
        .find(|t| t.kind() == rustrtc::MediaKind::Audio)
        .and_then(|t| t.sender())
        .unwrap()
        .ssrc();
    let speech = audio_codec::create_encoder(CodecType::Opus).encode(&vec![1000i16; 960]);
    let dtx_marker = vec![0xF8];
    let cn_payload = vec![40u8, 0x10, 0x20, 0x30];
    let dtmf_payload = vec![5u8, 0x8a, 0x00, 0xA0];

    for (seq, ts, pt, payload) in [
        (1u16, 960u32, 111u8, speech.clone()),
        (2, 1920, 111, dtx_marker.clone()),
        (3, 2880, 13, cn_payload.clone()),
        (4, 3840, 101, dtmf_payload.clone()),
    ] {
        test_a
            .pc
            .send_raw_rtp(RtpPacket::new(RtpHeader::new(pt, seq, ts, ssrc), payload))
            .await
            .unwrap();
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if capture_b.0.lock().unwrap().len() >= 4 || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let received = capture_b.0.lock().unwrap().clone();
    assert!(
        received.contains(&(96, speech)),
        "Opus speech PT 111 must rewrite to PT 96; got {:?}",
        received.iter().map(|(pt, p)| (*pt, p.len())).collect::<Vec<_>>()
    );
    assert!(
        received.contains(&(96, dtx_marker)),
        "Opus DTX PT 111 must rewrite to PT 96"
    );
    assert!(
        received.contains(&(13, cn_payload)),
        "RFC 3389 PT 13 CN must stay PT 13, never rewritten to PT 96; got {:?}",
        received.iter().map(|(pt, p)| (*pt, p.len())).collect::<Vec<_>>()
    );
    assert!(
        received.contains(&(101, dtmf_payload)),
        "shared PT 101 DTMF must stay PT 101, never rewritten to PT 96; got {:?}",
        received.iter().map(|(pt, p)| (*pt, p.len())).collect::<Vec<_>>()
    );

    mb.close();
}

/// G.729 Annex B mismatch (`annexb=yes` / omitted on Leg A vs `annexb=no` on
/// Leg B):
/// - `MediaBridge` must fall back to transcoding rather than forwarding raw
///   2-byte Annex B SID frames into an `annexb=no` decoder.
/// - Every G.729 packet reaching Leg B must be a pure multiple of 10 bytes
///   (zero 2-byte or `10*N + 2` SID frames).
/// - When both legs agree on `annexb=no`, `MediaBridge` stays on pure relay.
#[tokio::test]
async fn g729_annexb_mismatch_transcodes_and_strips_sid_while_matching_relays() {
    use rustrtc::rtp::{RtpHeader, RtpPacket};

    let g729_yes = CodecInfo {
        payload_type: 18,
        codec: CodecType::G729,
        clock_rate: 8000,
        channels: 1,
        fmtp: None, // RFC 3551 default: annexb=yes
    };
    let g729_no = CodecInfo {
        payload_type: 18,
        codec: CodecType::G729,
        clock_rate: 8000,
        channels: 1,
        fmtp: Some("annexb=no".into()),
    };
    let mk_leg_and_peer = |name: &str, codec: &CodecInfo| {
        let cfg = rtc_config(TransportMode::Rtp, codec);
        let leg = LegInner::from_rtc_config(name, cfg, vec![codec.clone()], false, -35.0, None, None).unwrap();
        let peer = TestPeer::new(TransportMode::Rtp, codec.clone());
        (leg, peer)
    };

    // Part 1: Matching `annexb=no` on both legs -> pure relay (`RewriteRelay`).
    {
        let (leg_a, test_a) = mk_leg_and_peer("a-match", &g729_no);
        let (leg_b, test_b) = mk_leg_and_peer("b-match", &g729_no);
        negotiate(&test_a, &leg_a).await;
        negotiate(&test_b, &leg_b).await;
        let mut mb = MediaBridge::new("g729-annexb-match");
        mb.replace_leg(LegSide::A, leg_a).await;
        mb.replace_leg(LegSide::B, leg_b).await;
        mb.accept(LegSide::A).await;
        mb.accept(LegSide::B).await;
        assert!(
            mb.leg(LegSide::B).unwrap().egress_is_relay(),
            "matching G.729 annexb=no on both legs must stay on pure relay"
        );
        mb.close();
    }

    // Part 2: Mismatched `annexb=yes` (A) vs `annexb=no` (B) -> TranscodePeer
    // strips 2-byte SID frames and emits pure 10-byte-aligned G.729A frames.
    let (leg_a, test_a) = mk_leg_and_peer("a-yes", &g729_yes);
    let (leg_b, test_b) = mk_leg_and_peer("b-no", &g729_no);
    negotiate(&test_a, &leg_a).await;
    negotiate(&test_b, &leg_b).await;

    let mut mb = MediaBridge::new("g729-annexb-mismatch");
    mb.replace_leg(LegSide::A, leg_a).await;
    mb.replace_leg(LegSide::B, leg_b).await;
    mb.accept(LegSide::A).await;
    mb.accept(LegSide::B).await;
    assert!(
        !mb.leg(LegSide::B).unwrap().egress_is_relay(),
        "G.729 annexb=yes vs annexb=no must fall back to transcoding"
    );

    let ssrc = test_a
        .pc
        .get_transceivers()
        .into_iter()
        .find(|t| t.kind() == rustrtc::MediaKind::Audio)
        .and_then(|t| t.sender())
        .unwrap()
        .ssrc();
    let mut enc = audio_codec::create_encoder(CodecType::G729);
    let tone: Vec<i16> = (0..160)
        .map(|i| ((i as f32 * 440.0 * std::f32::consts::TAU / 8000.0).sin() * 12_000.0) as i16)
        .collect();
    let speech = enc.encode(&tone);
    let mut mixed_22 = speech.clone();
    mixed_22.extend_from_slice(&[0x12, 0x34]);

    for (seq, ts, payload) in [
        (1u16, 160u32, speech.clone()),
        (2, 320, speech.clone()),
        (3, 480, mixed_22),
        (4, 640, vec![0x12, 0x34]),
        (5, 800, vec![0x12, 0x34]),
    ] {
        test_a
            .pc
            .send_raw_rtp(RtpPacket::new(RtpHeader::new(18, seq, ts, ssrc), payload))
            .await
            .unwrap();
    }

    let mut received_frames = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && received_frames < 5 {
        if let Some(frame) = test_b.recv_audio(150).await {
            assert_eq!(frame.payload_type, Some(18));
            assert!(
                !frame.data.is_empty() && frame.data.len() % 10 == 0,
                "annexb=no peer must only receive 10*N-byte G.729A frames, never SID; got {} bytes",
                frame.data.len()
            );
            received_frames += 1;
        }
    }
    assert!(received_frames >= 5, "expected >= 5 transcoded G.729A frames, got {received_frames}");

    mb.close();
}

/// A local prompt replaces only the selected listener's audio. The same
/// leg must still send its microphone to the opposite listener.
#[tokio::test]
async fn single_side_prompt_excludes_peer_audio_and_keeps_reverse_relay() {
    use rustrtc::rtp::{RtpHeader, RtpPacket};

    let (recorder, mut recorded) = recorder_capture("single-side-prompt");
    let mut h = TestMediaHarness::create_with_recorder(
        TransportMode::Rtp, CodecType::PCMU, TransportMode::Rtp, CodecType::PCMU, recorder,
    ).await;
    h.auto_rebridge = false;
    h.bridge_and_accept().await;
    let mut caller = observe_wire_packets(&h.test_a);
    let mut callee = observe_wire_packets(&h.test_b);
    let mut last_prompt = None;
    for phase in 0..3u16 {
        let tag = 0x22 + phase as u8;
        // A source can keep advancing its own clock throughout a long announcement.
        let source_frame = if phase == 2 { 10_000 } else { phase };
        let speech = |ssrc, tag| RtpPacket::new(
            RtpHeader::new(0, 100 + source_frame, 16000 + u32::from(source_frame) * 160, ssrc),
            vec![tag; 160],
        );
        let playback = if phase == 1 {
            Some(h.mb.play_side_only(LegSide::A, Box::new(TestHoldMusicSource { pos: 0 }), true)
                .await.unwrap())
        } else {
            None
        };
        h.test_b.pc.send_raw_rtp(speech(222, tag)).await.unwrap();
        if playback.is_some() {
            // All packets routed to this audio output must yield to the prompt,
            // including an alternate PT arriving on the same RTP socket.
            let mut alternate = speech(222, tag);
            alternate.header.payload_type = 8;
            alternate.header.sequence_number += 1;
            h.test_b.pc.send_raw_rtp(alternate).await.unwrap();
        }
        h.test_a.pc.send_raw_rtp(speech(111, tag + 100)).await.unwrap();
        if let Some(playback) = playback {
            // Capture several prompt packets, and reject any fresh microphone
            // packet mixed into their SSRC.
            let local_ssrc = h.mb.leg(LegSide::A).unwrap().outbound_audio_ssrc();
            for _ in 0..4 {
                let packet = next_wire_packet(&mut caller, |p| p.header.ssrc == local_ssrc).await;
                assert_ne!(packet.payload.as_ref(), &[tag; 160], "callee speech leaked into caller prompt");
                assert!(packet.payload.windows(2).any(|w| w[0] != w[1]), "caller must hear the tone");
                last_prompt = Some(packet.header);
            }
            next_wire_packet(&mut callee, |p| p.payload.as_ref() == [tag + 100; 160]).await;
            h.mb.stop_play(LegSide::A).await.unwrap();
            assert!(playback.done.await.unwrap().interrupted);
            h.mb.resume().await.unwrap();
        } else {
            let resumed = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let packet = caller.recv().await.expect("caller remains connected");
                    if packet.payload.as_ref() == [tag; 160] {
                        break packet;
                    }
                    if phase == 2 {
                        last_prompt = Some(packet.header);
                    }
                }
            }).await.unwrap_or_else(|_| panic!("relay reaches the caller (phase {phase})"));
            if let Some(last) = last_prompt.take() {
                assert_eq!(resumed.header.ssrc, last.ssrc);
                assert_eq!(resumed.header.sequence_number, last.sequence_number.wrapping_add(1));
                assert_eq!(resumed.header.timestamp, last.timestamp.wrapping_add(160));
            }
            next_wire_packet(&mut callee, |p| p.payload.as_ref() == [tag + 100; 160]).await;
        }
    }
    // On a held call a second prompt must leave the first listener's
    // existing music running. The 500 Hz source repeats every 16 samples.
    let held = h.mb.play_side_only(LegSide::B, Box::new(TestHoldMusicSource { pos: 0 }), true).await.unwrap();
    let music = next_wire_packet(&mut callee, |p| p.payload.windows(2).any(|w| w[0] != w[1])).await.payload;
    let tone = rustpbx_media::audio_source::ToneAudioSource::new(880, Duration::from_secs(1), 8000).unwrap();
    let _prompt = h.mb.play_side_only(LegSide::A, Box::new(tone), true).await.unwrap();
    next_wire_packet(&mut caller, |p| p.payload != music && p.payload.windows(2).any(|w| w[0] != w[1])).await;
    for _ in 0..3 {
        let next = callee.recv().await.expect("MOH continues while the other leg plays");
        assert_eq!(next.payload, music);
    }
    h.mb.stop_play(LegSide::B).await.unwrap();
    assert!(held.done.await.unwrap().interrupted);

    let mut prompt_recorded = false;
    let mut mic_recorded = false;
    while let Ok(item) = recorded.try_recv() {
        let rtp = RtpPacket::parse(&item.payload).expect("recording contains the wire packet");
        if item.leg == Some(1) {
            assert_ne!(rtp.payload.as_ref(), &[0x23; 160], "recording leaked suppressed speech");
            prompt_recorded |= rtp.payload.windows(2).any(|w| w[0] != w[1]);
        }
        mic_recorded |= item.leg == Some(0) && rtp.payload.as_ref() == [0x23 + 100; 160];
    }
    assert!(prompt_recorded && mic_recorded);
    h.close();
}

#[tokio::test]
async fn single_side_prompt_keeps_ivr_digits_local_and_reverse_digits_live() {
    use rustrtc::rtp::{RtpHeader, RtpPacket};

    let (a, alice) = audio_event_peer("caller", 18, 101);
    let (b, bob) = audio_event_peer("callee", 98, 110);
    negotiate(&alice, &a).await;
    negotiate(&bob, &b).await;
    let mut caller = observe_wire_packets(&alice);
    let mut callee = observe_wire_packets(&bob);
    let mut bridge = MediaBridge::new("single-side-digits");
    bridge.replace_leg(LegSide::A, a).await;
    bridge.replace_leg(LegSide::B, b).await;
    bridge.accept(LegSide::A).await;
    bridge.accept(LegSide::B).await;
    let _playback = bridge.play_side_only(LegSide::A, Box::new(TestHoldMusicSource { pos: 0 }), true).await.unwrap();
    let mut digits = bridge.dtmf_bus();
    for (peer, pt, digit) in [(&bob, 110, 7), (&alice, 101, 4)] {
        let packet = RtpPacket::new(RtpHeader::new(pt, 500, 8000, 1234), vec![digit, 0x80, 0, 160]);
        peer.pc.send_raw_rtp(packet).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while digits.recv().await.unwrap().0.as_str() != "callee" {}
    }).await.expect("the suppressed event remains available to the local IVR");
    next_wire_packet(&mut callee, |p| p.header.payload_type == 110 && p.payload[0] == 4).await;
    for _ in 0..4 {
        let packet = tokio::time::timeout(Duration::from_secs(2), caller.recv()).await.unwrap().unwrap();
        assert_ne!(packet.header.payload_type, 101, "remote telephone-event leaked into prompt");
    }
    bridge.close();
    alice.pc.close();
    bob.pc.close();
}


type WirePackets = tokio::sync::mpsc::UnboundedReceiver<rustrtc::rtp::RtpPacket>;

fn observe_wire_packets(peer: &TestPeer) -> WirePackets {
    struct Capture(tokio::sync::mpsc::UnboundedSender<rustrtc::rtp::RtpPacket>);
    impl RtpObserver for Capture {
        fn on_ingress(&self, packet: &rustrtc::rtp::RtpPacket, _: std::net::SocketAddr) {
            let _ = self.0.send(packet.clone());
        }
    }
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    peer.pc.add_observer(std::sync::Arc::new(Capture(tx)));
    rx
}

async fn next_wire_packet(
    rx: &mut WirePackets,
    predicate: impl Fn(&rustrtc::rtp::RtpPacket) -> bool,
) -> rustrtc::rtp::RtpPacket {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let packet = rx.recv().await.expect("receiver still open");
            if predicate(&packet) {
                return packet;
            }
        }
    })
    .await
    .expect("expected RTP packet at receiving peer")
}

async fn assert_wire_nack(
    sender: &rustrtc::peer_connection::RtpSender,
    media_ssrc: u32,
    lost_packets: Vec<u16>,
    rx: &mut tokio::sync::mpsc::Receiver<Vec<rustrtc::rtp::RtcpPacket>>,
    expected: &[(u32, &[u16])],
) {
    use rustrtc::rtp::{GenericNack, RtcpPacket};
    use std::collections::BTreeMap;
    sender
        .transport()
        .unwrap()
        .send_rtcp(&[RtcpPacket::GenericNack(GenericNack {
            sender_ssrc: sender.ssrc(),
            media_ssrc,
            lost_packets,
        })])
        .await
        .unwrap();
    let expected: BTreeMap<_, _> = expected
        .iter()
        .map(|(ssrc, pids)| (*ssrc, pids.to_vec()))
        .collect();
    let received = tokio::time::timeout(Duration::from_secs(2), async {
        let mut received = BTreeMap::new();
        while received.len() < expected.len() {
            for packet in rx.recv().await.expect("upstream peer open") {
                if let RtcpPacket::GenericNack(mut nack) = packet {
                    assert_eq!(nack.sender_ssrc, sender.ssrc());
                    nack.lost_packets.sort_unstable();
                    assert!(
                        received
                            .insert(nack.media_ssrc, nack.lost_packets)
                            .is_none()
                    );
                }
            }
        }
        received
    })
    .await
    .expect("expected feedback on the source media transport");
    assert_eq!(received, expected);
}

/// The NACK travels back over UDP to the original sending peer. Using raw
/// RTP/RTCP on that peer lets the test distinguish two input SSRCs and a
/// missing packet without relying on sender-side retransmission caches.
#[tokio::test]
async fn audio_relay_preserves_sequence_gaps_and_translates_nacks_by_source() {
    use rustrtc::rtp::{RtpHeader, RtpPacket};
    use tokio::sync::mpsc;

    let mut h = TestMediaHarness::create(
        TransportMode::Rtp,
        CodecType::G729,
        TransportMode::Rtp,
        CodecType::G729,
    )
    .await;
    let mut rx = observe_wire_packets(&h.test_b);
    let input_transport = h.test_a.pc.get_transceivers()[0]
        .sender()
        .unwrap()
        .transport()
        .unwrap();
    let feedback_sender = h.test_b.pc.get_transceivers()[0].sender().unwrap();
    let (rtcp_tx, mut feedback_rx) = mpsc::channel(16);
    input_transport.register_rtcp_listener(rtcp_tx);
    h.bridge_and_accept().await;
    h.assert_relay(true);
    let destination_ssrc = h.mb.leg(LegSide::B).unwrap().outbound_audio_ssrc();
    let first_ssrc = 22222;
    let second_ssrc = 11111;
    let mut received = Vec::new();
    for (source, seq, ts) in [
        (first_ssrc, 100, 10000),
        (first_ssrc, 103, 10480),
        (first_ssrc, 102, 10320),
        (second_ssrc, 65535, 2000),
        (second_ssrc, 0, 2160),
    ] {
        h.test_a
            .pc
            .send_raw_rtp(RtpPacket::new(
                RtpHeader::new(18, seq, ts, source),
                vec![0x55; 20],
            ))
            .await
            .unwrap();
        let header = next_wire_packet(&mut rx, |p| p.payload.as_ref() == [0x55; 20])
            .await
            .header;
        assert_eq!(header.ssrc, destination_ssrc);
        received.push(header.sequence_number);
    }
    let base = received[0];
    let expected: Vec<u16> = [0, 3, 2, 4, 5]
        .map(|offset| base.wrapping_add(offset))
        .into();
    assert_eq!(
        received, expected,
        "gap, reordering, source change and wrap"
    );

    // The first source never delivered 101; its open hole still has an
    // upstream identity. The number before the bridge epoch has none.
    let requested = [-1i16, 1, 3, 4, 5]
        .map(|delta| base.wrapping_add_signed(delta))
        .to_vec();
    assert_wire_nack(
        &feedback_sender,
        destination_ssrc,
        requested,
        &mut feedback_rx,
        &[(first_ssrc, &[101, 103]), (second_ssrc, &[0, 65535])],
    )
    .await;

    // The explicitly requested hole can still be filled by the retired
    // source, without stealing the active source's next outgoing number.
    for (ssrc, seq, ts, tag, delta) in [
        (first_ssrc, 101, 10160, 0x66, 1),
        (second_ssrc, 1, 2320, 0x67, 6),
    ] {
        h.test_a
            .pc
            .send_raw_rtp(RtpPacket::new(
                RtpHeader::new(18, seq, ts, ssrc),
                vec![tag; 20],
            ))
            .await
            .unwrap();
        let repair = next_wire_packet(&mut rx, |p| p.payload.as_ref() == [tag; 20]).await;
        assert_eq!(repair.header.ssrc, destination_ssrc);
        assert_eq!(repair.header.sequence_number, base.wrapping_add(delta));
    }

    // A rearmed bridge owns a fresh mapping. Neither its predecessor's
    // numbers nor intervening local playback belong to this new source.
    h.mb.play(LegSide::B, Box::new(TestBeep::new(8000)), true)
        .await
        .unwrap();
    let local = next_wire_packet(&mut rx, |p| p.header.ssrc == destination_ssrc).await;
    h.mb.resume().await.unwrap();
    h.test_a
        .pc
        .send_raw_rtp(RtpPacket::new(
            RtpHeader::new(18, 500, 90000, first_ssrc),
            vec![0x6a; 20],
        ))
        .await
        .unwrap();
    let fresh = next_wire_packet(&mut rx, |p| p.payload.as_ref() == [0x6a; 20]).await;
    assert_wire_nack(
        &feedback_sender,
        destination_ssrc,
        vec![
            base,
            local.header.sequence_number,
            fresh.header.sequence_number,
        ],
        &mut feedback_rx,
        &[(first_ssrc, &[500])],
    )
    .await;
    h.close();
}

fn audio_event_peer(id: &str, audio_pt: u8, dtmf_pt: u8) -> (rustpbx_media::leg::Leg, TestPeer) {
    let mut audio = MediaNegotiator::codec_info_for_type(CodecType::G729);
    audio.payload_type = audio_pt;
    let event = CodecInfo {
        payload_type: dtmf_pt,
        codec: CodecType::TelephoneEvent,
        clock_rate: 8000,
        channels: 1,
        fmtp: None,
    };
    let mut config = rtc_config(TransportMode::Rtp, &audio);
    let mut caps = config.media_capabilities.take().unwrap();
    caps.audio.push(event.to_audio_capability().unwrap());
    config.media_capabilities = Some(caps.clone());
    let leg = LegInner::from_rtc_config(
        id,
        config,
        vec![audio.clone(), event],
        true,
        -35.0,
        None,
        None,
    )
    .unwrap();
    (leg, TestPeer::with_caps(TransportMode::Rtp, audio, caps))
}

#[tokio::test]
async fn remapping_audio_payload_type_preserves_negotiated_dtmf_and_its_sequence_space() {
    use rustrtc::rtp::{RtpHeader, RtpPacket};

    for dest_event_pt in [101, 110] {
        let (source, alice) = audio_event_peer("a", 18, 101);
        let (destination, bob) = audio_event_peer("b", 98, dest_event_pt);
        negotiate(&alice, &source).await;
        negotiate(&bob, &destination).await;
        let dest_ssrc = destination.outbound_audio_ssrc();
        let mut rx = observe_wire_packets(&bob);
        let mut bridge = MediaBridge::new("relay-negotiated-event-pt");
        bridge.replace_leg(LegSide::A, source.clone()).await;
        bridge.replace_leg(LegSide::B, destination).await;
        bridge.accept(LegSide::A).await;
        bridge.accept(LegSide::B).await;
        assert!(source.egress_is_relay());

        let mut origin = None;
        for (i, (pt, seq, ts)) in [
            (18, 65534, 10000),
            (101, 65535, 10160),
            (101, 0, 10160),
            (18, 1, 10320),
        ]
        .into_iter()
        .enumerate()
        {
            let payload = if pt == 101 {
                vec![1, 0x80, 0, 160]
            } else {
                vec![0x55; 20]
            };
            alice
                .pc
                .send_raw_rtp(RtpPacket::new(
                    RtpHeader::new(pt, seq, ts, 1234),
                    payload.clone(),
                ))
                .await
                .unwrap();
            let packet =
                next_wire_packet(&mut rx, |p| p.payload.as_ref() == payload.as_slice()).await;
            assert_eq!(
                packet.header.payload_type,
                if pt == 101 { dest_event_pt } else { 98 }
            );
            assert_eq!(packet.header.ssrc, dest_ssrc);
            assert_eq!(packet.payload.as_ref(), payload.as_slice());
            let (s0, t0) =
                *origin.get_or_insert((packet.header.sequence_number, packet.header.timestamp));
            assert_eq!(packet.header.sequence_number.wrapping_sub(s0), i as u16);
            assert_eq!(packet.header.timestamp.wrapping_sub(t0), ts - 10000);
        }
        let (s0, t0) = origin.unwrap();
        let (rtcp_tx, mut rtcp_rx) = tokio::sync::mpsc::channel(16);
        alice.pc.get_transceivers()[0]
            .sender()
            .unwrap()
            .transport()
            .unwrap()
            .register_rtcp_listener(rtcp_tx);
        bridge.send_dtmf(LegSide::B, "7").await.unwrap();
        let mut event_timestamp = None;
        for delta in [4, 5] {
            let event =
                next_wire_packet(&mut rx, |p| p.payload.len() == 4 && p.payload[0] == 7).await;
            assert_eq!(event.header.ssrc, dest_ssrc);
            assert_eq!(event.header.payload_type, dest_event_pt);
            assert_eq!(
                event.header.sequence_number,
                s0.wrapping_add(delta),
                "locally injected events must use reserved wire numbers"
            );
            assert!(
                event.header.timestamp.wrapping_sub(t0.wrapping_add(320)) < 8000,
                "the event must follow the last observed speech on the same clock"
            );
            assert_eq!(
                event.header.timestamp,
                *event_timestamp.get_or_insert(event.header.timestamp),
                "all packets in a digit share its timestamp"
            );
        }
        alice
            .pc
            .send_raw_rtp(RtpPacket::new(
                RtpHeader::new(18, 3, 10640, 1234),
                vec![0x66; 20],
            ))
            .await
            .unwrap();
        let resumed = next_wire_packet(&mut rx, |p| p.payload.as_ref() == [0x66; 20]).await;
        // A local control packet ends the current peer run in the vendor timeline.
        // Resume at the next outbound number without inferring loss across runs.
        assert_eq!(resumed.header.sequence_number, s0.wrapping_add(6));
        let feedback_sender = bob.pc.get_transceivers()[0].sender().unwrap();
        assert_wire_nack(
            &feedback_sender,
            dest_ssrc,
            [4, 5, 6, 7].map(|delta| s0.wrapping_add(delta)).to_vec(),
            &mut rtcp_rx,
            &[(1234, &[3])],
        )
        .await;
        // Re-INVITE may keep G729 while changing only its dynamic PTs.
        // The routing refresh must replace both rules and sequence ownership.
        source
            .apply_profile_from_sdp(concat!(
                "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n",
                "m=audio 10000 RTP/AVP 97 113\r\n",
                "a=rtpmap:97 G729/8000\r\na=rtpmap:113 telephone-event/8000\r\n"
            ))
            .await
            .unwrap();
        bridge.bridge().await.unwrap();
        let mut first_seq = None;
        for (pt, seq, tag, delta) in [(97, 400, 0x41, 0), (97, 402, 0x42, 2), (113, 403, 4, 3)] {
            let payload = if pt == 113 {
                vec![tag, 0x80, 0, 160]
            } else {
                vec![tag; 20]
            };
            alice
                .pc
                .send_raw_rtp(RtpPacket::new(
                    RtpHeader::new(pt, seq, u32::from(seq) * 160, 1234),
                    payload.clone(),
                ))
                .await
                .unwrap();
            let packet =
                next_wire_packet(&mut rx, |p| p.payload.as_ref() == payload.as_slice()).await;
            assert_eq!(
                packet.header.payload_type,
                if pt == 113 { dest_event_pt } else { 98 }
            );
            let start = *first_seq.get_or_insert(packet.header.sequence_number);
            assert_eq!(
                packet.header.sequence_number.wrapping_sub(start),
                delta,
                "re-INVITE must preserve sequence gaps for the new audio PT"
            );
        }
        bridge.close();
    }
}

#[tokio::test]
async fn video_nack_uses_the_source_video_transport_and_original_packet_number() {
    use rustrtc::rtp::{RtpHeader, RtpPacket};
    use tokio::sync::mpsc;

    for source_mode in [TransportMode::Rtp, TransportMode::WebRtc] {
        let bundled = source_mode == TransportMode::WebRtc;
        let mut h =
            create_video_harness(source_mode, TransportMode::Rtp, vp8_caps(96), vp8_caps(97))
                .await;
        assert_eq!(media_transports_are_bundled(&h.test_a.pc), bundled);
        assert!(!media_transports_are_bundled(&h.test_b.pc));
        let video_sender = |peer: &TestPeer| {
            peer.pc
                .get_transceivers()
                .into_iter()
                .find(|t| t.kind() == rustrtc::MediaKind::Video)
                .unwrap()
                .sender()
                .unwrap()
        };
        let src = video_sender(&h.test_a);
        let dst = video_sender(&h.test_b);
        let source_transport = src.transport().unwrap();
        let (feedback_tx, mut feedback_rx) = mpsc::channel(16);
        source_transport.register_rtcp_listener(feedback_tx);
        let mut wire = observe_wire_packets(&h.test_b);
        let mut outgoing = Vec::new();
        for (seq, ts, tag) in [(100, 90000, 0x11), (108, 93000, 0x22)] {
            let mut packet =
                RtpPacket::new(RtpHeader::new(96, seq, ts, src.ssrc()), vec![0x10, tag]);
            packet.header.marker = true;
            source_transport.send_rtp(packet).await.unwrap();
            let received = next_wire_packet(&mut wire, |p| p.payload.as_ref() == [0x10, tag]).await;
            assert_eq!(received.header.payload_type, 97);
            outgoing.push(received.header);
        }
        assert_eq!(
            outgoing[1].sequence_number,
            outgoing[0].sequence_number.wrapping_add(8),
            "the vendor timeline preserves the source gap for video as well"
        );
        assert_wire_nack(
            &dst,
            outgoing[1].ssrc,
            vec![outgoing[1].sequence_number],
            &mut feedback_rx,
            &[(src.ssrc(), &[108])],
        )
        .await;
        if !bundled {
            // Simulate an upstream plain-RTP retransmission in response to
            // that NACK. The downstream RTP identity must match the request.
            let mut retry =
                RtpPacket::new(RtpHeader::new(96, 108, 93000, src.ssrc()), vec![0x10, 0x22]);
            retry.header.marker = true;
            source_transport.send_rtp(retry).await.unwrap();
            let repaired =
                next_wire_packet(&mut wire, |p| p.payload.as_ref() == [0x10, 0x22]).await;
            assert_eq!(repaired.header, outgoing[1]);
        }
        h.close();
    }
}
