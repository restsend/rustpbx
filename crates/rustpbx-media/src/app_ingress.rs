//! Single-leg decoded PCM ingress.
//!
//! [`LegPcmStream`] attaches a dedicated decode task to one leg's incoming
//! RTP: a packet-forwarding observer feeds every ingress packet into a
//! channel, and the decode task emits one PCM frame per ptime tick. Silence
//! frames keep the cadence when the leg is starved, so downstream consumers
//! (conference / supervisor mixer input, live transcription) always see a
//! continuous frame stream.
//!
//! Dropping the stream cancels the decode task and deactivates the
//! forwarding observer, so consumers that start/stop the tap repeatedly
//! (live transcription, supervisor) never accumulate observers on the
//! PeerConnection.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use audio_codec::{CodecType, create_decoder};
use rustrtc::peer_connection::RtpObserver;
use rustrtc::rtp::RtpPacket;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::{debug, trace, warn};

use crate::AudioFrame;
use crate::leg_id::LegId;
use crate::negotiate::NegotiatedLegProfile;

const DEFAULT_PTIME_MS: u64 = 20;

/// Decoded-PCM backlog bound for [`LegPcmStream`]: at most this many frames of
/// decoded audio are kept when the decode task falls behind (runtime stalls,
/// bursty packet arrival). Anything older is shed so a scheduling stall
/// becomes a brief content skip instead of sustained downlink lag (observed
/// as seconds-growing conference delay after repeated egress pacing stalls).
const DECODE_BACKLOG_FRAMES: usize = 3;

/// A decoded PCM frame.
#[derive(Debug, Clone)]
pub struct PcmFrame {
    pub frame: AudioFrame,
    /// `true` when this frame is silence (no buffered data this tick). Lets
    /// consumers skip processing or mark gaps.
    pub silence: bool,
}

/// Single-leg decoded PCM stream.
///
/// Attach a leg's `PeerConnection` + negotiated profile, then `recv()`
/// returns one PCM frame per ptime tick (silence frames keep cadence when
/// the leg is starved).
pub struct LegPcmStream {
    rx: mpsc::Receiver<PcmFrame>,
    sample_rate: u32,
    cancel: CancellationToken,
    /// Shared with the installed `PacketForwarder` observer; set to `false`
    /// on drop so the observer stops forwarding packets even though rustrtc
    /// does not expose a "remove observer" API. Prevents observer
    /// accumulation from pushing into a dead channel forever.
    observer_active: Arc<AtomicBool>,
}

impl LegPcmStream {
    /// Attach to `pc` (the leg's PeerConnection) using its negotiated
    /// profile. Installs a packet-forwarding observer that decodes ingress
    /// RTP to PCM. `parent_token` (e.g. the MediaBridge root token) cancels
    /// the decode task independently of this stream's lifetime.
    pub fn attach(
        pc: &rustrtc::PeerConnection,
        profile: NegotiatedLegProfile,
        leg_id: LegId,
        parent_token: CancellationToken,
    ) -> Result<Self> {
        let audio = profile
            .audio
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no negotiated audio codec for leg {leg_id}"))?;
        let codec = audio.codec;
        let sample_rate = audio.codec.samplerate();
        let pcm_per_frame = (sample_rate as u64 * DEFAULT_PTIME_MS / 1000) as usize;

        let (pkt_tx, pkt_rx) = mpsc::channel::<RtpPacket>(256);
        let (frame_tx, frame_rx) = mpsc::channel::<PcmFrame>(16);
        let cancel = parent_token.child_token();
        let observer_active = Arc::new(AtomicBool::new(true));

        // Install a forwarding observer on the PC (fires on every ingress
        // plaintext packet, including relay fast-path).
        pc.add_observer(Arc::new(PacketForwarder {
            tx: pkt_tx,
            active: observer_active.clone(),
        }));

        crate::runtime::peer_worker(pc).spawn(decode_task(
            pkt_rx,
            frame_tx,
            leg_id,
            codec,
            sample_rate,
            pcm_per_frame,
            cancel.clone(),
        ));

        Ok(Self {
            rx: frame_rx,
            sample_rate,
            cancel,
            observer_active,
        })
    }

    /// Fixed decoded PCM rate for this ingress tap, available before the first frame.
    /// Uses the same value as the decode task; this is not the RTP clock rate
    /// (e.g. G.722 decodes at 16 kHz despite its 8 kHz RTP clock). This tap reads
    /// ingress RTP directly, before bridge/mixer/egress resampling.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Receive the next PCM frame. Returns `None` when the stream is closed
    /// (decode task stopped).
    pub async fn recv(&mut self) -> Option<PcmFrame> {
        self.rx.recv().await
    }
}

impl Drop for LegPcmStream {
    fn drop(&mut self) {
        // Deactivate the observer BEFORE cancelling so the observer stops
        // forwarding immediately (rustrtc has no observer removal API).
        self.observer_active.store(false, Ordering::Release);
        self.cancel.cancel();
    }
}

/// Forwards ingress RTP packets into a channel for the decode task.
struct PacketForwarder {
    tx: mpsc::Sender<RtpPacket>,
    /// Set to `false` on detach so the observer stops forwarding.
    active: Arc<AtomicBool>,
}

impl RtpObserver for PacketForwarder {
    fn on_ingress(&self, packet: &RtpPacket, _src_addr: std::net::SocketAddr) {
        if self.active.load(Ordering::Acquire) {
            let _ = self.tx.try_send(packet.clone());
        }
    }
    // Egress not needed for ingress aggregation.
}

/// Decode-task: drains packets, decodes to PCM, emits one PCM frame per ptime.
///
/// When the consumer is slow the frame channel (capacity 16) drops frames
/// (`try_send`) rather than letting the decoder fall behind real time —
/// matching the previous broadcast lagged-drop behavior.
async fn decode_task(
    mut pkt_rx: mpsc::Receiver<RtpPacket>,
    frame_tx: mpsc::Sender<PcmFrame>,
    leg: LegId,
    codec: CodecType,
    sample_rate: u32,
    pcm_per_frame: usize,
    cancel: CancellationToken,
) {
    let mut decoder = create_decoder(codec);
    let mut buffer: Vec<i16> = Vec::with_capacity(pcm_per_frame * 4);
    let mut interval = tokio::time::interval(Duration::from_millis(DEFAULT_PTIME_MS));
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // Backlog bound: if this task is not polled for a while (runtime stall,
    // page-cache stall, ...), packets decoded after the pause pile up here
    // and would be replayed late forever — the downlink lags by the whole
    // accumulated span. Keep at most a couple of frames and jump to live.
    let max_backlog = pcm_per_frame * DECODE_BACKLOG_FRAMES;
    let mut last_shed_warn: Option<std::time::Instant> = None;
    let mut shed_samples_total: u64 = 0;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            pkt = pkt_rx.recv() => match pkt {
                Some(p) => {
                    // Telephone-event payloads would decode to garbage; skip
                    // non-audio by length heuristics is unreliable, so we rely
                    // on the negotiated codec: only audio PTs reach here in
                    // practice (DTMF is filtered upstream).
                    let pcm = decoder.decode(&p.payload);
                    buffer.extend_from_slice(&pcm);
                }
                None => break,
            },
            _ = interval.tick() => {
                // Absorbed more than the backlog bound -> this task was not
                // polled for a while; shed the oldest PCM and jump to live so
                // the stall becomes a brief content skip, not sustained lag.
                if buffer.len() > max_backlog {
                    let shed = buffer.len() - max_backlog;
                    buffer.drain(..shed);
                    shed_samples_total += shed as u64;
                    let now = std::time::Instant::now();
                    // CPU throttling is expected in quota'd containers
                    // (throttle-as-norm): routine small sheds stay at debug;
                    // only a drop big enough to hear (>= ~250ms) warns.
                    let shed_ms = shed as u64 * 1000 / sample_rate as u64;
                    let warn_worthy = shed_ms >= 250;
                    let min_gap = if warn_worthy {
                        Duration::from_secs(1)
                    } else {
                        Duration::from_secs(5)
                    };
                    if last_shed_warn.map(|t| now - t >= min_gap).unwrap_or(true) {
                        last_shed_warn = Some(now);
                        if warn_worthy {
                            warn!(
                                leg = %leg,
                                shed_ms,
                                buffered_ms = buffer.len() as u64 * 1000 / sample_rate as u64,
                                total_shed_ms = shed_samples_total * 1000 / sample_rate as u64,
                                "app-ingress shed stale PCM to live \
                                 (stall became a skip, not lag)"
                            );
                        } else {
                            debug!(
                                leg = %leg,
                                shed_ms,
                                total_shed_ms = shed_samples_total * 1000 / sample_rate as u64,
                                "app-ingress shed stale PCM to live \
                                 (routine under CPU throttling)"
                            );
                        }
                    }
                }
                let (samples, silence) = if buffer.len() >= pcm_per_frame {
                    let frame: Vec<i16> = buffer.drain(..pcm_per_frame).collect();
                    (frame, false)
                } else {
                    // Not enough decoded PCM yet → pad with silence to keep
                    // cadence (buffer continues accumulating).
                    (vec![0i16; pcm_per_frame], true)
                };
                let _ = frame_tx.try_send(PcmFrame {
                    frame: AudioFrame::new(samples, sample_rate),
                    silence,
                });
            }
        }
    }
    trace!(leg = %leg, "app-ingress decode task stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spawn_inherited;
    use rustrtc::rtp::{RtpHeader, RtpPacket};

    /// Per-leg PCM rate is learnable before any audio arrives, and the
    /// decode task emits frames at that rate (G.722: 16 kHz decode despite
    /// its 8 kHz RTP clock; Opus: 48 kHz).
    #[tokio::test]
    async fn per_leg_pcm_rate_is_available_before_audio_and_matches_frames() {
        let mut taps = Vec::new();
        for (id, codec, rate) in [("caller", CodecType::PCMU, 8000), ("callee", CodecType::G722, 16000), ("webrtc", CodecType::Opus, 48000)] {
            let pc = rustrtc::PeerConnection::new(rustrtc::RtcConfiguration::sip());
            let profile = NegotiatedLegProfile {
                audio: Some(crate::negotiate::NegotiatedCodec {
                    codec,
                    // 0.5.1's NegotiatedCodec carries no fmtp field and
                    // audio-codec 0.4.14 has no CodecType::payload_type();
                    // the PT value is irrelevant to this rate contract.
                    payload_type: 0,
                    clock_rate: if codec == CodecType::G722 { 8000 } else { rate },
                    channels: 1,
                }),
                ..Default::default()
            };
            let stream = LegPcmStream::attach(&pc, profile, LegId::from(id), CancellationToken::new()).unwrap();
            // No recv, packet, or task yield is required to learn each leg's PCM rate.
            assert_eq!(stream.sample_rate(), rate);
            assert_eq!(create_decoder(codec).sample_rate(), rate);
            taps.push((pc, stream, rate));
        }
        for (_pc, mut stream, rate) in taps {
            let frame = tokio::time::timeout(Duration::from_millis(200), stream.recv()).await.unwrap().unwrap();
            assert!(frame.silence);
            assert_eq!(frame.frame.sample_rate, stream.sample_rate());
            assert_eq!(frame.frame.samples.len(), rate as usize / 50);
        }
    }

    /// Drive the decode task directly (no PeerConnection) and verify it emits
    /// silence frames when starved, and PCM frames when fed.
    #[tokio::test]
    async fn decode_task_emits_silence_then_pcm() {
        let (frame_tx, mut rx) = mpsc::channel::<PcmFrame>(64);
        let (pkt_tx, pkt_rx) = mpsc::channel::<RtpPacket>(64);
        let cancel = CancellationToken::new();

        // PCMU @ 8kHz, 20ms → 160 samples/frame.
        let codec = CodecType::PCMU;
        let sample_rate = codec.samplerate();
        let pcm_per_frame = (sample_rate as u64 * DEFAULT_PTIME_MS / 1000) as usize;

        spawn_inherited(decode_task(
            pkt_rx,
            frame_tx,
            LegId::from("a"),
            codec,
            sample_rate,
            pcm_per_frame,
            cancel.clone(),
        ));

        // First tick(s) with no data → silence frames.
        let f1 = rx.recv().await.unwrap();
        assert!(f1.silence, "starved task must emit silence");
        assert_eq!(f1.frame.samples.len(), pcm_per_frame);

        // Feed enough PCMU data to fill a frame. PCMU decode of N bytes → N samples.
        // Feed 3 frames worth of payload so at least one non-silence frame lands.
        for i in 0..3 {
            let p = RtpPacket::new(RtpHeader::new(0, i, (i as u32) * 160, 1), vec![0xFFu8; 160]);
            let _ = pkt_tx.try_send(p);
        }
        // Allow the task to decode + a couple ticks.
        let mut saw_pcm = false;
        for _ in 0..20 {
            match tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
                Ok(Some(f)) => {
                    if !f.silence {
                        saw_pcm = true;
                        break;
                    }
                }
                _ => break,
            }
        }
        assert!(
            saw_pcm,
            "must emit at least one non-silence PCM frame after feeding data"
        );

        cancel.cancel();
    }


    /// A scheduling stall delivers a burst of backlogged packets; the decode
    /// task must shed the stale backlog and jump to live so the downlink does
    /// not lag by the whole stall span (production: repeated 0.4-0.7s egress
    /// pacing stalls grew conference delay to seconds).
    #[tokio::test]
    async fn decode_task_sheds_backlog_after_stall_burst() {
        let (frame_tx, mut rx) = mpsc::channel::<PcmFrame>(64);
        let (pkt_tx, mut pkt_rx) = mpsc::channel::<RtpPacket>(64);
        let cancel = CancellationToken::new();
        let codec = CodecType::PCMU;
        let sample_rate = codec.samplerate();
        let pcm_per_frame = (sample_rate as u64 * DEFAULT_PTIME_MS / 1000) as usize;

        spawn_inherited(decode_task(
            pkt_rx,
            frame_tx,
            LegId::from("stall"),
            codec,
            sample_rate,
            pcm_per_frame,
            cancel.clone(),
        ));

        // 40 frames of backlogged audio arrive in one burst (e.g. the task
        // was not polled for 600ms). Packet i carries constant amplitude
        // (i+1)*800 so the emitted content identifies its source packet.
        use audio_codec::create_encoder;
        let mut enc = create_encoder(codec);
        for i in 0..40u16 {
            let amp = ((i as i32 + 1) * 800).min(i16::MAX as i32) as i16;
            let pcm = vec![amp; 160];
            let payload = enc.encode(&pcm);
            let _ = pkt_tx
                .send(RtpPacket::new(
                    RtpHeader::new(0, i, (i as u32) * 160, 1),
                    payload,
                ))
                .await;
        }
        // pkt_tx stays alive so the task keeps running (cadence preserved).

        // The FIRST non-silent frame must carry near-live content (a late
        // packet), not the stale head of the backlog.
        let mut first = None;
        for _ in 0..50 {
            match tokio::time::timeout(Duration::from_millis(120), rx.recv()).await {
                Ok(Some(f)) if !f.silence => {
                    first = Some(f);
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        let first = first.expect("task must emit a non-silent frame after the burst");
        let peak = first.frame.samples.iter().map(|s| s.abs()).max().unwrap();
        let live_min = ((40 - DECODE_BACKLOG_FRAMES - 1) as i32 * 800 - 1600) as i32;
        assert!(
            peak as i32 >= live_min,
            "first emitted frame must be near-live (peak {peak} >= {live_min}); \
             stale backlog leaked as sustained downlink lag"
        );
        cancel.cancel();
    }

    /// A slow consumer drops frames (bounded channel) but the stream stays
    /// open — `recv` keeps returning after the channel has been full.
    #[tokio::test]
    async fn slow_consumer_does_not_close_stream() {
        let (frame_tx, mut rx) = mpsc::channel::<PcmFrame>(2);
        let (_pkt_tx, pkt_rx) = mpsc::channel::<RtpPacket>(64);
        let cancel = CancellationToken::new();
        let codec = CodecType::PCMU;
        let sr = codec.samplerate();
        let pf = (sr as u64 * DEFAULT_PTIME_MS / 1000) as usize;

        spawn_inherited(decode_task(
            pkt_rx,
            frame_tx,
            LegId::from("s"),
            codec,
            sr,
            pf,
            cancel.clone(),
        ));

        // Don't read for a while → channel overflows and frames drop...
        tokio::time::sleep(Duration::from_millis(150)).await;
        // ...but recv still works afterwards (task alive, cadence preserved).
        let f = tokio::time::timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("recv after overflow")
            .expect("stream still open");
        assert_eq!(f.frame.samples.len(), pf);

        cancel.cancel();
    }
}
