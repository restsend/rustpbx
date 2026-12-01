//! Incident 477410 reproduction (2026-11-29, outbound call 8802d3cf9bcf6872).
//!
//! Production shape: media flows during the ~23 s of ringing (the carrier
//! sent early-media RTP while the agent leg pumped digital silence for NAT
//! punch), but the agent compliance segment only installs its WAV at answer.
//! The 0.5.1-line capture pipeline retained the ringing-period packets and
//! replayed them into the fresh recorder, anchoring the file timeline at
//! dial time: an 82.9 s WAV for a ~60 s conversation, right channel opening
//! with ~23 s of silence — misaligned for QA conversation-order analysis.
//!
//! This harness scales the incident to 1.2 s of ringing + 2.0 s of
//! conversation at the same 20 ms cadence and measures the resulting WAV
//! span plus the offset of each channel's first voice. Expected (capture
//! armed by the install request, which is main's structural shape): span ≈
//! 2 s, both channels' voice starts at ≈ 0. A build that replays
//! pre-answer capture produces ≈ 3.2 s with voice offset ≈ 1.2 s — the
//! incident shape.

use rustpbx_media::ingress_tap::PacketDirection;
use rustpbx_media::media_recorder::RecordingSession;
use rustpbx_media::negotiate::{NegotiatedCodec, NegotiatedLegProfile};
use rustpbx_media::recorder::RecorderOption;
use rustrtc::rtp::{RtpHeader, RtpPacket};
use std::time::Duration;

/// μ-law silence (decodes to zero; passes through the PCMU recorder untouched).
const SILENCE: u8 = 0xFF;
/// μ-law near-full-scale (loud marker for "voice").
const VOICE: u8 = 0x00;

fn rtp(sequence: u16, payload_byte: u8) -> RtpPacket {
    RtpPacket::new(
        RtpHeader::new(0, sequence, u32::from(sequence) * 160, 1234),
        vec![payload_byte; 160],
    )
}

fn profile() -> NegotiatedLegProfile {
    NegotiatedLegProfile {
        audio: Some(NegotiatedCodec {
            codec: audio_codec::CodecType::PCMU,
            payload_type: 0,
            clock_rate: 8000,
            channels: 1,
            fmtp: None,
        }),
        ..Default::default()
    }
}

/// 44-byte canonical WAV header: return the offset of the `data` payload.
fn data_chunk(wav: &[u8]) -> &[u8] {
    let mut pos = 12usize; // skip RIFF header
    while pos + 8 <= wav.len() {
        let id = &wav[pos..pos + 4];
        let size = u32::from_le_bytes(wav[pos + 4..pos + 8].try_into().unwrap()) as usize;
        if id == b"data" {
            return &wav[pos + 8..(pos + 8 + size).min(wav.len())];
        }
        pos += 8 + size + (size & 1);
    }
    panic!("no data chunk in WAV of {} bytes", wav.len());
}

/// First offset (ms) at which `channel` (0 = left, 1 = right) carries a
/// non-silence μ-law byte.
fn first_voice_offset_ms(data: &[u8], channel: usize) -> f64 {
    for (index, byte) in data.iter().enumerate().skip(channel) {
        if index % 2 == channel && *byte != SILENCE && *byte != 0x7F {
            return (index as f64 / 2.0) / 8000.0 * 1000.0;
        }
    }
    f64::INFINITY
}

#[tokio::test]
async fn incident_477410_answer_time_segment_is_not_inflated_by_ringing_media() {
    let mut session = RecordingSession::default();
    let capture = session.setup_recorder_task().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("incident_repro.wav");

    // Dial → ringing (the incident's 23.7 s, scaled to 1.2 s): both
    // directions carry silence — carrier early media declared a=inactive,
    // agent leg pumping digital silence for NAT punch. No recorder exists.
    for seq in 0..60u16 {
        capture.write_sample(PacketDirection::Ingress, &rtp(seq, SILENCE));
        capture.write_sample(PacketDirection::Egress, &rtp(seq, SILENCE));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Answer: the agent compliance segment installs its WAV here.
    session
        .start_recording(
            profile(),
            RecorderOption::new(path.to_string_lossy().into_owned()),
            2,
            false,
            None,
        )
        .await
        .unwrap();

    // Conversation (the incident's ~60 s, scaled to 2.0 s): both parties
    // speak.
    for seq in 60..160u16 {
        capture.write_sample(PacketDirection::Ingress, &rtp(seq, VOICE));
        capture.write_sample(PacketDirection::Egress, &rtp(seq, VOICE));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let result = session.stop_recording().await.unwrap().unwrap();
    let wav = std::fs::read(&path).unwrap();
    let data = data_chunk(&wav);
    let left_voice_ms = first_voice_offset_ms(data, 0);
    let right_voice_ms = first_voice_offset_ms(data, 1);

    println!(
        "REPRO summary: duration={:.3}s data_bytes={} left_voice@{:.0}ms right_voice@{:.0}ms",
        result.duration_secs,
        data.len(),
        left_voice_ms,
        right_voice_ms
    );

    // The file must present ≈2 s of conversation with BOTH
    // channels' voice at the head of the file — not the dial → hangup span
    // (≈3.2 s) with a ringing-period silence lead-in.
    assert!(
        result.duration_secs > 1.7 && result.duration_secs < 2.6,
        "WAV span must track the post-install media (≈2 s), got {:.3} s — \
         pre-answer capture leaked into the file (incident 477410 shape)",
        result.duration_secs
    );
    assert!(
        right_voice_ms < 400.0,
        "right channel voice must start at ≈0, got {right_voice_ms:.0} ms — \
         ringing-period lead-in misaligns QA conversation order"
    );
    assert!(
        left_voice_ms < 400.0,
        "left channel voice must start at ≈0, got {left_voice_ms:.0} ms"
    );
}
