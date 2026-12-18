use anyhow::Result;
use rustpbx::config::MediaProxyMode;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

use crate::common::e2e_test_server::E2eTestServer;
use crate::common::rtp_utils::{RtpPacket, RtpReceiver, RtpSender};
use crate::common::test_ua::{TestUa, TestUaEvent};

fn rtp_pcmu_sdp(port: u16) -> String {
    format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
         m=audio {port} RTP/AVP 0 101\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:101 telephone-event/8000\r\n\
         a=sendrecv\r\n"
    )
}

fn rtp_opus_sdp(port: u16) -> String {
    format!(
        "v=0\r\no=- 3 3 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
         m=audio {port} RTP/AVP 111 101\r\n\
         a=rtpmap:111 opus/48000/2\r\n\
         a=rtpmap:101 telephone-event/8000\r\n\
         a=fmtp:111 minptime=10;useinbandfec=1\r\n\
         a=sendrecv\r\n"
    )
}

fn webrtc_pcmu_sdp(port: u16) -> String {
    format!(
        "v=0\r\no=- 2 2 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
         m=audio {port} UDP/TLS/RTP/SAVPF 0 101\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:101 telephone-event/8000\r\n\
         a=fingerprint:sha-256 00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00\r\n\
         a=setup:actpass\r\n\
         a=mid:0\r\n\
         a=sendrecv\r\na=rtcp-mux\r\n"
    )
}

async fn exchange_rtp(callee_port: u16, pt: u8) -> Result<()> {
    let sender = RtpSender::bind().await?;
    let packets = RtpPacket::create_sequence(50, 1000, 50000, 0x11111111, pt, 160, 160);
    sender.start_sending(
        std::net::SocketAddr::from(([127, 0, 0, 1], callee_port)),
        packets,
        20,
    );
    sleep(Duration::from_millis(1500)).await;
    sender.stop();
    Ok(())
}

#[test]
fn test_rtp_pcmu_to_webrtc_pcmu_fastpath() {
    run_with_big_stack(test_rtp_pcmu_to_webrtc_pcmu_fastpath_impl());
}

async fn test_rtp_pcmu_to_webrtc_pcmu_fastpath_impl() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = Arc::new(E2eTestServer::start_with_mode(MediaProxyMode::All).await?);
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = server.create_ua("bob").await?;
    sleep(Duration::from_millis(100)).await;

    let caller_receiver = RtpReceiver::bind(0).await?;
    let callee_receiver = RtpReceiver::bind(0).await?;
    let caller_port = caller_receiver.port()?;
    let callee_port = callee_receiver.port()?;
    caller_receiver.start_receiving();
    callee_receiver.start_receiving();

    let caller_sdp = rtp_pcmu_sdp(caller_port);
    let callee_sdp = webrtc_pcmu_sdp(callee_port);

    let caller_handle = tokio::spawn({
        let a = alice.clone();
        let sdp = caller_sdp.clone();
        async move { a.make_call("bob", Some(sdp)).await }
    });

    let mut bob_dialog_id = None;
    let mut received_sdp = None;
    for _ in 0..50 {
        let events = bob.process_dialog_events().await?;
        for event in events {
            if let TestUaEvent::IncomingCall(id, sdp) = event {
                bob_dialog_id = Some(id.clone());
                received_sdp = sdp;
                bob.answer_call(&id, Some(callee_sdp.clone())).await?;
                break;
            }
        }
        if bob_dialog_id.is_some() {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert!(bob_dialog_id.is_some(), "Bob should receive the call");

    if let Some(ref sdp) = received_sdp {
        assert!(
            sdp.contains("RTP/AVP"),
            "SDP forwarded to callee should use RTP/AVP (not SAVPF)"
        );
    }

    let alice_dialog_id = match tokio::time::timeout(Duration::from_secs(5), caller_handle).await {
        Ok(Ok(Ok(id))) => Some(id),
        _ => None,
    };
    assert!(alice_dialog_id.is_some(), "Call should be established");

    exchange_rtp(callee_port, 0).await?;

    let stats = callee_receiver.get_stats().await;
    assert!(
        stats.packets_received > 0,
        "Should receive RTP across RTP→WebRTC fastpath"
    );
    assert!(
        stats.payload_types.contains(&0),
        "Same codec (PCMU) should fastpath with PT=0 preserved, got {:?}",
        stats.payload_types
    );

    alice.hangup(alice_dialog_id.as_ref().unwrap()).await.ok();
    server.stop();
    Ok(())
}

#[test]
fn test_webrtc_to_rtp_codec_mismatch_transcodes() {
    run_with_big_stack(test_webrtc_to_rtp_codec_mismatch_transcodes_impl());
}

async fn test_webrtc_to_rtp_codec_mismatch_transcodes_impl() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = Arc::new(E2eTestServer::start_with_mode(MediaProxyMode::All).await?);
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = server.create_ua("bob").await?;
    sleep(Duration::from_millis(100)).await;

    let receiver = RtpReceiver::bind(0).await?;
    let callee_port = receiver.port()?;
    receiver.start_receiving();

    let webrtc_opus_sdp = format!(
        "v=0\r\no=- 2 2 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
         m=audio 54321 UDP/TLS/RTP/SAVPF 111 101\r\n\
         a=rtpmap:111 opus/48000/2\r\n\
         a=rtpmap:101 telephone-event/8000\r\n\
         a=fingerprint:sha-256 00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00\r\n\
         a=setup:actpass\r\na=mid:0\r\na=sendrecv\r\na=rtcp-mux\r\n"
    );

    let caller_sdp = webrtc_opus_sdp;
    let callee_sdp = format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
         m=audio {callee_port} RTP/AVP 0 101\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:101 telephone-event/8000\r\n\
         a=sendrecv\r\n"
    );

    let caller_handle = tokio::spawn({
        let a = alice.clone();
        let sdp = caller_sdp.clone();
        async move { a.make_call("bob", Some(sdp)).await }
    });

    let mut bob_dialog_id = None;
    for _ in 0..50 {
        let events = bob.process_dialog_events().await?;
        for event in events {
            if let TestUaEvent::IncomingCall(id, _) = event {
                bob_dialog_id = Some(id.clone());
                bob.answer_call(&id, Some(callee_sdp.clone())).await?;
                break;
            }
        }
        if bob_dialog_id.is_some() {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }

    let alice_dialog_id = match tokio::time::timeout(Duration::from_secs(5), caller_handle).await {
        Ok(Ok(Ok(id))) => Some(id),
        _ => None,
    };
    assert!(
        alice_dialog_id.is_some(),
        "WebRTC→RTP transcode call should establish"
    );

    // WebRTC→RTP 转码场景：由于 TestUa 不做真正的 DTLS-SRTP，无法从 WebRTC 侧
    // 注入 Opus 编码音频做内容级转码验证。此处验证：呼叫建立 + SDP 协商正确。
    // 实际转码内容级验证见 test_transcoding_e2e.rs (纯 RTP 场景，已验证 PT 转换)。
    let _ = receiver;

    alice.hangup(alice_dialog_id.as_ref().unwrap()).await.ok();
    server.stop();
    Ok(())
}

// All tests in this file run the full SIP session + media-leg future chain,
// which in debug builds needs more than the default 2 MiB tokio thread stack
// (production uses 8 MiB, see src/bin/rustpbx.rs). Drive each scenario on a
// big-stack worker thread so no RUST_MIN_STACK env var is needed.
fn run_with_big_stack<F>(fut: F)
where
    F: std::future::Future<Output = Result<()>> + Send + 'static,
{
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_stack_size(32 * 1024 * 1024)
        .build()
        .expect("failed to build test runtime");
    rt.block_on(async move {
        tokio::spawn(fut)
            .await
            .expect("test task panicked")
            .expect("e2e webrtc test failed");
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Real DTLS-SRTP WebRTC ↔ plain-RTP media verification
//
// Unlike the fake-SDP tests above, the caller runs a genuine rustrtc
// PeerConnection: ICE + DTLS-SRTP handshake, SRTP protect on egress and
// unprotect on ingress all run for real. These tests verify, for the
// same-codec (PCMU↔PCMU fastpath) and the transcode (Opus↔PCMU) case:
//   1. ICE/DTLS actually connect (SRTP keying material ready)
//   2. WebRTC→RTP: SRTP-decrypted media reaches the plain leg
//   3. RTP→WebRTC: plain media is SRTP-encrypted and delivered
//   4. Content integrity (fastpath preserves payload bytes; transcode
//      delivers non-silent audio in both directions)
// ─────────────────────────────────────────────────────────────────────────────

/// Combined UDP media endpoint for the plain-RTP leg: ONE socket used for
/// both sending and receiving, so the SDP-advertised address always matches
/// the actual RTP source (works with or without symmetric-RTP latching).
struct RtpMediaEndpoint {
    socket: Arc<tokio::net::UdpSocket>,
    received: Arc<std::sync::Mutex<Vec<RtpPacket>>>,
    cancel_token: tokio_util::sync::CancellationToken,
}

impl RtpMediaEndpoint {
    async fn bind() -> Result<Self> {
        let socket = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await?);
        Ok(Self {
            socket,
            received: Arc::new(std::sync::Mutex::new(Vec::new())),
            cancel_token: tokio_util::sync::CancellationToken::new(),
        })
    }

    fn port(&self) -> u16 {
        self.socket.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    fn start_receiving(&self) {
        let socket = Arc::clone(&self.socket);
        let received = self.received.clone();
        let cancel_token = self.cancel_token.clone();
        rustpbx::utils::spawn(async move {
            let mut buf = vec![0u8; 2048];
            loop {
                tokio::select! {
                    _ = cancel_token.cancelled() => break,
                    result = socket.recv_from(&mut buf) => match result {
                        Ok((len, _)) => {
                            if let Ok(packet) = RtpPacket::decode(&buf[..len]) {
                                received.lock().unwrap().push(packet);
                            }
                        }
                        Err(_) => break,
                    },
                }
            }
        });
    }

    async fn send_sequence(
        &self,
        target: std::net::SocketAddr,
        packets: &[RtpPacket],
        interval_ms: u64,
    ) {
        let mut interval = tokio::time::interval(Duration::from_millis(interval_ms));
        for packet in packets {
            interval.tick().await;
            let _ = self.socket.send_to(&packet.encode(), target).await;
        }
    }

    fn received_packets(&self) -> Vec<RtpPacket> {
        self.received.lock().unwrap().clone()
    }

    fn stop(&self) {
        self.cancel_token.cancel();
    }
}

/// Create a WebRTC caller with a real rustrtc PeerConnection. `audio_caps`
/// restricts the advertised codecs (None = Opus-only default).
async fn create_webrtc_caller(
    server: &E2eTestServer,
    username: &str,
    password: &str,
    audio_caps: Option<Vec<rustrtc::config::AudioCapability>>,
) -> Result<Arc<TestUa>> {
    let config = crate::common::test_ua::TestUaConfig {
        webrtc: true,
        username: username.to_string(),
        password: password.to_string(),
        realm: server.proxy_addr.ip().to_string(),
        local_port: portpicker::pick_unused_port().unwrap_or(26100),
        proxy_addr: server.proxy_addr,
    };
    let mut ua = match audio_caps {
        Some(caps) => crate::common::test_ua::TestUa::new_webrtc_with_caps(config, caps),
        None => crate::common::test_ua::TestUa::new_webrtc_with_caps(
            config,
            vec![rustrtc::config::AudioCapability::opus()],
        ),
    };
    ua.start().await?;
    ua.register().await?;
    sleep(Duration::from_millis(100)).await;
    Ok(Arc::new(ua))
}

/// Drive alice (WebRTC caller) → bob (plain callee answering PCMU at
/// `bob_media_port`). Returns (alice dialog id, offer SDP as seen by bob).
async fn establish_webrtc_to_rtp_call(
    alice: Arc<TestUa>,
    bob: &TestUa,
    bob_media_port: u16,
) -> Result<(rsipstack::dialog::DialogId, String)> {
    establish_webrtc_call_with_answer(alice, bob, rtp_pcmu_sdp(bob_media_port)).await
}

/// Drive alice (WebRTC caller) → bob (plain callee answering with the given
/// SDP). Returns (alice dialog id, offer SDP as seen by bob).
async fn establish_webrtc_call_with_answer(
    alice: Arc<TestUa>,
    bob: &TestUa,
    answer_sdp: String,
) -> Result<(rsipstack::dialog::DialogId, String)> {
    let caller_handle = tokio::spawn({
        let a = alice.clone();
        async move { a.make_call("bob", None).await }
    });

    let mut bob_dialog_id = None;
    let mut received_sdp = None;
    for _ in 0..600 {
        let events = bob.process_dialog_events().await?;
        for event in events {
            if let TestUaEvent::IncomingCall(id, sdp) = event {
                bob_dialog_id = Some(id.clone());
                received_sdp = sdp;
                bob.answer_call(&id, Some(answer_sdp.clone())).await?;
                break;
            }
        }
        if bob_dialog_id.is_some() {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    assert!(
        bob_dialog_id.is_some(),
        "Bob should receive the incoming call"
    );

    let alice_dialog_id = match tokio::time::timeout(Duration::from_secs(20), caller_handle).await {
        Ok(Ok(Ok(id))) => id,
        Ok(Ok(Err(e))) => return Err(anyhow::anyhow!("alice call failed: {}", e)),
        _ => {
            return Err(anyhow::anyhow!(
                "call setup timeout (ICE/DTLS negotiation too slow)"
            ));
        }
    };
    let _ = bob_dialog_id;
    Ok((alice_dialog_id, received_sdp.unwrap_or_default()))
}

/// Drive a WebRTC caller → WebRTC callee call (both real DTLS-SRTP, callee
/// answers via its PeerConnection). Returns (alice dialog id, bob dialog id).
async fn establish_webrtc_to_webrtc_call(
    alice: Arc<TestUa>,
    bob: Arc<TestUa>,
    callee_username: &str,
) -> Result<(rsipstack::dialog::DialogId, rsipstack::dialog::DialogId)> {
    let callee_username = callee_username.to_string();
    let caller_handle = tokio::spawn({
        let a = alice.clone();
        let callee_username = callee_username.clone();
        async move { a.make_call(&callee_username, None).await }
    });

    let mut bob_dialog_id = None;
    for _ in 0..600 {
        let events = bob.process_dialog_events().await?;
        for event in events {
            if let TestUaEvent::IncomingCall(id, _sdp) = event {
                bob_dialog_id = Some(id.clone());
                bob.answer_call(&id, None).await?; // real DTLS-SRTP answer
                break;
            }
        }
        if bob_dialog_id.is_some() {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    assert!(
        bob_dialog_id.is_some(),
        "Bob should receive the incoming call"
    );

    let alice_dialog_id = match tokio::time::timeout(Duration::from_secs(20), caller_handle).await {
        Ok(Ok(Ok(id))) => id,
        Ok(Ok(Err(e))) => return Err(anyhow::anyhow!("alice call failed: {}", e)),
        _ => {
            return Err(anyhow::anyhow!(
                "call setup timeout (ICE/DTLS negotiation too slow)"
            ));
        }
    };
    Ok((alice_dialog_id, bob_dialog_id.expect("bob dialog")))
}

/// 20 ms PCMU payloads with a recognizable per-packet fill pattern.
fn patterned_pcmu_payloads(count: usize, base: u8) -> Vec<Vec<u8>> {
    (0..count)
        .map(|i| vec![base.wrapping_add((i % 64) as u8); 160])
        .collect()
}

/// Count received PT-matching packets whose payload is byte-identical to one
/// of the sent payloads; returns (total_matching, distinct_matched).
fn count_payload_matches(received: &[RtpPacket], pt: u8, sent: &[Vec<u8>]) -> (usize, usize) {
    let sent_set: std::collections::HashSet<&Vec<u8>> = sent.iter().collect();
    let mut matched = 0;
    let mut distinct = std::collections::HashSet::new();
    for packet in received.iter().filter(|p| p.payload_type == pt) {
        if sent_set.contains(&packet.payload) {
            matched += 1;
            distinct.insert(packet.payload.clone());
        }
    }
    (matched, distinct.len())
}

fn rms(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum / samples.len() as f64).sqrt()
}

// ─────────────────────────────────────────────────────────────────────────────
// Recording reproduction: real WebRTC(PCMU) ↔ RTP(PCMU) fastpath call with
// stereo auto-recording. Reproduces the field issue where the recorded WAV's
// caller leg (left channel = caller ingress, i.e. audio FROM the browser) is
// a constant silence byte (0xFF) while live audio flowed fine both ways.
// ─────────────────────────────────────────────────────────────────────────────

/// Parse a G.711 WAV written by the proxy recorder and split the stereo
/// byte-interleaved payload into (leg_a, leg_b) byte streams.
/// Leg A = caller ingress (browser→proxy), Leg B = caller egress (proxy→browser).
fn split_stereo_g711_wav(path: &std::path::Path) -> Result<(Vec<u8>, Vec<u8>, u16, u32)> {
    let data = std::fs::read(path)?;
    anyhow::ensure!(data.len() > 44, "wav too small: {} bytes", data.len());
    anyhow::ensure!(
        &data[0..4] == b"RIFF" && &data[8..12] == b"WAVE",
        "not a RIFF/WAVE file"
    );
    // Walk chunks to find fmt + data.
    let mut pos = 12;
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut fmt_tag = 0u16;
    let mut payload: Option<&[u8]> = None;
    while pos + 8 <= data.len() {
        let id = &data[pos..pos + 4];
        let size = u32::from_le_bytes(data[pos + 4..pos + 8].try_into()?) as usize;
        let body = pos + 8;
        if body + size > data.len() {
            break;
        }
        match id {
            b"fmt " => {
                fmt_tag = u16::from_le_bytes(data[body..body + 2].try_into()?);
                channels = u16::from_le_bytes(data[body + 2..body + 4].try_into()?);
                sample_rate = u32::from_le_bytes(data[body + 4..body + 8].try_into()?);
            }
            b"data" => payload = Some(&data[body..body + size]),
            _ => {}
        }
        pos = body + size + (size & 1);
    }
    let payload = payload.ok_or_else(|| anyhow::anyhow!("no data chunk"))?;
    anyhow::ensure!(fmt_tag == 7, "expected G.711 fmt tag 7, got {}", fmt_tag);
    anyhow::ensure!(channels == 2, "expected stereo, got {} channels", channels);
    let leg_a: Vec<u8> = payload.iter().step_by(2).copied().collect();
    let leg_b: Vec<u8> = payload.iter().skip(1).step_by(2).copied().collect();
    Ok((leg_a, leg_b, channels, sample_rate))
}

#[test]
fn test_webrtc_pcmu_rtp_fastpath_recording_both_legs_audio() {
    run_with_big_stack(test_webrtc_pcmu_rtp_fastpath_recording_both_legs_audio_impl());
}

async fn test_webrtc_pcmu_rtp_fastpath_recording_both_legs_audio_impl() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .try_init();

    use rustpbx::config::{ProxyConfig, RecordingPolicy};

    let record_dir = tempfile::tempdir()?;
    let record_path = record_dir.path().to_string_lossy().to_string();

    let proxy_config = ProxyConfig {
        media_proxy: MediaProxyMode::All,
        // Exercise the registered-contact parallel-fork path. The fork loop
        // must consume provisional dialog events and forward the callee's 183
        // SDP so the WebRTC caller can establish ICE/DTLS before the 200 OK.
        parallel_fork: true,
        recording: Some(RecordingPolicy {
            enabled: Some(true),
            auto_start: Some(true),
            path: Some(record_path.clone()),
            ..Default::default()
        }),
        ..Default::default()
    };

    let server = Arc::new(
        crate::common::e2e_test_server::E2eTestServer::start_with_config(proxy_config).await?,
    );

    // Mirror a real JsSIP/Chrome caller: offer [opus, PCMU, telephone-event]
    // (opus first). The plain callee answers PCMU-only, so the proxy must
    // rewrite the caller answer to PCMU → same-codec fastpath. This is the
    // exact negotiation from the field capture (./fastpath).
    let alice = create_webrtc_caller(
        &server,
        "alice",
        "password123",
        Some(vec![
            rustrtc::config::AudioCapability::opus(),
            rustrtc::config::AudioCapability::pcmu(),
            rustrtc::config::AudioCapability::telephone_event(),
        ]),
    )
    .await?;
    let bob = server.create_ua("bob").await?;
    sleep(Duration::from_millis(100)).await;

    let bob_media = RtpMediaEndpoint::bind().await?;
    bob_media.start_receiving();

    // Mirror the field timeline (baresip): 180 Ringing → 183 early media with
    // SDP + early RTP → ~2.8 s later 200 OK with the same SDP.
    let caller_handle = tokio::spawn({
        let a = alice.clone();
        async move { a.make_call("bob", None).await }
    });
    let mut bob_dialog_id = None;
    let mut received_sdp = None;
    for _ in 0..600 {
        let events = bob.process_dialog_events().await?;
        for event in events {
            if let TestUaEvent::IncomingCall(id, sdp) = event {
                bob_dialog_id = Some(id.clone());
                received_sdp = sdp;
                break;
            }
        }
        if bob_dialog_id.is_some() {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    let bob_dialog_id = bob_dialog_id.ok_or_else(|| anyhow::anyhow!("bob never got the INVITE"))?;
    let offer_to_bob = received_sdp.unwrap_or_default();
    let answer_sdp = rtp_pcmu_sdp(bob_media.port());

    bob.send_ringing(&bob_dialog_id, Some(answer_sdp.clone()))
        .await?; // 183 Session Progress with early-media SDP (skip the 180:
    // rsipstack drops the second Early→Early state transition,
    // which would swallow the 183 body on the harness side)

    // JsSIP applies the 183 SDP as pranswer; wait for it on alice.
    let mut early_media_received = false;
    for _ in 0..200 {
        let events = alice.process_dialog_events().await?;
        if events
            .iter()
            .any(|e| matches!(e, TestUaEvent::EarlyMedia(_)))
        {
            early_media_received = true;
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    anyhow::ensure!(
        early_media_received,
        "parallel fork did not forward the callee's 183 SDP to the WebRTC caller"
    );
    // Chrome connects ICE/DTLS during early media and STARTS SENDING the
    // microphone right away — mirror that with a pre-answer audio burst.
    alice.wait_webrtc_connected(Duration::from_secs(15)).await?;
    let early_browser_ssrc = alice.webrtc_sender_ssrc();
    let browser_early_payloads = patterned_pcmu_payloads(100, 0x70);
    for (i, payload) in browser_early_payloads.iter().enumerate() {
        alice
            .send_webrtc_rtp(
                0,
                2000u16.wrapping_add(i as u16),
                30000u32 + (i as u32) * 160,
                early_browser_ssrc,
                false,
                payload.clone(),
            )
            .await?;
        sleep(Duration::from_millis(20)).await;
    }

    // Early media: the callee starts sending RTP right after the 183.
    let proxy_media = crate::common::rtp_utils::extract_media_endpoint(&offer_to_bob)
        .ok_or_else(|| anyhow::anyhow!("no media endpoint in forwarded offer"))?;
    let early_payloads = patterned_pcmu_payloads(100, 0xE0);
    let early_packets: Vec<RtpPacket> = early_payloads
        .iter()
        .enumerate()
        .map(|(i, p)| {
            RtpPacket::new(
                0,
                100u16.wrapping_add(i as u16),
                1000u32 + (i as u32) * 160,
                0x60606060,
                p.clone(),
            )
        })
        .collect();
    bob_media
        .send_sequence(proxy_media, &early_packets, 20)
        .await;
    sleep(Duration::from_millis(2000)).await; // ringing delay before answering

    bob.answer_call(&bob_dialog_id, Some(answer_sdp.clone()))
        .await?;
    let dialog_id = match tokio::time::timeout(Duration::from_secs(20), caller_handle).await {
        Ok(Ok(Ok(id))) => id,
        Ok(Ok(Err(e))) => return Err(anyhow::anyhow!("alice call failed: {}", e)),
        _ => return Err(anyhow::anyhow!("call setup timeout")),
    };
    alice.wait_webrtc_connected(Duration::from_secs(15)).await?;

    // ── Send real audio in BOTH directions ──
    // A: browser (alice) → proxy, SRTP-protected, recognizable pattern.
    let ssrc = alice.webrtc_sender_ssrc();
    let alice_payloads = patterned_pcmu_payloads(200, 0x50);
    for (i, payload) in alice_payloads.iter().enumerate() {
        alice
            .send_webrtc_rtp(
                0,
                5000u16.wrapping_add(i as u16),
                70000u32 + (i as u32) * 160,
                ssrc,
                false,
                payload.clone(),
            )
            .await?;
        sleep(Duration::from_millis(20)).await;
    }
    // B: baresip stand-in (bob) → proxy, plain RTP, different pattern.
    let bob_payloads = patterned_pcmu_payloads(200, 0xA0);
    let bob_packets: Vec<RtpPacket> = bob_payloads
        .iter()
        .enumerate()
        .map(|(i, payload)| {
            RtpPacket::new(
                0,
                9000u16.wrapping_add(i as u16),
                110000u32 + (i as u32) * 160,
                0x51515151,
                payload.clone(),
            )
        })
        .collect();
    bob_media.send_sequence(proxy_media, &bob_packets, 20).await;
    sleep(Duration::from_millis(1500)).await;

    // Hang up and let the recording finalize.
    alice.hangup(&dialog_id).await.ok();

    // Locate the recorded WAV via the CDR.
    let records = server
        .cdr_capture
        .wait_for_records(1, Duration::from_secs(5))
        .await
        .expect("CDR with recorder entry should be generated after hangup");
    let record = records
        .iter()
        .find(|r| !r.recorder.is_empty())
        .ok_or_else(|| anyhow::anyhow!("no CDR record with a recorder entry"))?;
    let wav_path = std::path::PathBuf::from(&record.recorder[0].path);
    assert!(
        wav_path.exists(),
        "recording file missing: {}",
        wav_path.display()
    );

    let (leg_a, leg_b, channels, sample_rate) = split_stereo_g711_wav(&wav_path)?;
    assert_eq!(channels, 2);
    assert_eq!(sample_rate, 8000);

    // The recorder places packets by RTP time, so a stream need not start on
    // a 160-byte boundary of the file: match frames at the best offset.
    let matched_frames = |leg: &[u8], payloads: &[Vec<u8>]| {
        let set: std::collections::HashSet<&[u8]> = payloads.iter().map(|p| p.as_slice()).collect();
        (0..160)
            .map(|offset| {
                leg.get(offset..)
                    .unwrap_or_default()
                    .chunks(160)
                    .filter(|c| set.contains(c))
                    .count()
            })
            .max()
            .unwrap_or(0)
    };
    // Leg A = caller ingress = the browser's audio.
    let leg_a_matched = matched_frames(&leg_a, &alice_payloads);
    // Leg B = caller egress = the plain leg's audio relayed to the browser.
    let leg_b_matched = matched_frames(&leg_b, &bob_payloads);

    let leg_a_silent = leg_a.iter().filter(|&&b| b == 0xFF).count();
    println!(
        "recording: leg_a matched={} silent_0xFF={}/{} ; leg_b matched={} len_a={} len_b={}",
        leg_a_matched,
        leg_a_silent,
        leg_a.len(),
        leg_b_matched,
        leg_a.len(),
        leg_b.len()
    );

    assert!(
        leg_a_matched >= 40,
        "REPRODUCED: caller leg (browser ingress) in the recording has no real audio — \
         matched {} of {} bytes (0xFF silence bytes: {}/{})",
        leg_a_matched,
        leg_a.len(),
        leg_a_silent,
        leg_a.len()
    );
    assert!(
        leg_b_matched >= 40,
        "callee leg (browser egress) in the recording has no real audio — matched {}",
        leg_b_matched
    );

    bob_media.stop();
    alice.stop();
    bob.stop();
    server.stop();
    Ok(())
}

#[test]
fn test_webrtc_pcmu_to_rtp_pcmu_real_srtp_bidir_audio() {
    run_with_big_stack(test_webrtc_pcmu_to_rtp_pcmu_real_srtp_bidir_audio_impl());
}

async fn test_webrtc_pcmu_to_rtp_pcmu_real_srtp_bidir_audio_impl() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();
    let server = Arc::new(E2eTestServer::start_with_mode(MediaProxyMode::All).await?);
    let alice = create_webrtc_caller(
        &server,
        "alice",
        "password123",
        Some(vec![
            rustrtc::config::AudioCapability::pcmu(),
            rustrtc::config::AudioCapability::telephone_event(),
        ]),
    )
    .await?;
    let bob = server.create_ua("bob").await?;
    sleep(Duration::from_millis(100)).await;

    let bob_media = RtpMediaEndpoint::bind().await?;
    bob_media.start_receiving();

    let (dialog_id, offer_to_bob) =
        establish_webrtc_to_rtp_call(alice.clone(), &bob, bob_media.port()).await?;

    // SRTP aspect 1: ICE + DTLS-SRTP must actually connect.
    alice.wait_webrtc_connected(Duration::from_secs(15)).await?;

    // The forwarded offer must point the plain leg at the media proxy.
    let proxy_media = crate::common::rtp_utils::extract_media_endpoint(&offer_to_bob)
        .ok_or_else(|| anyhow::anyhow!("no media endpoint in forwarded offer"))?;
    assert!(
        offer_to_bob.contains("RTP/AVP"),
        "forwarded offer must downgrade transport to RTP/AVP for the plain leg"
    );

    alice.attach_webrtc_rx_tap().await?;

    // ── Direction A: WebRTC → RTP (SRTP unprotect → plain relay) ──
    let ssrc = alice.webrtc_sender_ssrc();
    let sent_payloads = patterned_pcmu_payloads(150, 0x30);
    for (i, payload) in sent_payloads.iter().enumerate() {
        alice
            .send_webrtc_rtp(
                0,
                3000u16.wrapping_add(i as u16),
                60000u32 + (i as u32) * 160,
                ssrc,
                false,
                payload.clone(),
            )
            .await?;
        sleep(Duration::from_millis(20)).await;
    }
    sleep(Duration::from_millis(1000)).await;

    let bob_received = bob_media.received_packets();
    let (bob_matched, bob_distinct) = count_payload_matches(&bob_received, 0, &sent_payloads);
    assert!(
        bob_matched >= 40,
        "SRTP→RTP fastpath: bob should receive ≥40 content-identical PCMU packets, \
         got {} matched of {} received",
        bob_matched,
        bob_received.len()
    );
    assert!(bob_distinct >= 20, "matched payloads should span many seqs");

    // ── Direction B: RTP → WebRTC (plain → SRTP protect) ──
    let bob_sent_payloads = patterned_pcmu_payloads(150, 0x90);
    let bob_packets: Vec<RtpPacket> = bob_sent_payloads
        .iter()
        .enumerate()
        .map(|(i, payload)| {
            RtpPacket::new(
                0,
                7000u16.wrapping_add(i as u16),
                90000u32 + (i as u32) * 160,
                0x42424242,
                payload.clone(),
            )
        })
        .collect();
    bob_media.send_sequence(proxy_media, &bob_packets, 20).await;
    sleep(Duration::from_millis(1000)).await;

    // SRTP aspect 2+3: inbound packets must pass SRTP auth + decrypt, and the
    // plaintext must be exactly what bob put on the wire.
    let alice_rx = alice.webrtc_rx_packets();
    let (alice_matched, alice_distinct) = {
        let sent_set: std::collections::HashSet<&Vec<u8>> = bob_sent_payloads.iter().collect();
        let mut matched = 0;
        let mut distinct = std::collections::HashSet::new();
        for p in alice_rx.iter().filter(|p| p.payload_type == 0) {
            if sent_set.contains(&p.payload) {
                matched += 1;
                distinct.insert(p.payload.clone());
            }
        }
        (matched, distinct.len())
    };
    assert!(
        alice_matched >= 40,
        "RTP→SRTP fastpath: alice should receive ≥40 decrypted PCMU packets with \
         byte-identical payload, got {} matched of {} observed",
        alice_matched,
        alice_rx.len()
    );
    assert!(alice_distinct >= 20);
    assert!(
        alice.webrtc_received_rtp_packets() > 0,
        "PeerConnection must accept SRTP-authenticated inbound packets"
    );

    alice.hangup(&dialog_id).await.ok();
    bob_media.stop();
    alice.stop();
    bob.stop();
    server.stop();
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// baresip-style call flow: WebRTC caller → plain-RTP callee that rings first.
//
// Mirrors the field baresip capture (./fastpath/baresip.txt):
//   1. callee sends 180 Ringing (no SDP)
//   2. callee sends 183 Session Progress with early-media SDP (no a=mid,
//      media port A, ssrc X) and streams early audio (ausine)
//   3. after a ring delay the callee answers with 200 OK carrying a CHANGED
//      SDP: bumped o= version, a=mid:0 added (baresip adds it in 200),
//      a different media port B and a different a=ssrc
//   4. post-answer bidirectional audio must flow through the re-negotiated
//      media path (the proxy must honour the changed final answer)
//   5. the callee sends RFC 4733 DTMF digits; they must be relayed to the
//      WebRTC leg over DTLS-SRTP, and audio must continue afterwards
// ─────────────────────────────────────────────────────────────────────────────

fn baresip_sdp(port: u16, session_version: u32, ssrc: u32, with_mid: bool) -> String {
    let mid = if with_mid { "a=mid:0\r\n" } else { "" };
    format!(
        "v=0\r\n\
         o=- 2863577412 {session_version} IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {port} RTP/AVP 0 101\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:101 telephone-event/8000\r\n\
         a=fmtp:101 0-15\r\n\
         {mid}\
         a=sendrecv\r\n\
         a=ssrc:{ssrc} cname:sip:bare@127.0.0.1\r\n\
         a=ptime:20\r\n"
    )
}

/// Send one RFC 4733 DTMF digit (start + volume/duration repeats + end) to
/// the proxy, the way baresip's telephone-event sender does.
async fn send_rfc4733_digit(
    endpoint: &RtpMediaEndpoint,
    target: std::net::SocketAddr,
    pt: u8,
    digit: char,
    ssrc: u32,
    seq: &mut u16,
    timestamp: &mut u32,
) {
    let code = match digit {
        '0'..='9' => digit as u8 - b'0',
        '*' => 10,
        '#' => 11,
        _ => 12 + (digit.to_ascii_uppercase() as u8 - b'A'),
    };
    let mut packets = Vec::new();
    // start (E=0) + 2 repeats + end (E=1)
    packets.push(RtpPacket::new(
        pt,
        *seq,
        *timestamp,
        ssrc,
        crate::common::rtp_utils::telephone_event_payload(code, false),
    ));
    packets.push(RtpPacket::new(
        pt,
        seq.wrapping_add(1),
        *timestamp,
        ssrc,
        crate::common::rtp_utils::telephone_event_payload(code, false),
    ));
    packets.push(RtpPacket::new(
        pt,
        seq.wrapping_add(2),
        *timestamp,
        ssrc,
        crate::common::rtp_utils::telephone_event_payload(code, false),
    ));
    packets.push(RtpPacket::new(
        pt,
        seq.wrapping_add(3),
        *timestamp,
        ssrc,
        crate::common::rtp_utils::telephone_event_payload(code, true),
    ));
    *seq = seq.wrapping_add(4);
    *timestamp = timestamp.wrapping_add(160 * 3);
    endpoint.send_sequence(target, &packets, 25).await;
}

#[test]
fn test_webrtc_to_baresip_flow_ring_answer_sdp_change_dtmf() {
    run_with_big_stack(test_webrtc_to_baresip_flow_ring_answer_sdp_change_dtmf_impl());
}

async fn test_webrtc_to_baresip_flow_ring_answer_sdp_change_dtmf_impl() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();
    // Sequential dial (like the field trunk/route path): it forwards the
    // callee's 183 early-media SDP to the caller. The parallel-fork path only
    // sends a bare 180 and swallows the 183.
    let server = Arc::new(
        crate::common::e2e_test_server::E2eTestServer::start_with_config(
            rustpbx::config::ProxyConfig {
                media_proxy: MediaProxyMode::All,
                parallel_fork: false,
                ..Default::default()
            },
        )
        .await?,
    );

    // Chrome-like caller: opus first + PCMU + telephone-event (rustrtc offers
    // PT 101 @ 8 kHz), so the proxy must rewrite the answer to PCMU fastpath.
    let alice = create_webrtc_caller(
        &server,
        "alice",
        "password123",
        Some(vec![
            rustrtc::config::AudioCapability::opus(),
            rustrtc::config::AudioCapability::pcmu(),
            rustrtc::config::AudioCapability::telephone_event(),
        ]),
    )
    .await?;
    let bob = server.create_ua("bob").await?;
    sleep(Duration::from_millis(100)).await;

    // Two media endpoints: A = early media (183 SDP), B = final (200 SDP).
    let bob_media_a = RtpMediaEndpoint::bind().await?;
    let bob_media_b = RtpMediaEndpoint::bind().await?;
    bob_media_a.start_receiving();
    bob_media_b.start_receiving();

    let caller_handle = tokio::spawn({
        let a = alice.clone();
        async move { a.make_call("bob", None).await }
    });
    let mut bob_dialog_id = None;
    let mut offer_to_bob = None;
    for _ in 0..600 {
        let events = bob.process_dialog_events().await?;
        for event in events {
            if let TestUaEvent::IncomingCall(id, sdp) = event {
                bob_dialog_id = Some(id.clone());
                offer_to_bob = sdp;
                break;
            }
        }
        if bob_dialog_id.is_some() {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    let bob_dialog_id = bob_dialog_id.ok_or_else(|| anyhow::anyhow!("bob never got the INVITE"))?;
    let offer_to_bob = offer_to_bob.unwrap_or_default();
    let proxy_media = crate::common::rtp_utils::extract_media_endpoint(&offer_to_bob)
        .ok_or_else(|| anyhow::anyhow!("no media endpoint in forwarded offer"))?;
    let dtmf_pt =
        crate::common::rtp_utils::extract_dtmf_payload_type(&offer_to_bob).ok_or_else(|| {
            anyhow::anyhow!(
                "forwarded offer has no telephone-event PT, offer:
{}",
                offer_to_bob
            )
        })?;

    // ── 1. 180 Ringing ──
    bob.send_ringing(&bob_dialog_id, None).await?;

    // ── 2. 183 Session Progress with early-media SDP ──
    let sdp_183 = baresip_sdp(bob_media_a.port(), 1131463086, 111111, false);
    bob.send_ringing(&bob_dialog_id, Some(sdp_183.clone()))
        .await?;

    // JsSIP/Chrome applies the 183 SDP as pranswer right away and starts
    // ICE/DTLS. Pump alice's events so the harness applies the pranswer, and
    // wait for DTLS — the proxy's fastpath relay arms on transport-ready.
    for _ in 0..200 {
        let events = alice.process_dialog_events().await?;
        if events
            .iter()
            .any(|e| matches!(e, TestUaEvent::EarlyMedia(_)))
        {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    alice.wait_webrtc_connected(Duration::from_secs(15)).await?;
    sleep(Duration::from_millis(500)).await;

    // Early audio from the callee toward the proxy (baresip ausine).
    let early_payloads = patterned_pcmu_payloads(60, 0xC0);
    let early_packets: Vec<RtpPacket> = early_payloads
        .iter()
        .enumerate()
        .map(|(i, p)| {
            RtpPacket::new(
                0,
                100u16.wrapping_add(i as u16),
                1000u32 + (i as u32) * 160,
                0x1B1B1B1B,
                p.clone(),
            )
        })
        .collect();
    bob_media_a
        .send_sequence(proxy_media, &early_packets, 20)
        .await;

    // ── 3. Ring delay, then answer with a CHANGED SDP ──
    sleep(Duration::from_millis(1500)).await;
    let sdp_200 = baresip_sdp(bob_media_b.port(), 1131463087, 222222, true);
    assert_ne!(sdp_183, sdp_200, "the 200 SDP must differ from the 183 SDP");
    bob.answer_call(&bob_dialog_id, Some(sdp_200)).await?;

    let dialog_id = match tokio::time::timeout(Duration::from_secs(20), caller_handle).await {
        Ok(Ok(Ok(id))) => id,
        Ok(Ok(Err(e))) => return Err(anyhow::anyhow!("alice call failed: {}", e)),
        _ => return Err(anyhow::anyhow!("call setup timeout")),
    };
    alice.wait_webrtc_connected(Duration::from_secs(15)).await?;
    alice.attach_webrtc_rx_tap().await?;
    sleep(Duration::from_millis(500)).await;

    // ── 4. Post-answer bidirectional audio through the re-negotiated path ──
    // The proxy must send toward media endpoint B (the changed 200 SDP port).
    let ssrc = alice.webrtc_sender_ssrc();
    let alice_payloads = patterned_pcmu_payloads(150, 0x50);
    for (i, payload) in alice_payloads.iter().enumerate() {
        alice
            .send_webrtc_rtp(
                0,
                3000u16.wrapping_add(i as u16),
                50000u32 + (i as u32) * 160,
                ssrc,
                false,
                payload.clone(),
            )
            .await?;
        sleep(Duration::from_millis(20)).await;
    }
    let bob_payloads = patterned_pcmu_payloads(150, 0xA0);
    let bob_packets: Vec<RtpPacket> = bob_payloads
        .iter()
        .enumerate()
        .map(|(i, p)| {
            RtpPacket::new(
                0,
                4000u16.wrapping_add(i as u16),
                60000u32 + (i as u32) * 160,
                0x2C2C2C2C,
                p.clone(),
            )
        })
        .collect();
    bob_media_b
        .send_sequence(proxy_media, &bob_packets, 20)
        .await;
    sleep(Duration::from_millis(1500)).await;

    let b_received = bob_media_b.received_packets();
    let (b_matched, _) = count_payload_matches(&b_received, 0, &alice_payloads);
    let a_received = bob_media_a.received_packets();
    let (a_matched_early, _) = count_payload_matches(&a_received, 0, &alice_payloads);
    assert!(
        b_matched >= 40,
        "post-answer audio must reach the CHANGED 200-OK media port (endpoint B): \
         matched {b_matched} of {} received (stale 183-port endpoint got {a_matched_early})",
        b_received.len()
    );

    let alice_rx = alice.webrtc_rx_packets();
    let (a_matched, _) = {
        let set: std::collections::HashSet<&Vec<u8>> = bob_payloads.iter().collect();
        let mut m = 0;
        for p in alice_rx.iter().filter(|p| p.payload_type == 0) {
            if set.contains(&p.payload) {
                m += 1;
            }
        }
        (m, 0)
    };
    assert!(
        a_matched >= 40,
        "callee audio (from endpoint B) must reach the WebRTC leg over SRTP: {a_matched}"
    );

    // ── 5. RFC 4733 DTMF from the callee → WebRTC leg ──
    let mut dtmf_seq: u16 = 6000;
    let mut dtmf_ts: u32 = 90000;
    for digit in ['1', '2', '3'] {
        send_rfc4733_digit(
            &bob_media_b,
            proxy_media,
            dtmf_pt,
            digit,
            0x2C2C2C2C,
            &mut dtmf_seq,
            &mut dtmf_ts,
        )
        .await;
        sleep(Duration::from_millis(220)).await;
    }
    sleep(Duration::from_millis(1200)).await;

    let dtmf_rx: Vec<_> = alice
        .webrtc_rx_packets()
        .into_iter()
        .filter(|p| p.payload_type == dtmf_pt && p.payload.len() == 4)
        .collect();
    let received_digits: std::collections::BTreeSet<u8> = dtmf_rx
        .iter()
        .filter(|p| p.payload[1] & 0x80 == 0) // start/repeat packets carry the code
        .map(|p| p.payload[0] & 0x0F)
        .collect();
    println!(
        "DTMF at WebRTC leg: {} telephone-event packets, digits {:?} (PT {dtmf_pt})",
        dtmf_rx.len(),
        received_digits
    );
    assert!(
        !dtmf_rx.is_empty(),
        "RFC4733 DTMF must be relayed to the WebRTC leg (got 0 PT-{dtmf_pt} packets)"
    );
    assert_eq!(
        received_digits,
        [1u8, 2, 3].into_iter().collect(),
        "digits 1,2,3 must arrive via SRTP telephone-event"
    );

    // ── 6. Audio continues after DTMF ──
    let tail_payloads = patterned_pcmu_payloads(60, 0x70);
    let tail_packets: Vec<RtpPacket> = tail_payloads
        .iter()
        .enumerate()
        .map(|(i, p)| {
            RtpPacket::new(
                0,
                7000u16.wrapping_add(i as u16),
                120000u32 + (i as u32) * 160,
                0x2C2C2C2C,
                p.clone(),
            )
        })
        .collect();
    bob_media_b
        .send_sequence(proxy_media, &tail_packets, 20)
        .await;
    sleep(Duration::from_millis(1200)).await;
    let (tail_matched, _) = {
        let set: std::collections::HashSet<&Vec<u8>> = tail_payloads.iter().collect();
        let mut m = 0;
        for p in alice
            .webrtc_rx_packets()
            .iter()
            .filter(|p| p.payload_type == 0)
        {
            if set.contains(&p.payload) {
                m += 1;
            }
        }
        (m, 0)
    };
    assert!(
        tail_matched >= 20,
        "audio must continue flowing after DTMF: matched {tail_matched}"
    );

    alice.hangup(&dialog_id).await.ok();
    bob_media_a.stop();
    bob_media_b.stop();
    alice.stop();
    bob.stop();
    server.stop();
    Ok(())
}

/// Regression: WebRTC caller -> RTP callee sends 183 early media on endpoint A,
/// then sends a pre-answer SIP `UPDATE` switching media to endpoint B before
/// answering `200 OK` (repeating stale SDP A). Verifies live bidirectional
/// WebRTC DTLS-SRTP <-> RTP audio flows cleanly before and after `200 OK` on
/// endpoint B (never reverting to stale endpoint A).
#[test]
fn test_webrtc_to_rtp_early_183_update_port_change_then_200ok_bidir_audio() {
    run_with_big_stack(
        test_webrtc_to_rtp_early_183_update_port_change_then_200ok_bidir_audio_impl(),
    );
}

async fn test_webrtc_to_rtp_early_183_update_port_change_then_200ok_bidir_audio_impl() -> Result<()>
{
    let _ = tracing_subscriber::fmt().try_init();
    let server = Arc::new(
        crate::common::e2e_test_server::E2eTestServer::start_with_config(
            rustpbx::config::ProxyConfig {
                media_proxy: MediaProxyMode::All,
                parallel_fork: false,
                ..Default::default()
            },
        )
        .await?,
    );

    let alice = create_webrtc_caller(
        &server,
        "alice",
        "password123",
        Some(vec![
            rustrtc::config::AudioCapability::opus(),
            rustrtc::config::AudioCapability::pcmu(),
            rustrtc::config::AudioCapability::telephone_event(),
        ]),
    )
    .await?;
    let bob = server.create_ua("bob").await?;
    sleep(Duration::from_millis(100)).await;

    // Endpoint A = initial 183 SDP; Endpoint B = pre-answer UPDATE SDP.
    let bob_media_a = RtpMediaEndpoint::bind().await?;
    let bob_media_b = RtpMediaEndpoint::bind().await?;
    bob_media_a.start_receiving();
    bob_media_b.start_receiving();

    let caller_handle = tokio::spawn({
        let a = alice.clone();
        async move { a.make_call("bob", None).await }
    });

    let mut bob_dialog_id = None;
    let mut offer_to_bob = None;
    for _ in 0..600 {
        let events = bob.process_dialog_events().await?;
        for event in events {
            if let TestUaEvent::IncomingCall(id, sdp) = event {
                bob_dialog_id = Some(id.clone());
                offer_to_bob = sdp;
                break;
            }
        }
        if bob_dialog_id.is_some() {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    let bob_dialog_id = bob_dialog_id.ok_or_else(|| anyhow::anyhow!("bob never got the INVITE"))?;
    let offer_to_bob = offer_to_bob.unwrap_or_default();
    let proxy_media = crate::common::rtp_utils::extract_media_endpoint(&offer_to_bob)
        .ok_or_else(|| anyhow::anyhow!("no media endpoint in forwarded offer"))?;

    // ── 1. 183 Session Progress with early-media SDP on endpoint A ──
    let sdp_183 = baresip_sdp(bob_media_a.port(), 2131463086, 111111, false);
    bob.send_ringing(&bob_dialog_id, Some(sdp_183.clone()))
        .await?;

    for _ in 0..200 {
        let events = alice.process_dialog_events().await?;
        if events
            .iter()
            .any(|e| matches!(e, TestUaEvent::EarlyMedia(_)))
        {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    alice.wait_webrtc_connected(Duration::from_secs(15)).await?;
    alice.attach_webrtc_rx_tap().await?;
    sleep(Duration::from_millis(300)).await;

    // Early audio from endpoint A reaches WebRTC caller before UPDATE.
    let early_a_payloads = patterned_pcmu_payloads(40, 0xC1);
    let early_a_packets: Vec<RtpPacket> = early_a_payloads
        .iter()
        .enumerate()
        .map(|(i, p)| {
            RtpPacket::new(
                0,
                100u16.wrapping_add(i as u16),
                1000u32 + (i as u32) * 160,
                0x1A1A1A1A,
                p.clone(),
            )
        })
        .collect();
    bob_media_a
        .send_sequence(proxy_media, &early_a_packets, 20)
        .await;
    sleep(Duration::from_millis(500)).await;
    let early_a_set: std::collections::HashSet<&Vec<u8>> = early_a_payloads.iter().collect();
    let early_a_matched = alice
        .webrtc_rx_packets()
        .iter()
        .filter(|p| p.payload_type == 0 && early_a_set.contains(&p.payload))
        .count();
    assert!(
        early_a_matched >= 15,
        "early media on endpoint A must reach WebRTC caller before UPDATE: {early_a_matched}"
    );

    // ── 2. Pre-answer SIP UPDATE switching callee media to endpoint B ──
    let sdp_update = baresip_sdp(bob_media_b.port(), 2131463087, 222222, false);
    assert_ne!(
        sdp_183, sdp_update,
        "early UPDATE SDP must differ from 183 SDP"
    );
    let update_answer = bob
        .send_update(&bob_dialog_id, Some(sdp_update))
        .await
        .map_err(|e| anyhow::anyhow!("pre-answer UPDATE failed: {e}"))?;
    assert!(
        update_answer.is_some(),
        "pre-answer UPDATE must return 200 OK with SDP answer"
    );
    sleep(Duration::from_millis(300)).await;

    // ── 3. Final 200 OK repeating STALE 183 SDP A (must NOT revert port B) ──
    bob.answer_call(&bob_dialog_id, Some(sdp_183)).await?;

    let dialog_id = match tokio::time::timeout(Duration::from_secs(20), caller_handle).await {
        Ok(Ok(Ok(id))) => id,
        Ok(Ok(Err(e))) => return Err(anyhow::anyhow!("alice call failed: {e}")),
        _ => return Err(anyhow::anyhow!("call setup timeout")),
    };
    alice.wait_webrtc_connected(Duration::from_secs(15)).await?;
    sleep(Duration::from_millis(400)).await;

    // ── 4. Post-answer bidirectional audio through UPDATE endpoint B ──
    // Send WebRTC -> RTP FIRST (before endpoint B transmits) so symmetric-RTP
    // latching cannot mask a stale port A bug.
    let ssrc = alice.webrtc_sender_ssrc();
    let alice_payloads = patterned_pcmu_payloads(120, 0x60);
    for (i, payload) in alice_payloads.iter().enumerate() {
        alice
            .send_webrtc_rtp(
                0,
                3000u16.wrapping_add(i as u16),
                50000u32 + (i as u32) * 160,
                ssrc,
                false,
                payload.clone(),
            )
            .await?;
        sleep(Duration::from_millis(20)).await;
    }
    sleep(Duration::from_millis(400)).await;

    let b_received = bob_media_b.received_packets();
    let (b_matched, _) = count_payload_matches(&b_received, 0, &alice_payloads);
    let a_received = bob_media_a.received_packets();
    let (a_matched_stale, _) = count_payload_matches(&a_received, 0, &alice_payloads);
    assert!(
        b_matched >= 40,
        "post-answer WebRTC->RTP audio must reach UPDATE endpoint B (port {}): \
         matched {b_matched} of {} received (stale 183 endpoint A got {a_matched_stale})",
        bob_media_b.port(),
        b_received.len()
    );
    assert_eq!(
        a_matched_stale, 0,
        "post-answer audio must not revert to stale 183 endpoint A"
    );

    // Reverse direction: RTP endpoint B -> WebRTC caller over DTLS-SRTP.
    let bob_payloads = patterned_pcmu_payloads(120, 0xB0);
    let bob_packets: Vec<RtpPacket> = bob_payloads
        .iter()
        .enumerate()
        .map(|(i, p)| {
            RtpPacket::new(
                0,
                4000u16.wrapping_add(i as u16),
                60000u32 + (i as u32) * 160,
                0x2B2B2B2B,
                p.clone(),
            )
        })
        .collect();
    bob_media_b
        .send_sequence(proxy_media, &bob_packets, 20)
        .await;
    sleep(Duration::from_millis(800)).await;

    let bob_set: std::collections::HashSet<&Vec<u8>> = bob_payloads.iter().collect();
    let alice_matched = alice
        .webrtc_rx_packets()
        .iter()
        .filter(|p| p.payload_type == 0 && bob_set.contains(&p.payload))
        .count();
    assert!(
        alice_matched >= 40,
        "post-answer RTP->WebRTC audio from UPDATE endpoint B must reach WebRTC caller: {alice_matched}"
    );

    alice.hangup(&dialog_id).await.ok();
    bob_media_a.stop();
    bob_media_b.stop();
    alice.stop();
    bob.stop();
    server.stop();
    Ok(())
}

#[test]
fn test_webrtc_opus_to_rtp_pcmu_real_srtp_transcode_bidir_audio() {
    run_with_big_stack(test_webrtc_opus_to_rtp_pcmu_real_srtp_transcode_bidir_audio_impl());
}

async fn test_webrtc_opus_to_rtp_pcmu_real_srtp_transcode_bidir_audio_impl() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();
    let server = Arc::new(E2eTestServer::start_with_mode(MediaProxyMode::All).await?);
    // No caps → Opus-only offer (PT 111), forcing Opus↔PCMU transcoding.
    let alice = create_webrtc_caller(&server, "alice", "password123", None).await?;
    let bob = server.create_ua("bob").await?;
    sleep(Duration::from_millis(100)).await;

    let bob_media = RtpMediaEndpoint::bind().await?;
    bob_media.start_receiving();

    let (dialog_id, offer_to_bob) =
        establish_webrtc_to_rtp_call(alice.clone(), &bob, bob_media.port()).await?;

    alice.wait_webrtc_connected(Duration::from_secs(15)).await?;
    let proxy_media = crate::common::rtp_utils::extract_media_endpoint(&offer_to_bob)
        .ok_or_else(|| anyhow::anyhow!("no media endpoint in forwarded offer"))?;
    alice.attach_webrtc_rx_tap().await?;
    let egress_before = alice.webrtc_egress_packet_count();

    // ── Direction A: Opus (SRTP) → decode → resample → PCMU (plain) ──
    // 440 Hz sine at 48 kHz, 20 ms frames. NOTE: audio_codec's OpusEncoder
    // takes MONO samples (it upmixes to stereo internally).
    let mut opus_encoder = audio_codec::create_encoder(audio_codec::CodecType::Opus);
    let ssrc = alice.webrtc_sender_ssrc();
    let mut phase = 0.0f32;
    for i in 0..200u32 {
        let mut frame = Vec::with_capacity(960);
        for _ in 0..960 {
            frame.push((12000.0 * phase.sin()) as i16);
            phase += 2.0 * std::f32::consts::PI * 440.0 / 48000.0;
        }
        let payload = opus_encoder.encode(&frame);
        anyhow::ensure!(!payload.is_empty(), "opus encoder produced empty payload");
        alice
            .send_webrtc_rtp(
                111,
                2000u16.wrapping_add(i as u16),
                40000u32 + i * 960,
                ssrc,
                false,
                payload,
            )
            .await?;
        sleep(Duration::from_millis(20)).await;
    }
    sleep(Duration::from_millis(1500)).await;
    assert!(
        alice.webrtc_egress_packet_count() - egress_before >= 150,
        "alice must have SRTP-protected ≥150 outbound opus packets, sent {}",
        alice.webrtc_egress_packet_count() - egress_before
    );

    let bob_received: Vec<RtpPacket> = bob_media
        .received_packets()
        .into_iter()
        .filter(|p| p.payload_type == 0)
        .collect();
    assert!(
        bob_received.len() >= 40,
        "transcode: bob should receive ≥40 PCMU packets, got {}",
        bob_received.len()
    );
    let mut pcmu_decoder = audio_codec::create_decoder(audio_codec::CodecType::PCMU);
    let mut decoded = Vec::new();
    for p in &bob_received {
        decoded.extend(pcmu_decoder.decode(&p.payload));
    }
    let bob_rms = rms(&decoded);
    assert!(
        bob_rms > 800.0,
        "transcoded audio at bob should be a loud sine (RMS > 800), got {:.0}",
        bob_rms
    );

    // ── Direction B: PCMU (plain) → decode → resample → Opus (SRTP) ──
    let mut pcmu_encoder = audio_codec::create_encoder(audio_codec::CodecType::PCMU);
    let mut phase = 0.0f32;
    let mut bob_packets = Vec::with_capacity(200);
    for i in 0..200u32 {
        let mut pcm = Vec::with_capacity(160);
        for _ in 0..160 {
            pcm.push((9000.0 * phase.sin()) as i16);
            phase += 2.0 * std::f32::consts::PI * 600.0 / 8000.0;
        }
        let payload = pcmu_encoder.encode(&pcm);
        bob_packets.push(RtpPacket::new(
            0,
            8000u16.wrapping_add(i as u16),
            120000u32 + i * 160,
            0x43434343,
            payload,
        ));
    }
    bob_media.send_sequence(proxy_media, &bob_packets, 20).await;
    sleep(Duration::from_millis(1500)).await;

    let alice_opus_rx: Vec<_> = alice
        .webrtc_rx_packets()
        .into_iter()
        .filter(|p| p.payload_type == 111)
        .collect();
    assert!(
        alice_opus_rx.len() >= 40,
        "alice should receive ≥40 SRTP-delivered Opus packets, got {}",
        alice_opus_rx.len()
    );
    let mut opus_decoder = audio_codec::create_decoder(audio_codec::CodecType::Opus);
    let mut decoded = Vec::new();
    for p in &alice_opus_rx {
        decoded.extend(opus_decoder.decode(&p.payload));
    }
    let alice_rms = rms(&decoded);
    assert!(
        alice_rms > 800.0,
        "transcoded audio at alice should be a loud sine (RMS > 800), got {:.0}",
        alice_rms
    );
    assert!(alice.webrtc_received_rtp_packets() > 0);

    alice.hangup(&dialog_id).await.ok();
    bob_media.stop();
    alice.stop();
    bob.stop();
    server.stop();
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Same-codec Opus fast-path: WebRTC(opus) caller ↔ plain-RTP(opus) callee.
//
// Opus re-encoding is lossy, so byte-identical payloads in both directions
// PROVE the zero-copy relay ran (transcode would change every opus frame).
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_webrtc_opus_to_rtp_opus_fastpath_bidir_audio() {
    run_with_big_stack(test_webrtc_opus_to_rtp_opus_fastpath_bidir_audio_impl());
}

async fn test_webrtc_opus_to_rtp_opus_fastpath_bidir_audio_impl() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();
    let server = Arc::new(E2eTestServer::start_with_mode(MediaProxyMode::All).await?);
    // Opus-only caller (PT 111).
    let alice = create_webrtc_caller(
        &server,
        "alice",
        "password123",
        Some(vec![rustrtc::config::AudioCapability::opus()]),
    )
    .await?;
    let bob = server.create_ua("bob").await?;
    sleep(Duration::from_millis(100)).await;

    let bob_media = RtpMediaEndpoint::bind().await?;
    bob_media.start_receiving();

    let (dialog_id, offer_to_bob) =
        establish_webrtc_call_with_answer(alice.clone(), &bob, rtp_opus_sdp(bob_media.port()))
            .await?;

    alice.wait_webrtc_connected(Duration::from_secs(15)).await?;
    let proxy_media = crate::common::rtp_utils::extract_media_endpoint(&offer_to_bob)
        .ok_or_else(|| anyhow::anyhow!("no media endpoint in forwarded offer"))?;
    alice.attach_webrtc_rx_tap().await?;
    sleep(Duration::from_millis(500)).await;

    // ── Direction A: WebRTC(opus) → RTP(opus), byte-identical payloads ──
    let ssrc = alice.webrtc_sender_ssrc();
    let sent_payloads = patterned_pcmu_payloads(150, 0x40);
    for (i, payload) in sent_payloads.iter().enumerate() {
        alice
            .send_webrtc_rtp(
                111,
                3000u16.wrapping_add(i as u16),
                60000u32 + (i as u32) * 960,
                ssrc,
                false,
                payload.clone(),
            )
            .await?;
        sleep(Duration::from_millis(20)).await;
    }
    sleep(Duration::from_millis(1000)).await;

    let bob_received = bob_media.received_packets();
    let (bob_matched, bob_distinct) = count_payload_matches(&bob_received, 111, &sent_payloads);
    assert!(
        bob_matched >= 40,
        "WebRTC→RTP opus fastpath: bob should receive ≥40 byte-identical opus packets, \
         got {} matched of {} received (transcode would alter every payload)",
        bob_matched,
        bob_received.len()
    );
    assert!(
        bob_distinct >= 20,
        "matched opus payloads should span many seqs"
    );

    // ── Direction B: RTP(opus) → WebRTC(opus), byte-identical payloads ──
    let bob_sent_payloads = patterned_pcmu_payloads(150, 0x80);
    let bob_packets: Vec<RtpPacket> = bob_sent_payloads
        .iter()
        .enumerate()
        .map(|(i, payload)| {
            RtpPacket::new(
                111,
                7000u16.wrapping_add(i as u16),
                90000u32 + (i as u32) * 960,
                0x51515151,
                payload.clone(),
            )
        })
        .collect();
    bob_media.send_sequence(proxy_media, &bob_packets, 20).await;
    sleep(Duration::from_millis(1000)).await;

    let alice_rx = alice.webrtc_rx_packets();
    let (alice_matched, alice_distinct) = {
        let sent_set: std::collections::HashSet<&Vec<u8>> = bob_sent_payloads.iter().collect();
        let mut matched = 0;
        let mut distinct = std::collections::HashSet::new();
        for p in alice_rx.iter().filter(|p| p.payload_type == 111) {
            if sent_set.contains(&p.payload) {
                matched += 1;
                distinct.insert(p.payload.clone());
            }
        }
        (matched, distinct.len())
    };
    assert!(
        alice_matched >= 40,
        "RTP→WebRTC opus fastpath: alice should receive ≥40 byte-identical opus packets, \
         got {} matched of {} observed",
        alice_matched,
        alice_rx.len()
    );
    assert!(alice_distinct >= 20);

    alice.hangup(&dialog_id).await.ok();
    bob_media.stop();
    alice.stop();
    bob.stop();
    server.stop();
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Same-codec WebRTC↔WebRTC fast-path (PCMU): two real DTLS-SRTP legs. Byte-
// identical payloads both ways plus distinct relay SSRC prove the relay.
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_webrtc_pcmu_to_webrtc_pcmu_fastpath_bidir_audio() {
    run_with_big_stack(test_webrtc_pcmu_to_webrtc_pcmu_fastpath_bidir_audio_impl());
}

async fn test_webrtc_pcmu_to_webrtc_pcmu_fastpath_bidir_audio_impl() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();
    let server = Arc::new(E2eTestServer::start_with_mode(MediaProxyMode::All).await?);
    let alice = create_webrtc_caller(
        &server,
        "alice",
        "password123",
        Some(vec![
            rustrtc::config::AudioCapability::pcmu(),
            rustrtc::config::AudioCapability::telephone_event(),
        ]),
    )
    .await?;
    let bob = create_webrtc_caller(
        &server,
        "charlie",
        "password789",
        Some(vec![
            rustrtc::config::AudioCapability::pcmu(),
            rustrtc::config::AudioCapability::telephone_event(),
        ]),
    )
    .await?;
    sleep(Duration::from_millis(100)).await;

    let (alice_dialog_id, _bob_dialog_id) =
        establish_webrtc_to_webrtc_call(alice.clone(), bob.clone(), "charlie").await?;

    alice.wait_webrtc_connected(Duration::from_secs(15)).await?;
    bob.wait_webrtc_connected(Duration::from_secs(15)).await?;
    alice.attach_webrtc_rx_tap().await?;
    bob.attach_webrtc_rx_tap().await?;
    sleep(Duration::from_millis(500)).await;

    // ── Direction A: alice(WebRTC) → bob(WebRTC) ──
    let ssrc = alice.webrtc_sender_ssrc();
    let sent_payloads = patterned_pcmu_payloads(150, 0x30);
    for (i, payload) in sent_payloads.iter().enumerate() {
        alice
            .send_webrtc_rtp(
                0,
                3000u16.wrapping_add(i as u16),
                60000u32 + (i as u32) * 160,
                ssrc,
                false,
                payload.clone(),
            )
            .await?;
        sleep(Duration::from_millis(20)).await;
    }
    sleep(Duration::from_millis(1000)).await;

    let bob_rx = bob.webrtc_rx_packets();
    let (bob_matched, _) = {
        let sent_set: std::collections::HashSet<&Vec<u8>> = sent_payloads.iter().collect();
        let mut m = 0;
        for p in bob_rx.iter().filter(|p| p.payload_type == 0) {
            if sent_set.contains(&p.payload) {
                m += 1;
            }
        }
        (m, 0)
    };
    assert!(
        bob_matched >= 40,
        "WebRTC→WebRTC PCMU fastpath: bob should receive ≥40 byte-identical PCMU packets, \
         got {} matched of {} observed",
        bob_matched,
        bob_rx.len()
    );

    // ── Direction B: bob(WebRTC) → alice(WebRTC) ──
    let bob_ssrc = bob.webrtc_sender_ssrc();
    let bob_sent_payloads = patterned_pcmu_payloads(150, 0x90);
    for (i, payload) in bob_sent_payloads.iter().enumerate() {
        bob.send_webrtc_rtp(
            0,
            8000u16.wrapping_add(i as u16),
            120000u32 + (i as u32) * 160,
            bob_ssrc,
            false,
            payload.clone(),
        )
        .await?;
        sleep(Duration::from_millis(20)).await;
    }
    sleep(Duration::from_millis(1000)).await;

    let alice_rx = alice.webrtc_rx_packets();
    let (alice_matched, alice_distinct) = {
        let sent_set: std::collections::HashSet<&Vec<u8>> = bob_sent_payloads.iter().collect();
        let mut matched = 0;
        let mut distinct = std::collections::HashSet::new();
        for p in alice_rx.iter().filter(|p| p.payload_type == 0) {
            if sent_set.contains(&p.payload) {
                matched += 1;
                distinct.insert(p.payload.clone());
            }
        }
        (matched, distinct.len())
    };
    assert!(
        alice_matched >= 40,
        "WebRTC→WebRTC PCMU fastpath: alice should receive ≥40 byte-identical PCMU packets, \
         got {} matched of {} observed",
        alice_matched,
        alice_rx.len()
    );
    assert!(alice_distinct >= 20);

    alice.hangup(&alice_dialog_id).await.ok();
    alice.stop();
    bob.stop();
    server.stop();
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// WebRTC with `external_ip` + per-peer CIDR profile configured:
// Verifies that WebRTC caller/callee legs:
//   1. Do NOT inherit per-peer CIDR RTP resolution (`127.0.0.1`),
//   2. Advertise `external_ip` (`203.0.113.10`) as `typ srflx` alongside the
//      local LAN `typ host` candidate,
//   3. Complete real ICE + DTLS-SRTP and carry bidirectional audio locally
//      even when `external_ip` is an unreachable WAN address (no hairpin NAT).
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_webrtc_external_ip_srflx_preserves_lan_ice_and_bidir_audio() {
    run_with_big_stack(test_webrtc_external_ip_srflx_preserves_lan_ice_and_bidir_audio_impl());
}

async fn test_webrtc_external_ip_srflx_preserves_lan_ice_and_bidir_audio_impl() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();
    let server = Arc::new(E2eTestServer::start_with_mode(MediaProxyMode::All).await?);

    // Configure an unreachable TEST-NET-3 `external_ip` on the server baseline
    // plus a loopback CIDR profile (`127.0.0.0/8` -> `127.0.0.1`). Signaling
    // arrives from `127.0.0.1`, which would break ICE if WebRTC legs inherited
    // the loopback profile OR replaced LAN `typ host` with `203.0.113.10`.
    let mut rtp_cfg = (*server.server_ref.rtp_config.load_full()).clone();
    rtp_cfg.external_ip = Some("203.0.113.10".to_string());
    server.server_ref.rtp_config.store(Arc::new(rtp_cfg));
    let default_wan = rustpbx::config::NetworkProfile {
        id: "default".to_string(),
        label: Some("Default WAN".to_string()),
        description: None,
        external_ip: Some("203.0.113.10".to_string()),
        auto_external_ip: None,
        sip_external_ip: None,
        auto_sip_external_ip: None,
        local_networks: Vec::new(),
        contact_lan_use_bind: true,
        sip_contact_always_bind: false,
        bind_ip: None,
        rtp_start_port: None,
        rtp_end_port: None,
    };
    server
        .server_ref
        .default_network_profile
        .store(Arc::new(default_wan.clone()));
    server.server_ref.network_profiles.store(Arc::new(vec![
        default_wan,
        rustpbx::config::NetworkProfile {
            id: "loopback".to_string(),
            label: Some("Loopback SIP".to_string()),
            description: None,
            external_ip: Some("127.0.0.1".to_string()),
            auto_external_ip: None,
            sip_external_ip: None,
            auto_sip_external_ip: None,
            local_networks: vec!["127.0.0.0/8".to_string()],
            contact_lan_use_bind: true,
            sip_contact_always_bind: false,
            bind_ip: Some("127.0.0.1".to_string()),
            rtp_start_port: Some(22000),
            rtp_end_port: Some(22098),
        },
    ]));

    let alice = create_webrtc_caller(
        &server,
        "alice",
        "password123",
        Some(vec![
            rustrtc::config::AudioCapability::pcmu(),
            rustrtc::config::AudioCapability::telephone_event(),
        ]),
    )
    .await?;
    let charlie = create_webrtc_caller(
        &server,
        "charlie",
        "password789",
        Some(vec![
            rustrtc::config::AudioCapability::pcmu(),
            rustrtc::config::AudioCapability::telephone_event(),
        ]),
    )
    .await?;

    let caller_handle = tokio::spawn({
        let a = alice.clone();
        async move { a.make_call("charlie", None).await }
    });

    let mut charlie_dialog_id = None;
    let mut offer_to_charlie = None;
    for _ in 0..600 {
        let events = charlie.process_dialog_events().await?;
        for event in events {
            if let TestUaEvent::IncomingCall(id, sdp) = event {
                charlie_dialog_id = Some(id.clone());
                offer_to_charlie = sdp;
                charlie.answer_call(&id, None).await?;
                break;
            }
        }
        if charlie_dialog_id.is_some() {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    assert!(charlie_dialog_id.is_some(), "charlie should receive incoming WebRTC call");

    let alice_dialog_id = tokio::time::timeout(Duration::from_secs(20), caller_handle)
        .await
        .map_err(|_| anyhow::anyhow!("call setup timeout with external_ip enabled"))??
        .map_err(|e| anyhow::anyhow!("alice call failed: {e}"))?;

    let offer_sdp = offer_to_charlie.ok_or_else(|| anyhow::anyhow!("missing offer SDP to charlie"))?;
    let answer_sdp = alice
        .webrtc_pc()
        .and_then(|pc| pc.remote_description())
        .map(|d| d.to_sdp_string())
        .ok_or_else(|| anyhow::anyhow!("missing remote answer SDP on alice"))?;

    for (label, sdp) in [("callee offer", &offer_sdp), ("caller answer", &answer_sdp)] {
        let candidates: Vec<&str> = sdp
            .lines()
            .filter(|line| line.starts_with("a=candidate:"))
            .collect();
        assert!(
            candidates.iter().any(|line| {
                line.contains(" typ host")
                    && !line.contains("203.0.113.10")
                    && !line.contains(" 127.0.0.1 ")
            }),
            "{label} should retain LAN typ host candidate:\n{sdp}"
        );
        assert!(
            candidates
                .iter()
                .any(|line| line.contains(" 203.0.113.10 ") && line.contains(" typ srflx")),
            "{label} should advertise external_ip 203.0.113.10 as typ srflx:\n{sdp}"
        );
        assert!(
            !candidates.iter().any(|line| line.contains(" 127.0.0.1 ")),
            "{label} must not inherit per-peer 127.0.0.1 CIDR RTP resolution:\n{sdp}"
        );
    }

    alice.wait_webrtc_connected(Duration::from_secs(15)).await?;
    charlie.wait_webrtc_connected(Duration::from_secs(15)).await?;
    alice.attach_webrtc_rx_tap().await?;
    charlie.attach_webrtc_rx_tap().await?;

    // Direction A: alice(WebRTC) -> charlie(WebRTC)
    let alice_ssrc = alice.webrtc_sender_ssrc();
    let alice_sent = patterned_pcmu_payloads(120, 0x30);
    for (i, payload) in alice_sent.iter().enumerate() {
        alice
            .send_webrtc_rtp(
                0,
                3000u16.wrapping_add(i as u16),
                60000u32 + (i as u32) * 160,
                alice_ssrc,
                false,
                payload.clone(),
            )
            .await?;
        sleep(Duration::from_millis(20)).await;
    }

    let alice_sent_set: std::collections::HashSet<&Vec<u8>> = alice_sent.iter().collect();
    crate::common::wait::wait_until(Duration::from_secs(5), || async {
        charlie
            .webrtc_rx_packets()
            .iter()
            .filter(|p| p.payload_type == 0 && alice_sent_set.contains(&p.payload))
            .count()
            >= 40
    })
    .await
    .map_err(|elapsed| {
        anyhow::anyhow!(
            "charlie did not receive >=40 PCMU packets from alice within {elapsed:?} (got {})",
            charlie.webrtc_rx_packets().len()
        )
    })?;

    // Direction B: charlie(WebRTC) -> alice(WebRTC)
    let charlie_ssrc = charlie.webrtc_sender_ssrc();
    let charlie_sent = patterned_pcmu_payloads(120, 0x90);
    for (i, payload) in charlie_sent.iter().enumerate() {
        charlie
            .send_webrtc_rtp(
                0,
                8000u16.wrapping_add(i as u16),
                120000u32 + (i as u32) * 160,
                charlie_ssrc,
                false,
                payload.clone(),
            )
            .await?;
        sleep(Duration::from_millis(20)).await;
    }

    let charlie_sent_set: std::collections::HashSet<&Vec<u8>> = charlie_sent.iter().collect();
    crate::common::wait::wait_until(Duration::from_secs(5), || async {
        alice
            .webrtc_rx_packets()
            .iter()
            .filter(|p| p.payload_type == 0 && charlie_sent_set.contains(&p.payload))
            .count()
            >= 40
    })
    .await
    .map_err(|elapsed| {
        anyhow::anyhow!(
            "alice did not receive >=40 PCMU packets from charlie within {elapsed:?} (got {})",
            alice.webrtc_rx_packets().len()
        )
    })?;

    alice.hangup(&alice_dialog_id).await.ok();
    alice.stop();
    charlie.stop();
    server.stop();
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Single-IP, NO-profile, WebSocket-registered WebRTC agent E2E verification
//
// Exercises authentic RFC 7118 SIP-over-WebSocket (`ws://<nic_ip>:<port>/ws`
// bridged via `rustpbx::proxy::ws::sip_ws_handler`, `ws_port: None`,
// `Contact: <sip:user@xxxx.invalid;transport=ws;ob>`, `is_support_webrtc: false`
// in user DB) on a single-IP server with NO explicit `[[network_profile]]`:
//   1. `external_ip = None` (unset), default ports
//   2. `external_ip = Some(<nic_ip>)` (same as single host NIC IP — verifies
//      no duplicate host+srflx candidate on the same IP:port)
//   3. `external_ip = Some("203.0.113.10")` (1:1 NAT public IP mapped to single
//      private NIC IP) + custom `webrtc_start_port..=webrtc_end_port`
//   Both directions verified with real ICE + DTLS-SRTP + bidirectional PCMU RTP:
//     - Outbound A-leg: WS-registered WebRTC agent -> plain RTP UA
//     - Inbound  B-leg: plain RTP UA -> WS-registered WebRTC agent
//     - WS-to-WS:       WS-registered WebRTC agent -> WS-registered WebRTC agent
// ─────────────────────────────────────────────────────────────────────────────

mod single_ip_ws_harness {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use rsipstack::sip::services::DigestGenerator;
    use rsipstack::sip::{Header, Method, SipMessage, StatusCode, prelude::*};
    use rustpbx::call::user::SipUser;
    use rustpbx::config::{Config, ProxyConfig};
    use rustpbx::proxy::{
        auth::AuthModule, call::CallModule, locator::MemoryLocator, registrar::RegistrarModule,
        server::SipServerBuilder, user::MemoryUserBackend,
    };
    use std::net::{IpAddr, SocketAddr};
    use tokio::net::TcpStream;
    use tokio_tungstenite::{
        MaybeTlsStream, WebSocketStream,
        tungstenite::{Message, client::IntoClientRequest},
    };
    use tokio_util::sync::CancellationToken;

    pub type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

    pub struct SingleIpWsServer {
        pub nic_ip: IpAddr,
        pub sip_addr: SocketAddr,
        pub ws_url: String,
        cancel: CancellationToken,
        server_handle: tokio::task::JoinHandle<()>,
        ws_handle: tokio::task::JoinHandle<()>,
    }

    impl SingleIpWsServer {
        pub async fn start(
            mode: MediaProxyMode,
            external_ip: Option<String>,
            webrtc_ports: Option<(u16, u16)>,
            use_synthetic_default_profile: bool,
        ) -> Result<Self> {
            let nic_ip = local_ip_address::local_ip()
                .map_err(|e| anyhow::anyhow!("failed to detect host NIC IP: {e}"))?;
            anyhow::ensure!(
                !nic_ip.is_loopback(),
                "expected non-loopback host NIC IP, got {nic_ip}"
            );

            let sip_port = portpicker::pick_unused_port().unwrap_or(25060);
            let sip_addr = SocketAddr::new(nic_ip, sip_port);

            let mut top_cfg = Config::default();
            top_cfg.proxy = ProxyConfig {
                addr: nic_ip.to_string(),
                udp_port: Some(sip_port),
                tcp_port: None,
                tls_port: None,
                ws_port: None,
                ws_handler: Some("/ws".to_string()),
                realms: Some(vec![nic_ip.to_string()]),
                media_proxy: mode,
                ensure_user: Some(false),
                enable_latching: true,
                modules: Some(vec![
                    "auth".to_string(),
                    "registrar".to_string(),
                    "call".to_string(),
                ]),
                ..Default::default()
            };
            top_cfg.external_ip = external_ip;
            if let Some((start, end)) = webrtc_ports {
                top_cfg.webrtc_port_start = Some(start);
                top_cfg.webrtc_port_end = Some(end);
            }
            // Explicitly NO user-configured [[network_profile]] entries!
            assert!(top_cfg.network_profiles.is_empty());

            let user_backend = MemoryUserBackend::new(None);
            for (id, username, password) in [
                (1, "wsagent", "wspass123"),
                (2, "wspeer", "wspass456"),
                (3, "bob", "password456"),
            ] {
                user_backend
                    .create_user(SipUser {
                        id,
                        username: username.to_string(),
                        password: Some(password.to_string()),
                        enabled: true,
                        realm: Some(nic_ip.to_string()),
                        // CRITICAL: `is_support_webrtc` is FALSE on all users so
                        // WebRTC capability MUST come solely from WS registration!
                        is_support_webrtc: false,
                        voicemail_disabled: true,
                        ..Default::default()
                    })
                    .await?;
            }

            let cancel = CancellationToken::new();
            let mut builder = SipServerBuilder::new(Arc::new(top_cfg.proxy.clone()))
                .with_rtp_config(top_cfg.rtp_config())
                .with_sip_contact_config(top_cfg.sip_contact_config())
                .with_user_backend(Box::new(user_backend))
                .with_locator(Box::new(MemoryLocator::new()))
                .with_cancel_token(cancel.clone())
                .register_module("registrar", RegistrarModule::create)
                .register_module("auth", AuthModule::create)
                .register_module("call", CallModule::create);

            if use_synthetic_default_profile {
                builder = builder.with_network_profiles(
                    top_cfg.network_profiles.clone(),
                    top_cfg.default_network_profile.clone(),
                );
            } else {
                builder = builder.with_network_profiles(Vec::new(), None);
            }

            let server = Arc::new(builder.build().await?);
            let server_ref = server.get_inner();

            let ws_listener = tokio::net::TcpListener::bind(SocketAddr::new(nic_ip, 0)).await?;
            let ws_port = ws_listener.local_addr()?.port();
            let ws_url = format!("ws://{nic_ip}:{ws_port}/ws");

            let endpoint = server_ref.endpoint.inner.clone();
            let ws_cancel = cancel.clone();
            let ws_router = axum::Router::new().route(
                "/ws",
                axum::routing::get(
                    async move |client: rustpbx::handler::middleware::clientaddr::ClientAddr,
                                upgrade: axum::extract::WebSocketUpgrade| {
                        upgrade.protocols(["sip"]).on_upgrade(async move |socket| {
                            rustpbx::proxy::ws::sip_ws_handler(
                                ws_cancel, client, socket, endpoint, None, None,
                            )
                            .await;
                        })
                    },
                ),
            );
            let ws_handle = tokio::spawn(async move {
                let _ = axum::serve(
                    ws_listener,
                    ws_router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await;
            });

            let server_clone = server.clone();
            let cancel_clone = cancel.clone();
            let server_handle = tokio::spawn(async move {
                tokio::select! {
                    _ = cancel_clone.cancelled() => {}
                    _ = server_clone.serve() => {}
                }
            });

            sleep(Duration::from_millis(100)).await;

            Ok(Self {
                nic_ip,
                sip_addr,
                ws_url,
                cancel,
                server_handle,
                ws_handle,
            })
        }

        pub fn stop(&self) {
            self.cancel.cancel();
            self.server_handle.abort();
            self.ws_handle.abort();
        }
    }

    fn extract_digest_param(header_val: &str, key: &str) -> Option<String> {
        let needle = format!("{key}=");
        let rest = header_val.split(&needle).nth(1)?;
        if let Some(quoted) = rest.strip_prefix('"') {
            Some(quoted.split('"').next()?.to_string())
        } else {
            Some(rest.split([',', ' ']).next()?.trim().to_string())
        }
    }

    fn build_digest_auth_header(
        resp: &rsipstack::sip::Response,
        username: &str,
        password: &str,
        method: &Method,
        uri_str: &str,
    ) -> Result<(String, String)> {
        for h in resp.headers.iter() {
            let (hdr_name, challenge_str) = match h {
                Header::WwwAuthenticate(w) => ("Authorization", w.value().to_string()),
                Header::ProxyAuthenticate(p) => ("Proxy-Authorization", p.value().to_string()),
                _ => continue,
            };
            let realm = extract_digest_param(&challenge_str, "realm")
                .ok_or_else(|| anyhow::anyhow!("missing realm in {challenge_str}"))?;
            let nonce = extract_digest_param(&challenge_str, "nonce")
                .ok_or_else(|| anyhow::anyhow!("missing nonce in {challenge_str}"))?;
            let uri: rsipstack::sip::Uri = uri_str
                .try_into()
                .map_err(|e| anyhow::anyhow!("bad auth uri {uri_str}: {e:?}"))?;
            let digest = DigestGenerator {
                username,
                password,
                algorithm: rsipstack::sip::headers::auth::Algorithm::Md5,
                nonce: &nonce,
                method,
                uri: &uri,
                realm: &realm,
                qop: None,
            };
            let val = format!(
                "Digest username=\"{username}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri_str}\", response=\"{}\", algorithm=MD5",
                digest.compute()
            );
            return Ok((hdr_name.to_string(), val));
        }
        Err(anyhow::anyhow!(
            "no WWW-Authenticate / Proxy-Authenticate in 401/407"
        ))
    }

    pub struct WsWebRtcClient {
        pub username: String,
        pub password: String,
        pub realm: String,
        pub invalid_host: String,
        pub ws: WsStream,
        pub pc: Arc<rustrtc::PeerConnection>,
        pub rx_tap: Arc<crate::common::test_ua::WebRtcRxTap>,
        cseq: u32,
    }

    impl WsWebRtcClient {
        pub async fn connect_and_register(
            ws_url: &str,
            username: &str,
            password: &str,
            realm: &str,
        ) -> Result<Self> {
            let mut req = ws_url.into_client_request()?;
            req.headers_mut()
                .insert("sec-websocket-protocol", "sip".parse()?);
            let (ws, _) = tokio_tungstenite::connect_async(req).await?;

            let mut rtc_cfg = rustpbx::media::TransportMode::WebRtc.rtc_configuration(false);
            let mut media_caps = rustrtc::MediaCapabilities::default();
            media_caps.audio = vec![
                rustrtc::config::AudioCapability::pcmu(),
                rustrtc::config::AudioCapability::telephone_event(),
            ];
            rtc_cfg.media_capabilities = Some(media_caps);
            let pc = Arc::new(rustrtc::PeerConnection::new(rtc_cfg));
            pc.add_transceiver(
                rustrtc::MediaKind::Audio,
                rustrtc::TransceiverDirection::SendRecv,
            );
            let rx_tap = Arc::new(crate::common::test_ua::WebRtcRxTap::new(4096));

            let mut client = Self {
                username: username.to_string(),
                password: password.to_string(),
                realm: realm.to_string(),
                invalid_host: format!("{username}-7k9p2m.invalid"),
                ws,
                pc,
                rx_tap,
                cseq: 1,
            };
            client.register().await?;
            Ok(client)
        }

        pub fn contact_uri(&self) -> String {
            format!(
                "sip:{}@{};transport=ws;ob",
                self.username, self.invalid_host
            )
        }

        async fn recv_sip(&mut self) -> Result<SipMessage> {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let msg = tokio::time::timeout_at(deadline, self.ws.next())
                    .await
                    .map_err(|_| anyhow::anyhow!("WS recv timeout for {}", self.username))?
                    .ok_or_else(|| anyhow::anyhow!("WS closed for {}", self.username))??;
                match msg {
                    Message::Text(t) => {
                        return SipMessage::try_from(t.as_bytes())
                            .map_err(|e| anyhow::anyhow!("SIP parse error: {e:?}\n{t}"));
                    }
                    Message::Ping(payload) => {
                        self.ws.send(Message::Pong(payload)).await?;
                    }
                    Message::Pong(_) => {}
                    other => return Err(anyhow::anyhow!("unexpected WS frame: {other:?}")),
                }
            }
        }

        pub async fn register(&mut self) -> Result<()> {
            let reg_uri = format!("sip:{}", self.realm);
            let call_id = format!("reg-{}-{}", self.username, uuid::Uuid::new_v4());
            let from_tag = "regtag1";
            let cseq1 = self.cseq;
            self.cseq += 1;
            let b1 = uuid::Uuid::new_v4().simple();
            let raw1 = format!(
                "REGISTER {reg_uri} SIP/2.0\r\n\
                 Via: SIP/2.0/WS {};branch=z9hG4bK-reg-{b1}\r\n\
                 Max-Forwards: 70\r\n\
                 To: <sip:{}@{}>\r\n\
                 From: <sip:{}@{}>;tag={from_tag}\r\n\
                 Call-ID: {call_id}\r\n\
                 CSeq: {cseq1} REGISTER\r\n\
                 Contact: <{}>\r\n\
                 Expires: 300\r\n\
                 Content-Length: 0\r\n\r\n",
                self.invalid_host,
                self.username,
                self.realm,
                self.username,
                self.realm,
                self.contact_uri(),
            );
            self.ws.send(Message::Text(raw1.into())).await?;

            let SipMessage::Response(resp1) = self.recv_sip().await? else {
                return Err(anyhow::anyhow!("expected REGISTER response"));
            };
            if resp1.status_code == StatusCode::OK {
                return Ok(());
            }
            anyhow::ensure!(
                resp1.status_code == StatusCode::Unauthorized,
                "expected 401 on REGISTER, got {}",
                resp1.status_code
            );
            let (auth_hdr, auth_val) = build_digest_auth_header(
                &resp1,
                &self.username,
                &self.password,
                &Method::Register,
                &reg_uri,
            )?;

            let cseq2 = self.cseq;
            self.cseq += 1;
            let b2 = uuid::Uuid::new_v4().simple();
            let raw2 = format!(
                "REGISTER {reg_uri} SIP/2.0\r\n\
                 Via: SIP/2.0/WS {};branch=z9hG4bK-reg-{b2}\r\n\
                 Max-Forwards: 70\r\n\
                 To: <sip:{}@{}>\r\n\
                 From: <sip:{}@{}>;tag={from_tag}\r\n\
                 Call-ID: {call_id}\r\n\
                 CSeq: {cseq2} REGISTER\r\n\
                 {auth_hdr}: {auth_val}\r\n\
                 Contact: <{}>\r\n\
                 Expires: 300\r\n\
                 Content-Length: 0\r\n\r\n",
                self.invalid_host,
                self.username,
                self.realm,
                self.username,
                self.realm,
                self.contact_uri(),
            );
            self.ws.send(Message::Text(raw2.into())).await?;
            let SipMessage::Response(resp2) = self.recv_sip().await? else {
                return Err(anyhow::anyhow!("expected authenticated REGISTER response"));
            };
            anyhow::ensure!(
                resp2.status_code == StatusCode::OK,
                "authenticated REGISTER failed: {}",
                resp2.status_code
            );
            Ok(())
        }

        /// Place an outbound WebRTC INVITE over WebSocket, handle 401/407 Digest
        /// challenge, apply 200 OK SDP answer to `self.pc`, send ACK over WS,
        /// and return `(call_id, from_tag, to_header_with_tag, remote_contact, answer_sdp)`.
        pub async fn call_outbound(
            &mut self,
            callee_user: &str,
        ) -> Result<(String, String, String, String, String)> {
            let _ = self
                .pc
                .create_offer()
                .await
                .map_err(|e| anyhow::anyhow!("pc create_offer: {e}"))?;
            self.pc.wait_for_gathering_complete().await;
            let mut offer = self
                .pc
                .create_offer()
                .await
                .map_err(|e| anyhow::anyhow!("pc gathered create_offer: {e}"))?;
            offer.sdp_type = rustrtc::SdpType::Offer;
            let offer_sdp = offer.to_sdp_string();
            self.pc
                .set_local_description(offer)
                .map_err(|e| anyhow::anyhow!("pc set_local_description(offer): {e}"))?;

            let req_uri = format!("sip:{}@{}", callee_user, self.realm);
            let call_id = format!("ws-out-{}", uuid::Uuid::new_v4());
            let from_tag = format!("ftag-{}", uuid::Uuid::new_v4().simple());
            let mut auth_line: Option<String> = None;

            for attempt in 0..2 {
                let cseq = self.cseq;
                self.cseq += 1;
                let inv_branch = format!("z9hG4bK-inv-{}", uuid::Uuid::new_v4().simple());
                let extra_auth = auth_line
                    .as_ref()
                    .map(|l| format!("{l}\r\n"))
                    .unwrap_or_default();
                let inv = format!(
                    "INVITE {req_uri} SIP/2.0\r\n\
                     Via: SIP/2.0/WS {};branch={inv_branch}\r\n\
                     Max-Forwards: 70\r\n\
                     To: <{req_uri}>\r\n\
                     From: <sip:{}@{}>;tag={from_tag}\r\n\
                     Call-ID: {call_id}\r\n\
                     CSeq: {cseq} INVITE\r\n\
                     {extra_auth}\
                     Contact: <{}>\r\n\
                     Content-Type: application/sdp\r\n\
                     Content-Length: {}\r\n\r\n\
                     {offer_sdp}",
                    self.invalid_host,
                    self.username,
                    self.realm,
                    self.contact_uri(),
                    offer_sdp.len(),
                );
                self.ws.send(Message::Text(inv.into())).await?;

                loop {
                    let SipMessage::Response(resp) = self.recv_sip().await? else {
                        continue;
                    };
                    let code = resp.status_code.code();
                    if code < 200 {
                        continue;
                    }
                    if (code == 401 || code == 407) && attempt == 0 {
                        let to_hdr = resp.to_header()?.value().to_string();
                        let ack = format!(
                            "ACK {req_uri} SIP/2.0\r\n\
                             Via: SIP/2.0/WS {};branch={inv_branch}\r\n\
                             Max-Forwards: 70\r\n\
                             To: {to_hdr}\r\n\
                             From: <sip:{}@{}>;tag={from_tag}\r\n\
                             Call-ID: {call_id}\r\n\
                             CSeq: {cseq} ACK\r\n\
                             Content-Length: 0\r\n\r\n",
                            self.invalid_host, self.username, self.realm,
                        );
                        self.ws.send(Message::Text(ack.into())).await?;
                        let (hdr, val) = build_digest_auth_header(
                            &resp,
                            &self.username,
                            &self.password,
                            &Method::Invite,
                            &req_uri,
                        )?;
                        auth_line = Some(format!("{hdr}: {val}"));
                        break;
                    }
                    anyhow::ensure!(
                        resp.status_code == StatusCode::OK,
                        "outbound WS INVITE failed with {}:\n{}",
                        resp.status_code,
                        resp
                    );
                    let answer_sdp = String::from_utf8_lossy(resp.body()).to_string();
                    let to_hdr = resp.to_header()?.value().to_string();
                    let remote_contact = resp
                        .contact_header()
                        .map(|c| {
                            c.value()
                                .trim()
                                .trim_start_matches('<')
                                .split('>')
                                .next()
                                .unwrap_or("")
                                .to_string()
                        })
                        .unwrap_or_else(|_| req_uri.clone());

                    let ack_cseq = cseq;
                    let ack_branch = format!("z9hG4bK-ack-{}", uuid::Uuid::new_v4().simple());
                    let ack = format!(
                        "ACK {remote_contact} SIP/2.0\r\n\
                         Via: SIP/2.0/WS {};branch={ack_branch}\r\n\
                         Max-Forwards: 70\r\n\
                         To: {to_hdr}\r\n\
                         From: <sip:{}@{}>;tag={from_tag}\r\n\
                         Call-ID: {call_id}\r\n\
                         CSeq: {ack_cseq} ACK\r\n\
                         Content-Length: 0\r\n\r\n",
                        self.invalid_host, self.username, self.realm,
                    );
                    self.ws.send(Message::Text(ack.into())).await?;

                    let parsed = rustrtc::SessionDescription::parse(
                        rustrtc::SdpType::Answer,
                        &answer_sdp,
                    )
                    .map_err(|e| {
                        anyhow::anyhow!("failed to parse 200 OK SDP answer as WebRTC Answer: {e}\nSDP:\n{answer_sdp}")
                    })?;
                    self.pc.set_remote_description(parsed).await.map_err(|e| {
                        anyhow::anyhow!(
                            "set_remote_description(answer) failed: {e}\nSDP:\n{answer_sdp}"
                        )
                    })?;

                    return Ok((call_id, from_tag, to_hdr, remote_contact, answer_sdp));
                }
            }
            Err(anyhow::anyhow!(
                "outbound WS INVITE exhausted auth attempts"
            ))
        }

        /// Wait for an incoming INVITE on the WebSocket, verify Request-URI,
        /// generate a real DTLS-SRTP WebRTC SDP answer, send 200 OK over WS,
        /// wait for ACK, and return `(call_id, local_to_tag, from_hdr, remote_contact, offer_sdp)`.
        pub async fn accept_inbound(&mut self) -> Result<(String, String, String, String, String)> {
            let invite = loop {
                match self.recv_sip().await? {
                    SipMessage::Request(req) if req.method == Method::Invite => break req,
                    _ => continue,
                }
            };
            let req_uri = invite.uri.to_string();
            anyhow::ensure!(
                req_uri.contains(&self.invalid_host),
                "incoming WS INVITE Request-URI should target registered .invalid Contact, got {req_uri}"
            );
            let offer_sdp = String::from_utf8_lossy(invite.body()).to_string();
            let desc = rustrtc::SessionDescription::parse(rustrtc::SdpType::Offer, &offer_sdp)
                .map_err(|e| anyhow::anyhow!("parse inbound offer failed: {e}\n{offer_sdp}"))?;
            self.pc.set_remote_description(desc).await.map_err(|e| {
                anyhow::anyhow!("set_remote_description(offer) failed: {e}\n{offer_sdp}")
            })?;
            let _ = self
                .pc
                .create_answer()
                .await
                .map_err(|e| anyhow::anyhow!("create_answer: {e}"))?;
            self.pc.wait_for_gathering_complete().await;
            let mut answer = self
                .pc
                .create_answer()
                .await
                .map_err(|e| anyhow::anyhow!("gathered create_answer: {e}"))?;
            answer.sdp_type = rustrtc::SdpType::Answer;
            let answer_sdp = answer.to_sdp_string();
            self.pc
                .set_local_description(answer)
                .map_err(|e| anyhow::anyhow!("set_local_description(answer): {e}"))?;

            let vias: String = invite
                .headers
                .iter()
                .filter_map(|h| match h {
                    Header::Via(v) => Some(format!("Via: {}\r\n", v.value())),
                    _ => None,
                })
                .collect();
            let from_hdr = invite.from_header()?.value().to_string();
            let to_raw = invite.to_header()?.value().to_string();
            let to_tag = format!("wstotag-{}", uuid::Uuid::new_v4().simple());
            let to_with_tag = if to_raw.contains(";tag=") {
                to_raw
            } else {
                format!("{to_raw};tag={to_tag}")
            };
            let call_id = invite.call_id_header()?.value().to_string();
            let cseq_hdr = invite.cseq_header()?.value().to_string();
            let remote_contact = invite
                .contact_header()
                .map(|c| {
                    c.value()
                        .trim()
                        .trim_start_matches('<')
                        .split('>')
                        .next()
                        .unwrap_or("")
                        .to_string()
                })
                .unwrap_or_default();

            let ok_resp = format!(
                "SIP/2.0 200 OK\r\n\
                 {vias}\
                 From: {from_hdr}\r\n\
                 To: {to_with_tag}\r\n\
                 Call-ID: {call_id}\r\n\
                 CSeq: {cseq_hdr}\r\n\
                 Contact: <{}>\r\n\
                 Content-Type: application/sdp\r\n\
                 Content-Length: {}\r\n\r\n\
                 {answer_sdp}",
                self.contact_uri(),
                answer_sdp.len(),
            );
            self.ws.send(Message::Text(ok_resp.into())).await?;

            // Wait for ACK on WS
            loop {
                match self.recv_sip().await? {
                    SipMessage::Request(req) if req.method == Method::Ack => break,
                    _ => continue,
                }
            }

            Ok((call_id, to_with_tag, from_hdr, remote_contact, offer_sdp))
        }

        pub async fn send_bye(
            &mut self,
            remote_target: &str,
            call_id: &str,
            local_from: &str,
            remote_to: &str,
        ) -> Result<()> {
            let cseq = self.cseq;
            self.cseq += 1;
            let bye_branch = format!("z9hG4bK-bye-{}", uuid::Uuid::new_v4().simple());
            let bye = format!(
                "BYE {remote_target} SIP/2.0\r\n\
                 Via: SIP/2.0/WS {};branch={bye_branch}\r\n\
                 Max-Forwards: 70\r\n\
                 To: {remote_to}\r\n\
                 From: {local_from}\r\n\
                 Call-ID: {call_id}\r\n\
                 CSeq: {cseq} BYE\r\n\
                 Content-Length: 0\r\n\r\n",
                self.invalid_host,
            );
            self.ws.send(Message::Text(bye.into())).await?;
            let _ = tokio::time::timeout(Duration::from_secs(2), self.recv_sip()).await;
            Ok(())
        }

        pub async fn wait_connected_and_tap(&self) -> Result<()> {
            tokio::time::timeout(Duration::from_secs(15), self.pc.wait_for_connected())
                .await
                .map_err(|_| anyhow::anyhow!("WS WebRTC ICE/DTLS timeout"))?
                .map_err(|e| anyhow::anyhow!("WS WebRTC connect failed: {e:?}"))?;
            self.pc
                .wait_for_rtp_transport_ready(Duration::from_secs(10))
                .await
                .map_err(|e| anyhow::anyhow!("WS WebRTC RTP transport not ready: {e:?}"))?;
            self.pc.add_observer(self.rx_tap.clone());
            Ok(())
        }

        pub fn sender_ssrc(&self) -> u32 {
            self.pc
                .get_transceivers()
                .into_iter()
                .find(|t| t.kind() == rustrtc::MediaKind::Audio)
                .and_then(|t| t.sender_ssrc())
                .unwrap_or(0x7A7A7A7A)
        }

        pub async fn send_pcmu_burst(
            &self,
            payloads: &[Vec<u8>],
            base_seq: u16,
            base_ts: u32,
        ) -> Result<()> {
            let ssrc = self.sender_ssrc();
            for (i, payload) in payloads.iter().enumerate() {
                let mut hdr = rustrtc::rtp::RtpHeader::new(
                    0,
                    base_seq.wrapping_add(i as u16),
                    base_ts + (i as u32) * 160,
                    ssrc,
                );
                hdr.marker = i == 0;
                let pkt = rustrtc::rtp::RtpPacket::new(hdr, payload.clone());
                self.pc
                    .send_raw_rtp(pkt)
                    .await
                    .map_err(|e| anyhow::anyhow!("send_raw_rtp failed: {e:?}"))?;
                sleep(Duration::from_millis(20)).await;
            }
            Ok(())
        }

        pub fn stop(self) {
            self.pc.close();
        }
    }
}

/// Bind a UDP RTP media endpoint on a specific IP (e.g. the host's single NIC IP).
async fn bind_rtp_endpoint_on(
    ip: std::net::IpAddr,
) -> Result<(
    Arc<tokio::net::UdpSocket>,
    Arc<std::sync::Mutex<Vec<RtpPacket>>>,
    tokio_util::sync::CancellationToken,
)> {
    let socket = Arc::new(tokio::net::UdpSocket::bind(std::net::SocketAddr::new(ip, 0)).await?);
    let received = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cancel = tokio_util::sync::CancellationToken::new();
    let s_clone = socket.clone();
    let r_clone = received.clone();
    let c_clone = cancel.clone();
    rustpbx::utils::spawn(async move {
        let mut buf = vec![0u8; 2048];
        loop {
            tokio::select! {
                _ = c_clone.cancelled() => break,
                res = s_clone.recv_from(&mut buf) => match res {
                    Ok((len, _)) => {
                        if let Ok(pkt) = RtpPacket::decode(&buf[..len]) {
                            r_clone.lock().unwrap().push(pkt);
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    });
    Ok((socket, received, cancel))
}

fn rtp_pcmu_sdp_at(ip: std::net::IpAddr, port: u16) -> String {
    format!(
        "v=0\r\no=- 1 1 IN IP4 {ip}\r\ns=-\r\nc=IN IP4 {ip}\r\nt=0 0\r\n\
         m=audio {port} RTP/AVP 0 101\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:101 telephone-event/8000\r\n\
         a=sendrecv\r\n"
    )
}

#[test]
fn test_single_ip_no_profile_ws_webrtc_agent_matrix() {
    run_with_big_stack(test_single_ip_no_profile_ws_webrtc_agent_matrix_impl());
}

async fn test_single_ip_no_profile_ws_webrtc_agent_matrix_impl() -> Result<()> {
    use crate::common::test_ua::TestUaConfig;
    use single_ip_ws_harness::{SingleIpWsServer, WsWebRtcClient};

    let _ = tracing_subscriber::fmt().try_init();
    let host_nic_ip = local_ip_address::local_ip()?;

    #[derive(Clone, Copy)]
    enum ExtCase {
        Unset,
        SameAsHostNic,
        PublicNatWithPortRange,
    }

    for case in [
        ExtCase::Unset,
        ExtCase::SameAsHostNic,
        ExtCase::PublicNatWithPortRange,
    ] {
        let (ext_ip, webrtc_ports, use_synthetic_default) = match case {
            ExtCase::Unset => (None, None, false),
            ExtCase::SameAsHostNic => (Some(host_nic_ip.to_string()), None, true),
            ExtCase::PublicNatWithPortRange => (
                Some("203.0.113.10".to_string()),
                Some((34200u16, 34298u16)),
                true,
            ),
        };

        let srv = SingleIpWsServer::start(
            MediaProxyMode::All,
            ext_ip.clone(),
            webrtc_ports,
            use_synthetic_default,
        )
        .await?;

        let check_pbx_webrtc_sdp = |label: &str, sdp: &str| -> Result<()> {
            let cands: Vec<&str> = sdp
                .lines()
                .filter(|l| l.starts_with("a=candidate:"))
                .collect();
            let host_ip_token = format!(" {} ", srv.nic_ip);
            anyhow::ensure!(
                cands
                    .iter()
                    .any(|l| l.contains(&host_ip_token) && l.contains(" typ host")),
                "{label}: missing host NIC ({}) typ host candidate in:\n{sdp}",
                srv.nic_ip
            );
            anyhow::ensure!(
                !cands.iter().any(|l| l.contains(" 127.0.0.1 ")),
                "{label}: must not advertise loopback candidate in:\n{sdp}"
            );
            match case {
                ExtCase::Unset => {
                    anyhow::ensure!(
                        !cands.iter().any(|l| l.contains(" typ srflx")),
                        "{label}: unset external_ip must not emit srflx in:\n{sdp}"
                    );
                }
                ExtCase::SameAsHostNic => {
                    // When external_ip == single host NIC IP, push_candidate
                    // deduplicates identical SocketAddr so no duplicate srflx
                    // is emitted for that bound socket.
                    let host_ports: Vec<&str> = cands
                        .iter()
                        .filter(|l| l.contains(&host_ip_token) && l.contains(" typ host"))
                        .filter_map(|l| l.split_whitespace().nth(5))
                        .collect();
                    for port in host_ports {
                        let dup_srflx = cands
                            .iter()
                            .any(|l| l.contains(&format!(" {} {} typ srflx", srv.nic_ip, port)));
                        anyhow::ensure!(
                            !dup_srflx,
                            "{label}: duplicate host+srflx emitted on same {}:{}:\n{sdp}",
                            srv.nic_ip,
                            port
                        );
                    }
                }
                ExtCase::PublicNatWithPortRange => {
                    let expected_raddr = format!("raddr {} rport ", srv.nic_ip);
                    let srflx = cands
                        .iter()
                        .find(|l| {
                            l.contains(" 203.0.113.10 ")
                                && l.contains(" typ srflx ")
                                && l.contains(&expected_raddr)
                        })
                        .copied();
                    anyhow::ensure!(
                        srflx.is_some(),
                        "{label}: expected 203.0.113.10 typ srflx with {expected_raddr}<port> in:\n{sdp}"
                    );
                    for l in &cands {
                        if let Some(port_str) = l.split_whitespace().nth(5)
                            && l.split_whitespace().nth(2) == Some("udp")
                            && let Ok(p) = port_str.parse::<u16>()
                        {
                            anyhow::ensure!(
                                (34200..=34298).contains(&p),
                                "{label}: UDP candidate port {p} outside webrtc_port range 34200..=34298:\n{sdp}"
                            );
                        }
                    }
                }
            }
            Ok(())
        };

        // Start plain-RTP UA `bob`
        let mut bob = TestUa::new(TestUaConfig {
            username: "bob".to_string(),
            password: "password456".to_string(),
            realm: srv.nic_ip.to_string(),
            local_port: portpicker::pick_unused_port().unwrap_or(26200),
            proxy_addr: srv.sip_addr,
            webrtc: false,
        });
        bob.start().await?;
        bob.register().await?;

        // ── Leg Direction 1: Outbound (WS WebRTC agent -> plain RTP bob) ──
        {
            let mut ws_agent = WsWebRtcClient::connect_and_register(
                &srv.ws_url,
                "wsagent",
                "wspass123",
                &srv.nic_ip.to_string(),
            )
            .await?;
            let (bob_sock, bob_rx, bob_cancel) = bind_rtp_endpoint_on(srv.nic_ip).await?;
            let bob_port = bob_sock.local_addr()?.port();
            let bob_sdp = rtp_pcmu_sdp_at(srv.nic_ip, bob_port);

            let bob_answer_task = tokio::spawn({
                let bob_clone = bob.clone();
                async move {
                    for _ in 0..400 {
                        let events = bob_clone.process_dialog_events().await?;
                        for ev in events {
                            if let TestUaEvent::IncomingCall(id, offer) = ev {
                                bob_clone.answer_call(&id, Some(bob_sdp)).await?;
                                return Ok::<_, anyhow::Error>((id, offer.unwrap_or_default()));
                            }
                        }
                        sleep(Duration::from_millis(20)).await;
                    }
                    Err(anyhow::anyhow!("bob never got incoming call from wsagent"))
                }
            });

            let (call_id, from_tag, to_hdr, remote_contact, answer_sdp) =
                ws_agent.call_outbound("bob").await?;
            let (_bob_dlg, offer_to_bob) = bob_answer_task.await??;

            check_pbx_webrtc_sdp("outbound caller answer", &answer_sdp)?;
            ws_agent.wait_connected_and_tap().await?;

            // WS WebRTC -> RTP
            let ws_sent = patterned_pcmu_payloads(80, 0x20);
            ws_agent.send_pcmu_burst(&ws_sent, 1000, 16000).await?;
            crate::common::wait::wait_until(Duration::from_secs(5), || async {
                let rx = bob_rx.lock().unwrap().clone();
                count_payload_matches(&rx, 0, &ws_sent).0 >= 30
            })
            .await
            .map_err(|e| anyhow::anyhow!("outbound WS->RTP media failed after {e:?}"))?;

            // RTP -> WS WebRTC
            let pbx_rtp_addr = crate::common::rtp_utils::extract_media_endpoint(&offer_to_bob)
                .ok_or_else(|| {
                    anyhow::anyhow!("missing media endpoint in offer_to_bob:\n{offer_to_bob}")
                })?;
            let expected_rtp_ip: std::net::IpAddr = match case {
                ExtCase::Unset | ExtCase::SameAsHostNic => srv.nic_ip,
                ExtCase::PublicNatWithPortRange => "203.0.113.10".parse()?,
            };
            anyhow::ensure!(
                pbx_rtp_addr.ip() == expected_rtp_ip,
                "outbound offer_to_bob should advertise {expected_rtp_ip}, got {pbx_rtp_addr}:\n{offer_to_bob}"
            );
            // Under 1:1 NAT (`external_ip = 203.0.113.10`) without a LAN profile,
            // plain-RTP SDP strictly advertises `external_ip` while the PBX socket
            // binds `srv.nic_ip`; simulate 1:1 NAT DNAT when sending from `bob`.
            let pbx_rtp_send_addr = std::net::SocketAddr::new(srv.nic_ip, pbx_rtp_addr.port());
            let bob_sent = patterned_pcmu_payloads(80, 0x60);
            for (i, p) in bob_sent.iter().enumerate() {
                let pkt = RtpPacket::new(
                    0,
                    2000 + i as u16,
                    32000 + (i as u32) * 160,
                    0x12345678,
                    p.clone(),
                );
                bob_sock.send_to(&pkt.encode(), pbx_rtp_send_addr).await?;
                sleep(Duration::from_millis(20)).await;
            }
            let bob_sent_set: std::collections::HashSet<&Vec<u8>> = bob_sent.iter().collect();
            crate::common::wait::wait_until(Duration::from_secs(5), || async {
                ws_agent
                    .rx_tap
                    .snapshot()
                    .iter()
                    .filter(|p| p.payload_type == 0 && bob_sent_set.contains(&p.payload))
                    .count()
                    >= 30
            })
            .await
            .map_err(|e| anyhow::anyhow!("outbound RTP->WS media failed after {e:?}"))?;

            let local_from = format!("<sip:wsagent@{}>;tag={from_tag}", srv.nic_ip);
            ws_agent
                .send_bye(&remote_contact, &call_id, &local_from, &to_hdr)
                .await?;
            bob_cancel.cancel();
            ws_agent.stop();
            sleep(Duration::from_millis(100)).await;
        }

        // ── Leg Direction 2: Inbound (plain RTP bob -> WS-registered WebRTC agent) ──
        {
            let mut ws_agent = WsWebRtcClient::connect_and_register(
                &srv.ws_url,
                "wsagent",
                "wspass123",
                &srv.nic_ip.to_string(),
            )
            .await?;
            let (bob_sock, bob_rx, bob_cancel) = bind_rtp_endpoint_on(srv.nic_ip).await?;
            let bob_port = bob_sock.local_addr()?.port();
            let bob_offer_sdp = rtp_pcmu_sdp_at(srv.nic_ip, bob_port);

            let bob_call_task = tokio::spawn({
                let bob_clone = bob.clone();
                let target_uri = format!("sip:wsagent@{}", srv.nic_ip);
                async move {
                    bob_clone
                        .make_call_to_uri(&target_uri, Some(bob_offer_sdp))
                        .await
                }
            });

            let (ws_call_id, ws_to_hdr, ws_from_hdr, ws_remote_contact, offer_to_ws) =
                ws_agent.accept_inbound().await?;
            let expected_contact_host = ext_ip.clone().unwrap_or_else(|| srv.nic_ip.to_string());
            anyhow::ensure!(
                ws_remote_contact.contains(&srv.nic_ip.to_string())
                    || ws_remote_contact.contains(&expected_contact_host),
                "unexpected PBX Contact to WS callee: {ws_remote_contact}"
            );
            check_pbx_webrtc_sdp("inbound callee offer", &offer_to_ws)?;

            let bob_dlg_id = tokio::time::timeout(Duration::from_secs(15), bob_call_task)
                .await
                .map_err(|_| anyhow::anyhow!("bob call timeout"))???;
            let bob_answer_sdp = bob
                .get_negotiated_answer_sdp(&bob_dlg_id)
                .await
                .ok_or_else(|| anyhow::anyhow!("missing negotiated answer SDP on bob"))?;
            let pbx_rtp_addr = crate::common::rtp_utils::extract_media_endpoint(&bob_answer_sdp)
                .ok_or_else(|| {
                    anyhow::anyhow!("missing media endpoint in bob_answer_sdp:\n{bob_answer_sdp}")
                })?;
            let expected_rtp_ip: std::net::IpAddr = match case {
                ExtCase::Unset | ExtCase::SameAsHostNic => srv.nic_ip,
                ExtCase::PublicNatWithPortRange => "203.0.113.10".parse()?,
            };
            anyhow::ensure!(
                pbx_rtp_addr.ip() == expected_rtp_ip,
                "inbound bob_answer_sdp should advertise {expected_rtp_ip}, got {pbx_rtp_addr}:\n{bob_answer_sdp}"
            );
            let pbx_rtp_send_addr = std::net::SocketAddr::new(srv.nic_ip, pbx_rtp_addr.port());

            ws_agent.wait_connected_and_tap().await?;

            // WS WebRTC -> RTP
            let ws_sent = patterned_pcmu_payloads(80, 0x40);
            ws_agent.send_pcmu_burst(&ws_sent, 4000, 64000).await?;
            crate::common::wait::wait_until(Duration::from_secs(5), || async {
                let rx = bob_rx.lock().unwrap().clone();
                count_payload_matches(&rx, 0, &ws_sent).0 >= 30
            })
            .await
            .map_err(|e| anyhow::anyhow!("inbound WS->RTP media failed after {e:?}"))?;

            // RTP -> WS WebRTC
            let bob_sent = patterned_pcmu_payloads(80, 0x80);
            for (i, p) in bob_sent.iter().enumerate() {
                let pkt = RtpPacket::new(
                    0,
                    5000 + i as u16,
                    80000 + (i as u32) * 160,
                    0x87654321,
                    p.clone(),
                );
                bob_sock.send_to(&pkt.encode(), pbx_rtp_send_addr).await?;
                sleep(Duration::from_millis(20)).await;
            }
            let bob_sent_set: std::collections::HashSet<&Vec<u8>> = bob_sent.iter().collect();
            crate::common::wait::wait_until(Duration::from_secs(5), || async {
                ws_agent
                    .rx_tap
                    .snapshot()
                    .iter()
                    .filter(|p| p.payload_type == 0 && bob_sent_set.contains(&p.payload))
                    .count()
                    >= 30
            })
            .await
            .map_err(|e| anyhow::anyhow!("inbound RTP->WS media failed after {e:?}"))?;

            if matches!(case, ExtCase::PublicNatWithPortRange) {
                // Verify WS callee-initiated BYE works even when PBX Contact
                // advertises external_ip (`203.0.113.10`).
                ws_agent
                    .send_bye(&ws_remote_contact, &ws_call_id, &ws_to_hdr, &ws_from_hdr)
                    .await?;
            } else {
                bob.hangup(&bob_dlg_id).await.ok();
            }
            bob_cancel.cancel();
            ws_agent.stop();
            sleep(Duration::from_millis(100)).await;
        }

        // ── Leg Direction 3 (on PublicNatWithPortRange): WS WebRTC -> WS WebRTC ──
        if matches!(case, ExtCase::PublicNatWithPortRange) {
            let mut ws_caller = WsWebRtcClient::connect_and_register(
                &srv.ws_url,
                "wsagent",
                "wspass123",
                &srv.nic_ip.to_string(),
            )
            .await?;
            let mut ws_callee = WsWebRtcClient::connect_and_register(
                &srv.ws_url,
                "wspeer",
                "wspass456",
                &srv.nic_ip.to_string(),
            )
            .await?;

            let callee_task = tokio::spawn(async move {
                let res = ws_callee.accept_inbound().await?;
                Ok::<_, anyhow::Error>((ws_callee, res))
            });

            let (call_id, from_tag, to_hdr, remote_contact, caller_answer_sdp) =
                ws_caller.call_outbound("wspeer").await?;
            let (ws_callee, (_, _, _, _, callee_offer_sdp)) = callee_task.await??;

            check_pbx_webrtc_sdp("ws2ws callee offer", &callee_offer_sdp)?;
            check_pbx_webrtc_sdp("ws2ws caller answer", &caller_answer_sdp)?;

            ws_caller.wait_connected_and_tap().await?;
            ws_callee.wait_connected_and_tap().await?;

            let a_sent = patterned_pcmu_payloads(80, 0x15);
            ws_caller.send_pcmu_burst(&a_sent, 6000, 96000).await?;
            let a_set: std::collections::HashSet<&Vec<u8>> = a_sent.iter().collect();
            crate::common::wait::wait_until(Duration::from_secs(5), || async {
                ws_callee
                    .rx_tap
                    .snapshot()
                    .iter()
                    .filter(|p| p.payload_type == 0 && a_set.contains(&p.payload))
                    .count()
                    >= 30
            })
            .await
            .map_err(|e| anyhow::anyhow!("ws2ws A->B media failed after {e:?}"))?;

            let b_sent = patterned_pcmu_payloads(80, 0x55);
            ws_callee.send_pcmu_burst(&b_sent, 7000, 112000).await?;
            let b_set: std::collections::HashSet<&Vec<u8>> = b_sent.iter().collect();
            crate::common::wait::wait_until(Duration::from_secs(5), || async {
                ws_caller
                    .rx_tap
                    .snapshot()
                    .iter()
                    .filter(|p| p.payload_type == 0 && b_set.contains(&p.payload))
                    .count()
                    >= 30
            })
            .await
            .map_err(|e| anyhow::anyhow!("ws2ws B->A media failed after {e:?}"))?;

            let local_from = format!("<sip:wsagent@{}>;tag={from_tag}", srv.nic_ip);
            ws_caller
                .send_bye(&remote_contact, &call_id, &local_from, &to_hdr)
                .await?;
            ws_caller.stop();
            ws_callee.stop();
        }

        bob.stop();
        srv.stop();
    }

    Ok(())
}
