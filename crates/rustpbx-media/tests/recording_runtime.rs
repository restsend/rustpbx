use anyhow::Result;
use async_trait::async_trait;
use rustpbx_media::ingress_tap::PacketDirection;
use rustpbx_media::media_recorder::{
    CaptureChannel, FileRecorder, MediaRecorder, RecorderRuntime, RecordingResult, RecordingSession,
};
use rustpbx_media::negotiate::{NegotiatedCodec, NegotiatedLegProfile};
use rustpbx_media::recorder::RecorderOption;
use rustrtc::rtp::{RtpHeader, RtpPacket};
use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
        assert_eq!(std::thread::current().name(), Some("recorder-worker"));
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

// Separate test executable: the service installs its recording runtime once per process.
#[test]
fn slow_recording_preserves_wire_cadence_and_finalizes_the_fifo_tail() {
    let media = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(1)
        .thread_name("test-media-worker")
        .build()
        .unwrap();
    let recorder_runtime = RecorderRuntime::start(1).unwrap();
    assert_eq!(
        RecorderRuntime::start(1).err().unwrap().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slow.wav");
    let output = path.to_string_lossy().into_owned();
    let (max_gap, captured, result) = media
        .block_on(media.spawn(async move {
            let mut session = RecordingSession::default();
            let capture = session.setup_recorder_task().unwrap();
            let captured = Arc::new(Mutex::new(Vec::new()));
            let profile = NegotiatedLegProfile {
                audio: Some(NegotiatedCodec {
                    codec: audio_codec::CodecType::PCMU,
                    payload_type: 0,
                    clock_rate: 8000,
                    channels: 1,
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

            let relay = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let relay_addr = relay.local_addr().unwrap();
            let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let sender = std::thread::spawn(move || {
                let start = Instant::now();
                for seq in 0..25 {
                    let next = start + Duration::from_millis(20 * u64::from(seq));
                    std::thread::sleep(next.saturating_duration_since(Instant::now()));
                    let packet = RtpPacket::new(
                        RtpHeader::new(0, seq, u32::from(seq) * 160, 1234),
                        vec![0x80; 160],
                    );
                    peer.send_to(&packet.marshal().unwrap(), relay_addr)
                        .unwrap();
                }
                let mut buf = [0u8; 256];
                for seq in 0..25 {
                    let (size, _) = peer.recv_from(&mut buf).unwrap();
                    assert_eq!(
                        RtpPacket::parse(&buf[..size])
                            .unwrap()
                            .header
                            .sequence_number,
                        seq
                    );
                }
            });

            let mut previous = None;
            let mut max_gap = Duration::ZERO;
            let mut buf = [0u8; 256];
            for _ in 0..25 {
                let (size, peer) =
                    tokio::time::timeout(Duration::from_secs(2), relay.recv_from(&mut buf))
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
        }))
        .unwrap();
    // Closing the last call owner also flushes queued packets. Service
    // shutdown must wait for that implicit finalization on the separate runtime.
    let shutdown_path = dir.path().join("shutdown.wav");
    let observed = Arc::new(Mutex::new(Vec::new()));
    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Logs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let sink = Logs::default();
    let lines = sink.0.clone();
    let sub = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_thread_names(true)
        .with_writer(move || sink.clone())
        .finish();
    let _subscriber = tracing::subscriber::set_default(sub);
    media.block_on(async {
        let mut session = RecordingSession::default();
        let capture = session
            .setup_recorder_task_for_session("shutdown-drain-full-session")
            .unwrap();
        let file = FileRecorder::new(
            RecorderOption::new(shutdown_path.to_string_lossy().into_owned()),
            NegotiatedLegProfile::default(),
            2,
            false,
        );
        session
            .set_recorder(
                Box::new(SlowFile {
                    file,
                    captured: observed.clone(),
                }),
                None,
            )
            .await
            .unwrap();
        for seq in 0..300 {
            let packet = RtpPacket::new(
                RtpHeader::new(0, seq, u32::from(seq) * 160, 1234),
                vec![0x80; 160],
            );
            capture.write_sample(PacketDirection::Ingress, &packet);
        }
    });
    drop(media);
    assert!(recorder_runtime.shutdown(Duration::from_secs(2)));
    let recorded = observed.lock().unwrap().len() as u16;
    assert!(
        (256..=257).contains(&recorded),
        "captured {recorded} of 300 during stall"
    );
    assert_eq!(*observed.lock().unwrap(), (0..recorded).collect::<Vec<_>>());
    let logs = String::from_utf8(lines.lock().unwrap().clone()).unwrap();
    let overflow = logs
        .lines()
        .find(|s| s.contains("recording RTP queue full"))
        .unwrap();
    assert!(
        overflow.contains("recorder-worker")
            && overflow.contains("shutdown-drain-full-session")
            && overflow.contains(&format!("dropped={}", 300 - recorded)),
        "{overflow}"
    );

    let finalized = std::fs::read(shutdown_path).unwrap();
    assert_eq!(
        u32::from_le_bytes(finalized[4..8].try_into().unwrap()) as usize + 8,
        finalized.len()
    );
    assert_eq!(*captured.lock().unwrap(), (0..25).collect::<Vec<_>>());
    let wav = std::fs::read(path).unwrap();
    assert_eq!(&wav[..4], b"RIFF");
    assert_eq!(result.file_size, wav.len() as u64);
    assert!(wav.len() > 25 * 160);
    eprintln!(
        "25 RTP packets relayed and recorded, 350ms recording stall: max relay gap {max_gap:?}"
    );
    assert!(
        max_gap < Duration::from_millis(150),
        "recording blocked UDP relay for {max_gap:?}"
    );
}
