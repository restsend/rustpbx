//! A slow recording backend must never slow the media it taps, and every
//! packet captured before `stop_recording` must still be written, in order.
//!
//! Ported from 0.5.1 c67a972e (`tests/recording_runtime.rs`). That file also
//! pins the recorder's dedicated runtime (`RecorderRuntime`: install once per
//! process, `recorder-worker` threads, drain on service shutdown); main runs
//! recorder tasks on the configured media runtime instead, so only the
//! backend-facing contract is asserted here.
use anyhow::Result;
use async_trait::async_trait;
use rustpbx_media::ingress_tap::PacketDirection;
use rustpbx_media::media_recorder::{
    CaptureChannel, FileRecorder, MediaRecorder, RecordingResult, RecordingSession,
};
use rustpbx_media::negotiate::{NegotiatedCodec, NegotiatedLegProfile};
use rustpbx_media::recorder::RecorderOption;
use rustrtc::rtp::{RtpHeader, RtpPacket};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Stalls 350 ms on the first packet - longer than the whole 25-packet
/// burst it is recording - and records the sequence numbers it was handed.
struct SlowFile {
    file: FileRecorder,
    captured: Arc<Mutex<Vec<u16>>>,
}

#[async_trait]
impl MediaRecorder for SlowFile {
    async fn initialize(&mut self) -> Result<()> {
        self.file.initialize().await
    }

    async fn write_rtp(
        &mut self,
        channel: CaptureChannel,
        packet: &RtpPacket,
        when: u64,
        peer: Option<SocketAddr>,
    ) -> Result<()> {
        if packet.header.sequence_number == 0 {
            std::thread::sleep(Duration::from_millis(350));
        }
        self.captured
            .lock()
            .unwrap()
            .push(packet.header.sequence_number);
        self.file.write_rtp(channel, packet, when, peer).await
    }

    async fn finalize(self: Box<Self>) -> Result<Option<RecordingResult>> {
        Box::new(self.file).finalize().await
    }
}

#[test]
fn slow_recording_preserves_wire_cadence_and_finalizes_the_fifo_tail() {
    let media = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .thread_name("test-media-worker")
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slow.wav");
    let output = path.to_string_lossy().into_owned();
    let (max_gap, captured, result) = media.block_on(async move {
        let mut session = RecordingSession::default();
        let capture = session.setup_recorder_task().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let profile = NegotiatedLegProfile {
            audio: Some(NegotiatedCodec {
                codec: audio_codec::CodecType::PCMU,
                payload_type: 0,
                clock_rate: 8000,
                channels: 1,
                fmtp: None,
            }),
            ..Default::default()
        };
        let file = FileRecorder::new(RecorderOption::new(output), profile, 2, false);
        session
            .set_recorder(
                Box::new(SlowFile {
                    file,
                    captured: captured.clone(),
                }),
                None,
            )
            .await
            .unwrap();

        // A relay tapped by the recorder: every packet is captured and
        // forwarded; the sender also reads its echo back in order.
        let relay = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let sender = std::thread::spawn(move || {
            let start = Instant::now();
            for seq in 0..25u16 {
                let next = start + Duration::from_millis(20 * u64::from(seq));
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
                let packet = RtpPacket::new(
                    RtpHeader::new(0, seq, u32::from(seq) * 160, 1234),
                    vec![0x80; 160],
                );
                peer.send_to(&packet.marshal().unwrap(), relay_addr).unwrap();
            }
            let mut buf = [0u8; 256];
            for seq in 0..25u16 {
                let (size, _) = peer.recv_from(&mut buf).unwrap();
                assert_eq!(
                    RtpPacket::parse(&buf[..size]).unwrap().header.sequence_number,
                    seq
                );
            }
        });

        let mut previous = None;
        let mut max_gap = Duration::ZERO;
        let mut buf = [0u8; 256];
        for _ in 0..25 {
            let (size, peer) = tokio::time::timeout(Duration::from_secs(2), relay.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let now = Instant::now();
            if let Some(previous) = previous {
                max_gap = max_gap.max(now.duration_since(previous));
            }
            previous = Some(now);
            let packet = RtpPacket::parse(&buf[..size]).unwrap();
            capture.write_sample(PacketDirection::Ingress, &packet);
            relay.send_to(&buf[..size], peer).await.unwrap();
        }
        let result = session.stop_recording().await.unwrap().unwrap();
        sender.join().unwrap();
        (max_gap, captured, result)
    });
    let captured = Arc::try_unwrap(captured).ok().unwrap().into_inner().unwrap();
    let wav = std::fs::read(&path).unwrap();
    assert_eq!(&wav[..4], b"RIFF");
    assert_eq!(result.file_size, wav.len() as u64);
    assert!(wav.len() > 25 * 160);
    // Closing the recorder flushes the packets queued behind the stall.
    assert_eq!(captured, (0..25).collect::<Vec<_>>());
    eprintln!("25 RTP packets relayed and recorded across a 350ms recording stall: max relay gap {max_gap:?}");
    assert!(
        max_gap < Duration::from_millis(150),
        "recording blocked UDP relay for {max_gap:?}"
    );
}
