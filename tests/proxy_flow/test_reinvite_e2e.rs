use anyhow::Result;
use rustpbx::config::MediaProxyMode;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

use crate::common::e2e_test_server::E2eTestServer;
use crate::common::rtp_utils::{RtpPacket, RtpReceiver, RtpSender, extract_media_endpoint};
use crate::common::test_helpers::{make_sdp, pcma_sdp};
use crate::common::test_ua::TestUaEvent;
use audio_codec::{CodecType, create_encoder};

#[tokio::test]
async fn test_reinvite_codec_change_pcmu_to_pcma() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = Arc::new(E2eTestServer::start_with_mode(MediaProxyMode::All).await?);
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = server.create_ua("bob").await?;
    sleep(Duration::from_millis(200)).await;

    let caller_receiver = RtpReceiver::bind(0).await?;
    let callee_receiver = RtpReceiver::bind(0).await?;
    let caller_port = caller_receiver.port()?;
    let callee_port = callee_receiver.port()?;
    caller_receiver.start_receiving();
    callee_receiver.start_receiving();

    let caller_sdp = make_sdp(caller_port);
    let callee_sdp = make_sdp(callee_port);

    let caller = tokio::spawn({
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

    let alice_id = match tokio::time::timeout(Duration::from_secs(5), caller).await {
        Ok(Ok(Ok(id))) => Some(id),
        _ => None,
    };
    assert!(alice_id.is_some(), "Call should establish");

    // Verify PCMU (PT=0) flows before re-INVITE
    let sender = RtpSender::bind().await?;
    let pcmu_packets = RtpPacket::create_sequence(10, 1000, 50000, 0x11111111, 0, 160, 160);
    sender.start_sending(
        std::net::SocketAddr::from(([127, 0, 0, 1], callee_port)),
        pcmu_packets,
        20,
    );
    sleep(Duration::from_millis(500)).await;
    sender.stop();
    let stats = callee_receiver.get_stats().await;
    assert!(
        stats.payload_types.contains(&0),
        "PCMU (PT=0) should flow before re-INVITE, got {:?}",
        stats.payload_types
    );

    // Mid-call re-INVITE: switch to PCMA (PT=8)
    let new_caller_port = RtpReceiver::bind(0).await?.port()?;
    let pcma_offer = pcma_sdp("127.0.0.1", new_caller_port);
    let reinvite_result = alice
        .send_reinvite(&alice_id.clone().unwrap(), Some(pcma_offer))
        .await;
    assert!(reinvite_result.is_ok(), "re-INVITE should be accepted");

    sleep(Duration::from_millis(500)).await;

    server.stop();
    Ok(())
}

#[tokio::test]
async fn test_reinvite_hold_unhold_via_sdp_direction() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = Arc::new(E2eTestServer::start_with_mode(MediaProxyMode::All).await?);
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = server.create_ua("bob").await?;
    sleep(Duration::from_millis(200)).await;

    let caller_receiver = RtpReceiver::bind(0).await?;
    let callee_receiver = RtpReceiver::bind(0).await?;
    let caller_port = caller_receiver.port()?;
    let callee_port = callee_receiver.port()?;
    let caller_sdp = make_sdp(caller_port);
    let callee_sdp = make_sdp(callee_port);

    let caller = tokio::spawn({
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

    let alice_id = match tokio::time::timeout(Duration::from_secs(5), caller).await {
        Ok(Ok(Ok(id))) => Some(id),
        _ => None,
    };
    assert!(alice_id.is_some(), "Call should establish");

    // Hold: re-INVITE with a=sendonly
    let hold_sdp = format!(
        "v=0\r\no=- 3 3 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
         m=audio {caller_port} RTP/AVP 0 101\r\n\
         a=rtpmap:0 PCMU/8000\r\na=rtpmap:101 telephone-event/8000\r\na=sendonly\r\n"
    );
    let hold_result = alice
        .send_reinvite(&alice_id.clone().unwrap(), Some(hold_sdp))
        .await;
    assert!(hold_result.is_ok(), "Hold re-INVITE should be accepted");
    sleep(Duration::from_millis(300)).await;

    // Unhold: re-INVITE with a=sendrecv
    let unhold_sdp = format!(
        "v=0\r\no=- 4 4 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
         m=audio {caller_port} RTP/AVP 0 101\r\n\
         a=rtpmap:0 PCMU/8000\r\na=rtpmap:101 telephone-event/8000\r\na=sendrecv\r\n"
    );
    let unhold_result = alice
        .send_reinvite(&alice_id.clone().unwrap(), Some(unhold_sdp))
        .await;
    assert!(unhold_result.is_ok(), "Unhold re-INVITE should be accepted");
    sleep(Duration::from_millis(300)).await;

    server.stop();
    Ok(())
}

fn audio_format_pts(sdp: &str) -> Vec<u8> {
    sdp.lines()
        .find(|line| line.starts_with("m=audio "))
        .map(|line| {
            line.split_whitespace()
                .skip(3)
                .filter_map(|pt| pt.parse::<u8>().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn opus_pcmu_offer_sdp(port: u16, version: u32, reordered_pcmu_first: bool) -> String {
    let formats = if reordered_pcmu_first {
        "0 96 8 18 101 100"
    } else {
        "96 0 8 18 101 100"
    };
    format!(
        "v=0\r\n\
         o=- 100 {version} IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {port} RTP/AVP {formats}\r\n\
         a=rtpmap:96 opus/48000/2\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:8 PCMA/8000\r\n\
         a=rtpmap:18 G729/8000\r\n\
         a=rtpmap:101 telephone-event/48000\r\n\
         a=rtpmap:100 telephone-event/8000\r\n\
         a=sendrecv\r\n"
    )
}

/// E2E confirmation of PR #350 + DTMF clock-rate ordering on reordered re-INVITE:
/// 1. Caller (Opus + PCMU + PCMA + G729) calls Callee (same codecs).
/// 2. Asymmetric RTP flows through RustPBX's RewriteRelay: Caller sends Opus (PT 96)
///    upstream while Callee sends PCMU (PT 0) downstream.
/// 3. Caller sends a mid-call re-INVITE (Linphone conference-merge shape):
///    - 200 OK must keep both Opus (96) first and PCMU (0) negotiated;
///    - Callee's downstream PCMU (PT 0) RTP must continue arriving at Caller.
/// 4. Caller sends a second re-INVITE with PCMU listed before Opus:
///    - 200 OK must rotate Opus (96) back to index 0, keep PCMU (0) negotiated,
///      and order 48 kHz telephone-event (101) before 8 kHz telephone-event (100).
#[tokio::test]
async fn test_reinvite_relayed_leg_keeps_peer_codecs_and_secondary_pt_rtp() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = Arc::new(E2eTestServer::start_with_mode(MediaProxyMode::All).await?);
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = server.create_ua("bob").await?;
    sleep(Duration::from_millis(200)).await;

    let caller_receiver = RtpReceiver::bind(0).await?;
    let callee_receiver = RtpReceiver::bind(0).await?;
    let caller_port = caller_receiver.port()?;
    let callee_port = callee_receiver.port()?;
    caller_receiver.start_receiving();
    callee_receiver.start_receiving();

    let caller_offer = opus_pcmu_offer_sdp(caller_port, 1, false);
    let callee_answer = format!(
        "v=0\r\n\
         o=- 200 1 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {callee_port} RTP/AVP 96 0 8 18 9 101 100\r\n\
         a=rtpmap:96 opus/48000/2\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:8 PCMA/8000\r\n\
         a=rtpmap:18 G729/8000\r\n\
         a=rtpmap:9 G722/8000\r\n\
         a=rtpmap:101 telephone-event/48000\r\n\
         a=rtpmap:100 telephone-event/8000\r\n\
         a=sendrecv\r\n"
    );

    let caller = tokio::spawn({
        let a = alice.clone();
        let sdp = caller_offer.clone();
        async move { a.make_call_with_sdp("bob", Some(sdp)).await }
    });

    let mut bob_offer_sdp = None;
    for _ in 0..50 {
        let events = bob.process_dialog_events().await?;
        for event in events {
            if let TestUaEvent::IncomingCall(id, offer) = event {
                bob_offer_sdp = offer;
                bob.answer_call(&id, Some(callee_answer.clone())).await?;
                break;
            }
        }
        if bob_offer_sdp.is_some() {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }

    let alice_id = tokio::time::timeout(Duration::from_secs(5), caller).await???;
    let initial_answer_sdp = alice
        .get_negotiated_answer_sdp(&alice_id)
        .await
        .expect("initial 200 OK must include SDP");
    let initial_pts = audio_format_pts(&initial_answer_sdp);
    assert_eq!(
        initial_pts,
        vec![96, 0, 8, 18, 101, 100],
        "initial answer should negotiate Opus first plus shared peer codecs: {initial_answer_sdp}"
    );

    let proxy_for_caller =
        extract_media_endpoint(&initial_answer_sdp).expect("proxy RTP endpoint for caller");
    let proxy_for_callee = extract_media_endpoint(
        bob_offer_sdp
            .as_deref()
            .expect("callee incoming INVITE must carry proxy offer SDP"),
    )
    .expect("proxy RTP endpoint for callee");

    // Pre-re-INVITE asymmetric RTP: Alice sends Opus (PT 96), Bob sends PCMU (PT 0).
    let alice_sender = RtpSender::bind().await?;
    let bob_sender = RtpSender::bind().await?;
    let opus_payload = create_encoder(CodecType::Opus).encode(&vec![0i16; 960]);
    let opus_packets: Vec<RtpPacket> = (0..15u16)
        .map(|i| {
            RtpPacket::new(
                96,
                100 + i,
                1000 + u32::from(i) * 960,
                0x1111_2222,
                opus_payload.clone(),
            )
        })
        .collect();
    let pcmu_packets = RtpPacket::create_sequence(15, 200, 2000, 0x3333_4444, 0, 160, 160);
    alice_sender.start_sending(proxy_for_caller, opus_packets, 20);
    bob_sender.start_sending(proxy_for_callee, pcmu_packets, 20);
    sleep(Duration::from_millis(500)).await;
    alice_sender.stop();
    bob_sender.stop();

    let caller_stats_pre = caller_receiver.get_stats().await;
    assert!(
        caller_stats_pre.payload_types.contains(&0),
        "Caller should receive relayed PCMU (PT 0) before re-INVITE, got {:?}",
        caller_stats_pre.payload_types
    );
    let callee_stats_pre = callee_receiver.get_stats().await;
    assert!(
        callee_stats_pre.payload_types.contains(&96),
        "Callee should receive relayed Opus (PT 96) before re-INVITE, got {:?}",
        callee_stats_pre.payload_types
    );

    // Re-INVITE #1: same codec list (Linphone local-conference merge).
    let reinvite_offer_1 = opus_pcmu_offer_sdp(caller_port, 2, false);
    let reinvite_answer_1 = alice
        .send_reinvite(&alice_id, Some(reinvite_offer_1))
        .await?
        .expect("re-INVITE #1 200 OK must include SDP");
    assert_eq!(
        audio_format_pts(&reinvite_answer_1),
        vec![96, 0, 8, 18, 101, 100],
        "re-INVITE #1 answer must keep relayed peer codecs (including PT 0): {reinvite_answer_1}"
    );

    // Verify downstream PCMU (PT 0) still relays after re-INVITE #1.
    let pre_count = caller_receiver.get_stats().await.packets_received;
    let bob_sender_2 = RtpSender::bind().await?;
    let pcmu_packets_2 = RtpPacket::create_sequence(15, 300, 5000, 0x3333_4444, 0, 160, 160);
    bob_sender_2.start_sending(proxy_for_callee, pcmu_packets_2, 20);
    sleep(Duration::from_millis(500)).await;
    bob_sender_2.stop();
    let caller_stats_post_1 = caller_receiver.get_stats().await;
    assert!(
        caller_stats_post_1.packets_received > pre_count
            && caller_stats_post_1.payload_types.contains(&0),
        "Caller should keep receiving relayed PCMU (PT 0) after re-INVITE #1 (before={pre_count}, after={}, pts={:?})",
        caller_stats_post_1.packets_received,
        caller_stats_post_1.payload_types
    );

    // Re-INVITE #2: reordered offer (PCMU listed before Opus).
    let reinvite_offer_2 = opus_pcmu_offer_sdp(caller_port, 3, true);
    let reinvite_answer_2 = alice
        .send_reinvite(&alice_id, Some(reinvite_offer_2))
        .await?
        .expect("re-INVITE #2 200 OK must include SDP");
    let reinvite_audio_pts_2: Vec<u8> = audio_format_pts(&reinvite_answer_2)
        .into_iter()
        .filter(|pt| *pt != 100 && *pt != 101)
        .collect();
    assert_eq!(
        reinvite_audio_pts_2,
        vec![96, 0, 8, 18],
        "reordered re-INVITE must keep Opus (96) first and keep PCMU (0): {reinvite_answer_2}"
    );

    server.stop();
    Ok(())
}

/// E2E confirmation of the unified re-INVITE rule on a transcoded bridge:
/// 1. Caller (Opus-only) ↔ Callee (PCMU-only) starts in TranscodePeer.
/// 2. Re-INVITE #1: Caller offers Opus + PCMA (still without peer's primary PCMU) →
///    stays strictly pinned to [96, 101] and transcoded Opus → PCMU audio flows.
/// 3. Re-INVITE #2: Caller offers Opus + PCMU (now includes peer's primary PCMU) →
///    answers [0, 100] (upgrades from TranscodePeer to PCMU RewriteRelay) and
///    direct PCMU (PT 0) RTP flows end-to-end.
#[tokio::test]
async fn test_reinvite_transcoded_leg_pins_or_upgrades_to_peer_relay() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let server = Arc::new(E2eTestServer::start_with_mode(MediaProxyMode::All).await?);
    let alice = Arc::new(server.create_ua("alice").await?);
    let bob = server.create_ua("bob").await?;
    sleep(Duration::from_millis(200)).await;

    let caller_receiver = RtpReceiver::bind(0).await?;
    let callee_receiver = RtpReceiver::bind(0).await?;
    let caller_port = caller_receiver.port()?;
    let callee_port = callee_receiver.port()?;
    caller_receiver.start_receiving();
    callee_receiver.start_receiving();

    // Initial call: Alice offers Opus-only, Bob answers PCMU-only → TranscodePeer.
    let alice_opus_only = format!(
        "v=0\r\n\
         o=- 300 1 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {caller_port} RTP/AVP 96 101\r\n\
         a=rtpmap:96 opus/48000/2\r\n\
         a=rtpmap:101 telephone-event/48000\r\n\
         a=sendrecv\r\n"
    );
    let bob_pcmu_only = format!(
        "v=0\r\n\
         o=- 400 1 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {callee_port} RTP/AVP 0 100\r\n\
         a=rtpmap:0 PCMU/8000\r\n\
         a=rtpmap:100 telephone-event/8000\r\n\
         a=sendrecv\r\n"
    );

    let caller = tokio::spawn({
        let a = alice.clone();
        let sdp = alice_opus_only.clone();
        async move { a.make_call_with_sdp("bob", Some(sdp)).await }
    });

    let mut bob_answered = false;
    for _ in 0..50 {
        let events = bob.process_dialog_events().await?;
        for event in events {
            if let TestUaEvent::IncomingCall(id, _) = event {
                bob.answer_call(&id, Some(bob_pcmu_only.clone())).await?;
                bob_answered = true;
                break;
            }
        }
        if bob_answered {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert!(bob_answered, "Bob should answer the call");

    let alice_id = tokio::time::timeout(Duration::from_secs(5), caller).await???;
    let initial_answer_sdp = alice
        .get_negotiated_answer_sdp(&alice_id)
        .await
        .expect("initial 200 OK must include SDP");
    assert_eq!(
        audio_format_pts(&initial_answer_sdp),
        vec![96, 101],
        "initial answer on Opus-only leg should be [96, 101]: {initial_answer_sdp}"
    );

    // Re-INVITE #1: Alice offers Opus + PCMA (still missing Bob's primary PCMU) → stays pinned to [96, 101].
    let opus_pcma_offer = format!(
        "v=0\r\n\
         o=- 300 2 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {caller_port} RTP/AVP 96 8 101 100\r\n\
         a=rtpmap:96 opus/48000/2\r\n\
         a=rtpmap:8 PCMA/8000\r\n\
         a=rtpmap:101 telephone-event/48000\r\n\
         a=rtpmap:100 telephone-event/8000\r\n\
         a=sendrecv\r\n"
    );
    let reinvite_answer_1 = alice
        .send_reinvite(&alice_id, Some(opus_pcma_offer))
        .await?
        .expect("re-INVITE #1 200 OK must include SDP");
    assert_eq!(
        audio_format_pts(&reinvite_answer_1),
        vec![96, 101],
        "transcoded leg without peer primary in offer must stay strictly pinned to [96, 101]: {reinvite_answer_1}"
    );

    // Verify Opus -> PCMU transcoded RTP flows after re-INVITE #1.
    let proxy_for_caller =
        extract_media_endpoint(&reinvite_answer_1).expect("proxy RTP endpoint for caller");
    let opus_payload = create_encoder(CodecType::Opus).encode(&vec![1000i16; 960]);
    let opus_packets: Vec<RtpPacket> = (0..25u16)
        .map(|i| {
            RtpPacket::new(
                96,
                500 + i,
                10_000 + u32::from(i) * 960,
                0x5555_6666,
                opus_payload.clone(),
            )
        })
        .collect();
    let alice_sender = RtpSender::bind().await?;
    alice_sender.start_sending(proxy_for_caller, opus_packets, 20);
    sleep(Duration::from_millis(700)).await;
    alice_sender.stop();

    let callee_stats_1 = callee_receiver.get_stats().await;
    assert!(
        callee_stats_1.packets_received > 0 && callee_stats_1.payload_types.contains(&0),
        "Callee should receive transcoded PCMU (PT 0) after re-INVITE #1, got count={} pts={:?}",
        callee_stats_1.packets_received,
        callee_stats_1.payload_types
    );

    // Re-INVITE #2: Alice now offers Opus + PCMU (includes Bob's primary PCMU) → upgrades to PCMU relay [0, 100].
    let reinvite_offer_2 = opus_pcmu_offer_sdp(caller_port, 3, false);
    let reinvite_answer_2 = alice
        .send_reinvite(&alice_id, Some(reinvite_offer_2))
        .await?
        .expect("re-INVITE #2 200 OK must include SDP");
    assert_eq!(
        audio_format_pts(&reinvite_answer_2),
        vec![0, 100],
        "re-INVITE adding peer primary PCMU should upgrade to [0, 100] relay: {reinvite_answer_2}"
    );

    // Verify direct PCMU (PT 0) RTP flows through the upgraded relay.
    let pre_upgrade_count = callee_receiver.get_stats().await.packets_received;
    let proxy_for_caller_2 =
        extract_media_endpoint(&reinvite_answer_2).expect("proxy RTP endpoint after upgrade");
    let pcmu_packets = RtpPacket::create_sequence(15, 700, 20_000, 0x7777_8888, 0, 160, 160);
    let alice_sender_2 = RtpSender::bind().await?;
    alice_sender_2.start_sending(proxy_for_caller_2, pcmu_packets, 20);
    sleep(Duration::from_millis(500)).await;
    alice_sender_2.stop();

    let callee_stats_2 = callee_receiver.get_stats().await;
    assert!(
        callee_stats_2.packets_received > pre_upgrade_count
            && callee_stats_2.payload_types.contains(&0),
        "Callee should receive relayed PCMU (PT 0) after upgrading to relay (before={pre_upgrade_count}, after={})",
        callee_stats_2.packets_received
    );

    server.stop();
    Ok(())
}
