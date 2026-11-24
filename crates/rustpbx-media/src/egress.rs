//! Per-leg egress pipeline — produces target-encoded audio frames at the
//! negotiated ptime cadence and pushes them into the PeerConnection's sender.
//!
//! The [`EgressSource`] enum unifies ALL egress behaviours as mutually
//! exclusive modes:
//!
//! - [`EgressSource::RewriteRelay`] — fast-path: transport-level zero-copy
//!   relay. The pacing loop is parked (no frames produced) and the ICE send
//!   channel is exclusively owned by rustrtc's rewrite bridge. `track.recv()`
//!   on the receiver track will NOT work (rustrtc skips the mpsc listener
//!   dispatch when a rewrite bridge is active).
//! - [`EgressSource::Silence`] — mute / hold placeholder / idle.
//! - [`EgressSource::Media`] — IVR greeting / hold music / announcement
//!   (wav / mp3 / http via [`crate::audio_source::AudioSource`]).
//! - [`EgressSource::Inject`] — external app pushes pre-encoded frames (MCU).
//! - [`EgressSource::TranscodePeer`] — different-codec transcoding: pull from
//!   the peer's receiver track, decode, auto-resample, re-encode.
//!
//! ## ICE 独占 (exclusive send ownership)
//!
//! At any instant, either the rewrite bridge (RewriteRelay) or the sender
//! (all other sources) writes to the remote peer. This prevents two RTP
//! streams (real audio + silence) colliding on the same ICE connection.
//!
//! ## Architecture
//!
//! One pacing task owns the active source's mutable state (single owner — no
//! locks on the hot path). Source switches arrive via a command channel and
//! are applied between ticks. Every tick (ptime) the task pulls/encodes one
//! frame and `try_send`s it to the [`SampleStreamSource`]. The pipeline
//! ALWAYS emits on each tick (sources fall back to silence) so the outgoing
//! stream never gaps — important for the remote decoder's PLC.
//!
//! The [`SampleStreamSource`] / `SampleStreamTrack` pair is created by the
//! caller (Leg) and the track is added to the PeerConnection; the pipeline
//! only holds the push side. This keeps the pipeline unit-testable without a
//! real PeerConnection.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracing::instrument::WithSubscriber;

use anyhow::Result;
use audio_codec::opus::OpusEncoder;
use audio_codec::{BoxedResampler, CodecType, Decoder, Encoder, create_encoder};

use bytes::Bytes;
use parking_lot::Mutex;
use rustrtc::media::MediaStreamTrack;
use rustrtc::media::frame::{AudioFrame, MediaSample};
use rustrtc::media::track::SampleStreamSource;
use rustrtc::{PeerConnection, RtpRewriteBridgeOptions, RtpRewriteRule};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, trace, warn};

use crate::audio_source::{AudioSource, ResamplingAudioSource};

/// Default ptime (packetization interval) in milliseconds.
const DEFAULT_PTIME_MS: u32 = 20;

/// Maximum number of consecutive catch-up frames the egress emits after a
/// pacing stall. The pacing clock is wall-clock anchored, so after a stall the
/// following ticks fire immediately until the schedule is caught up; this caps
/// that burst (5 frames = 100 ms at the default 20 ms ptime). Anything beyond
/// the cap is dropped by re-anchoring the schedule, so a multi-second stall
/// (GC pause, host suspend, debug-build CPU starvation) can never dump an
/// unbounded burst of frames into the sender and the network.
const MAX_CATCHUP_FRAMES: u32 = 5;

/// Grace tail after a non-looping Media source reaches natural EOF. The
/// pipeline keeps streaming silence for this long before firing
/// `on_end(false)` so the final frames already handed to the sender can drain
/// through the queue, the network and the remote jitter buffer. Apps hang up
/// the moment they receive the completion event; without the tail the BYE
/// tears the bridge down while the remote is still playing the prompt,
/// clipping its last syllable (observed with TTS prompts).
const PLAYBACK_EOF_TAIL_MS: u32 = 300;

/// Inject-source re-anchor threshold: after this many consecutive producer
/// frames arrived behind the leg's timeline (~1 s at 20 ms ptime), the
/// timestamp offset is re-established once. A single late frame never
/// triggers it; only a rebuilt producer (new random timestamp base) does.
const INJECT_REANCHOR_FRAMES: u32 = 50;

/// Callback fired when a [`EgressSource::Media`] source stops producing audio:
/// natural EOF (`false`) or interrupted by switching away from Media / stop
/// (`true`). Use to signal playback completion to the app/IVR layer.
pub type EgressEndCallback = Arc<dyn Fn(bool) + Send + Sync>;

/// What a leg sends to its remote peer. Variants are mutually exclusive —
/// only one is active at a time.
pub enum EgressSource {
    /// **Fast-path**: transport-level zero-copy relay. The pacing loop is
    /// parked (tick skipped) and the ICE send channel is exclusively owned by
    /// the rewrite bridge. The peer sets up the bridge on its own PC.
    ///
    /// The relay is payload-type-aware: `rules` may include audio (catch-all),
    /// DTMF and video rules, each rewriting to its own destination SSRC / PT.
    ///
    /// `on_arm_failed` fires (once) if the rewrite bridge cannot be armed —
    /// e.g. a WebRTC leg's DTLS/SRTP transport never becomes ready. The owner
    /// (MediaBridge) uses it to fall back to transcoding so the call keeps
    /// media instead of silently going silent.
    RewriteRelay {
        peer_pc: PeerConnection,
        options: RtpRewriteBridgeOptions,
        rules: Vec<RtpRewriteRule>,
        /// Original video PTs received from this source leg. These distinguish
        /// video only when a bundled source must fan out to a separate target.
        video_payload_types: Vec<u8>,
        on_arm_failed: Option<Arc<dyn Fn() + Send + Sync>>,
    },
    /// Emit silence frames (mute / hold placeholder / idle).
    Silence,
    /// Play an [`AudioSource`] (file, stream, or generated audio), converting
    /// its PCM to the target codec. When `loop_playback` is false and the
    /// source reaches EOF the pipeline streams silence for a short grace tail
    /// ([`PLAYBACK_EOF_TAIL_MS`]) and then switches to
    /// [`EgressSource::Silence`], firing `on_end(false)` only after the tail
    /// so in-flight frames reach the remote first. When the source is
    /// replaced (switch to another source or stop) while a Media source is
    /// active — including during the tail — `on_end(true)` is fired
    /// immediately.
    Media {
        audio: Box<dyn AudioSource>,
        loop_playback: bool,
        on_end: Option<EgressEndCallback>,
    },
    /// External app pushes one ptime of audio encoded for this leg per frame
    /// (MCU conference mix). The producer's RTP timestamp is followed on the
    /// leg's timeline (offset-mapped), so the mixer's cadence — not the
    /// egress ticker — owns packet timing; sequence numbers stay local. An
    /// empty channel still emits digital silence to keep the stream alive.
    Inject {
        rx: Mutex<mpsc::Receiver<MediaSample>>,
        /// Maps producer RTP timestamps onto this leg's ongoing timeline.
        /// Established on the first frame (no discontinuity when the source
        /// is switched in) and reset on every source switch / codec change.
        timestamp_offset: Option<u32>,
        /// Consecutive producer frames that arrived behind the leg's
        /// timeline. After [`INJECT_REANCHOR_FRAMES`] the offset is
        /// re-established once — the producer's timeline was rebuilt (new
        /// random base) and would otherwise stay locked behind forever.
        behind_frames: u32,
    },
    /// **Transcoding**: pull a frame from the peer's receiver track, decode it
    /// to PCM, auto-resample to this leg's codec sample rate, re-encode, and
    /// push to the sender. `track.recv()` works (no rewrite bridge).
    TranscodePeer {
        peer: Arc<dyn MediaStreamTrack>,
        decoder: Box<dyn Decoder>,
        /// The source leg's negotiated voice payload type. Other RTP packets
        /// on this audio track are treated as telephone-event packets.
        source_audio_payload_type: u8,
        /// Source codec sample rate (for auto-resampling to `EgressCodec`).
        src_sample_rate: u32,
        /// Once the first real audio frame has been decoded, timeouts fall
        /// back to comfort-noise / PLC silence. Before that we emit nothing
        /// so ICE/DTLS setup does not inflate the callee's silence_frames.
        primed: bool,
    },
}

/// Configuration for the encoding side of the pipeline.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EgressCodec {
    pub codec: CodecType,
    pub payload_type: u8,
    pub clock_rate: u32,
    /// Destination telephone-event payload type. Its clock is assumed to be
    /// the same as the destination audio RTP clock.
    pub dtmf_payload_type: Option<u8>,
    /// Emit low-level comfort noise instead of digital silence when the source
    /// has no data. Keeps the outbound stream continuous (fixed seq/ts cadence
    /// regardless) while avoiding dead-air between playback/legs.
    pub comfort_noise: bool,
    /// Comfort noise level in dBFS (e.g. -35.0). Ignored when
    /// [`Self::comfort_noise`] is false.
    pub comfort_noise_level_db: f32,
}

/// Per-leg egress pipeline.
///
/// Create via [`EgressPipeline::start`] after obtaining a `SampleStreamSource`
/// (from `rustrtc::media::track::sample_track`, with the track added to the
/// PeerConnection). Stop by dropping the pipeline or calling [`Self::stop`].
pub(crate) struct EgressPipeline {
    volume: crate::volume_stats::VolumeSink,
    cmd_tx: mpsc::Sender<EgressCmd>,
    cancel: CancellationToken,
}

const VOLUME_FINALIZE_TIMEOUT: Duration = Duration::from_secs(1);

enum EgressCmd {
    FinalizeVolume(oneshot::Sender<()>),
    VolumeStats {
        enabled: bool,
        config: crate::quality_stats::QualityStatsConfig,
        identity: Option<(String, String)>,
    },
    SetSource(EgressSource, Option<crate::volume_stats::VolumeSampler>),
    UpdateCodec(EgressCodec),
    /// Continue the paced timeline after rewrite relay released the wire.
    /// Next emitted frame uses `last_wire_ts + one ptime`, resumes the wire
    /// sequence space at `next_seq`, and sets marker.
    AdoptWireTimeline {
        last_wire_ts: u32,
        next_seq: u16,
    },
}

impl EgressPipeline {
    /// Spawn the pacing task. `sender` is the push side of the track added to
    /// the PeerConnection. `initial` is the first source (commonly
    /// [`EgressSource::Silence`]). While the gate is held (true),
    /// the pipeline parks (produces no frames) so a leg never emits audio to
    /// its remote peer before the call is answered — the rewrite relay opens
    /// the gate via [`EgressGate`] when both legs accept.
    pub fn start_with_gate(
        sender: SampleStreamSource,
        codec: EgressCodec,
        initial: EgressSource,
        ptime_ms: Option<u32>,
        gate: Option<Arc<AtomicBool>>,
        identity: Option<Arc<str>>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let ptime = Duration::from_millis(ptime_ms.unwrap_or(DEFAULT_PTIME_MS) as u64);
        let noise_amplitude = 10f32.powf(codec.comfort_noise_level_db / 20.0) * i16::MAX as f32;

        let playback_timestamp = rand::random::<u32>();
        let volume = Arc::new(parking_lot::Mutex::new(Default::default()));
        let task = EgressTask {
            volume: None,
            volume_sink: volume.clone(),
            sender,
            codec,
            encoder: create_egress_encoder(codec.codec),
            source: initial,
            resampler: None,
            ptime,
            gate,
            next_rtp_timestamp: playback_timestamp,
            sequence_number: 0,
            marker_pending: false,
            dtmf_event_timestamp: None,
            pcm_buf: vec![0i16; pcm_samples_per_frame(codec.codec, ptime)],
            noise_state: 0x9E37_79B9,
            noise_amplitude,
            noise_lp: 0.0,
            eof_tail_total: PLAYBACK_EOF_TAIL_MS.div_ceil(ptime_ms.unwrap_or(DEFAULT_PTIME_MS)),
            eof_tail_remaining: 0,
            transcode_pending: Vec::new(),
            transcode_overflow_samples: 0,
            ingress_volume: None,
            transcode_armed: false,
            identity,
            last_pacing_warn: None,
            last_inject_shed_warn: None,
            last_media_underrun_warn: None,
            underrun_ticks: 0,
        };
        tokio::spawn(task.run(cmd_rx, ptime, cancel.clone()).with_current_subscriber());

        Self {
            cmd_tx,
            cancel,
            volume,
        }
    }

    pub(crate) fn set_volume_stats(&self, enabled: bool, config: crate::quality_stats::QualityStatsConfig,
                                  identity: Option<(String, String)>) -> anyhow::Result<()> {
        self.cmd_tx
            .try_send(EgressCmd::VolumeStats { enabled, config, identity })
            .map_err(|error| anyhow::anyhow!("volume stats configuration failed: {error}"))
    }
    pub(crate) async fn finalize_volume(&self) -> Result<()> {
        let (completed, receiver) = oneshot::channel();
        self.cmd_tx.try_send(EgressCmd::FinalizeVolume(completed))
            .map_err(|error| anyhow::anyhow!("volume finalization command failed: {error}"))?;
        tokio::time::timeout(VOLUME_FINALIZE_TIMEOUT, receiver).await
            .map_err(|_| anyhow::anyhow!("volume finalization timed out"))?
            .map_err(|_| anyhow::anyhow!("volume finalization actor stopped"))
    }

    pub(crate) fn recorded_volume(&self) -> Option<crate::volume_stats::VolumeSummary> {
        self.volume.lock().last.clone()
    }
    pub(crate) fn volume_summary(
        &self,
        window: Duration,
    ) -> Option<crate::volume_stats::VolumeSummary> {
        crate::volume_stats::summary(&self.volume, window)
    }

    /// Switch the active source (applied between ticks; never drops a frame
    /// mid-encode). Returns Err if the pipeline has stopped.
    #[cfg(test)]
    pub async fn set_source(&self, source: EgressSource) -> Result<()> {
        self.set_source_with_ingress(source, None).await
    }

    pub(crate) async fn set_source_with_ingress(
        &self,
        source: EgressSource,
        ingress: Option<crate::volume_stats::VolumeSampler>,
    ) -> Result<()> {
        self.cmd_tx
            .send(EgressCmd::SetSource(source, ingress))
            .await
            .map_err(|_| anyhow::anyhow!("egress pipeline stopped"))
    }

    /// Continue paced timestamps AND the sequence space from the last packet
    /// put on the wire by the rewrite bridge (same SSRC). Next frame is
    /// `last_wire_ts + ptime ticks` with the marker bit set, sequenced at
    /// `next_seq`. Adopting the sequence too keeps the emitted frames
    /// coherent with the wire timeline the receiver already consumed.
    pub async fn adopt_wire_timeline(&self, last_wire_ts: u32, next_seq: u16) -> Result<()> {
        self.cmd_tx
            .send(EgressCmd::AdoptWireTimeline {
                last_wire_ts,
                next_seq,
            })
            .await
            .map_err(|_| anyhow::anyhow!("egress pipeline stopped"))
    }

    /// Swap the encoding codec (e.g. after a re-INVITE changes the negotiated
    /// audio codec). Rebuilds the encoder and re-sizes the PCM staging buffer.
    /// Existing media source (if any) keeps playing; subsequent frames are
    /// encoded with the new codec.
    pub async fn update_codec(&self, codec: EgressCodec) -> Result<()> {
        self.cmd_tx
            .send(EgressCmd::UpdateCodec(codec))
            .await
            .map_err(|_| anyhow::anyhow!("egress pipeline stopped"))
    }

    /// Stop the pacing task (idempotent). Also happens on Drop.
    pub fn stop(&self) {
        self.cancel.cancel();
    }
}

impl Drop for EgressPipeline {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Build the encoder used by paced egress.
///
/// Opus always encodes **mono**: egress PCM is mono, and Chrome's common offer
/// (`a=fmtp:111 minptime=10;useinbandfec=1` without `stereo=1`) prefers mono
/// receive. `create_encoder(Opus)` defaults to stereo TOC + mono→stereo upmix,
/// which is heavier (debug underproduction) and mismatches the negotiated
/// preference.
fn create_egress_encoder(codec: CodecType) -> Box<dyn Encoder> {
    if codec == CodecType::Opus {
        Box::new(OpusEncoder::new(48_000, 1))
    } else {
        create_encoder(codec)
    }
}

/// PCM samples produced per ptime frame for the codec's sample rate.
/// Ticks a live-source underrun must persist before warning (50 × 20ms = 1s).
const UNDERRUN_WARN_TICKS: u32 = 50;

/// Whether a sustained underrun is due to warn. Brief gaps are normal (app
/// audio chunk boundaries — every TTS fetch produces one), so only a hole
/// that persisted [`UNDERRUN_WARN_TICKS`] ticks warns, re-warning every 5s
/// while it lasts (production 2026-11-23: 5.85s of silent hold music).
fn underrun_warn_due(
    ticks: u32,
    last: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    if ticks < UNDERRUN_WARN_TICKS {
        return false;
    }
    match last {
        None => true,
        Some(t) => now - t >= Duration::from_secs(5),
    }
}

fn pcm_samples_per_frame(codec: CodecType, ptime: Duration) -> usize {
    let rate = codec.samplerate();
    (rate as u64 * ptime.as_millis() as u64 / 1000) as usize
}

/// Advance the wall-clock egress pacing schedule for one emitted frame.
///
/// The schedule is an absolute deadline (`next_deadline += ptime`), so a short
/// stall is made up by the following ticks firing immediately. That catch-up
/// burst is capped at [`MAX_CATCHUP_FRAMES`]; when the cap is exceeded the
/// remaining backlog is dropped by re-anchoring the deadline to `now + ptime`,
/// and the dropped duration is returned so the caller can log it.
fn advance_pacing(
    next_deadline: &mut tokio::time::Instant,
    now: tokio::time::Instant,
    ptime: Duration,
    catchup_frames: &mut u32,
) -> Option<Duration> {
    *next_deadline += ptime;
    if *next_deadline <= now {
        *catchup_frames += 1;
        if *catchup_frames > MAX_CATCHUP_FRAMES {
            let behind = now.saturating_duration_since(*next_deadline);
            *next_deadline = now + ptime;
            *catchup_frames = 0;
            return Some(behind);
        }
    } else {
        *catchup_frames = 0;
    }
    None
}

/// Wrap a Media audio source so it yields PCM at the egress codec's sample
/// rate. The encoder (e.g. opus/48000) must receive samples at its rate; a
/// file decoded at a different native rate (e.g. a 24 kHz MP3) would otherwise
/// be encoded as-is → wrong tempo / pitch. No-op passthrough when rates match.
fn media_source_for_codec(audio: Box<dyn AudioSource>, codec: CodecType) -> Box<dyn AudioSource> {
    let target = codec.samplerate();
    if audio.sample_rate() != target {
        Box::new(ResamplingAudioSource::new(audio, target))
    } else {
        audio
    }
}

struct EgressTask {
    /// Correlation label (session / leg) for pacing + backlog warnings.
    identity: Option<Arc<str>>,
    /// Last pacing warn (behind_ms, when): re-warn only when the stall grows
    /// by >100ms, or after a 60s quiet stretch so a NEW, smaller incident
    /// still warns (one big stall must not swallow every smaller future one).
    last_pacing_warn: Option<(u64, tokio::time::Instant)>,
    /// Last inject-backlog shed warning instant (rate-limit).
    last_inject_shed_warn: Option<std::time::Instant>,
    /// Last media-source underrun warning instant (rate-limit).
    last_media_underrun_warn: Option<std::time::Instant>,
    /// Consecutive live-source underrun ticks (reset on any real frame).
    /// Brief gaps are normal (app audio chunk boundaries); a sustained run is
    /// what listeners hear as a hole.
    underrun_ticks: u32,
    volume: Option<crate::volume_stats::VolumeSampler>,
    volume_sink: crate::volume_stats::VolumeSink,
    sender: SampleStreamSource,
    codec: EgressCodec,
    encoder: Box<dyn Encoder>,
    source: EgressSource,
    resampler: Option<BoxedResampler>,
    ptime: Duration,
    /// While held (true) the pipeline parks. Opened by the relay when both
    /// legs accept.
    gate: Option<Arc<AtomicBool>>,
    /// Next RTP timestamp to emit. Advances by exactly one ptime per frame
    /// (not wall-clock), so IVR and post-relay playback stay continuous with
    /// the rewrite bridge when they share an SSRC.
    next_rtp_timestamp: u32,
    sequence_number: u16,
    marker_pending: bool,
    /// Source DTMF event timestamp and its timestamp on the output timeline.
    /// Every packet belonging to one event keeps the same RTP timestamp.
    dtmf_event_timestamp: Option<(u32, u32)>,
    pcm_buf: Vec<i16>,
    /// LCG state for comfort-noise generation (continuous across frames so the
    /// noise does not repeat per-frame).
    noise_state: u32,
    /// Comfort-noise amplitude in 16-bit PCM units (from `codec` level dBFS).
    noise_amplitude: f32,
    /// One-pole lowpass state for a softer, less "harsh static" comfort tone.
    noise_lp: f32,
    /// Post-EOF grace tail length in ticks (see [`PLAYBACK_EOF_TAIL_MS`]).
    eof_tail_total: u32,
    /// Remaining grace ticks while draining a finished non-looping Media
    /// source. 0 = idle.
    eof_tail_remaining: u32,
    /// Volume of the current peer input after decoding and before resampling.
    ingress_volume: Option<crate::volume_stats::VolumeSampler>,
    /// Jitter absorber for TranscodePeer: buffering until two full frames of
    /// decoded PCM are on hand, then consuming one frame per tick. Frames
    /// arriving a tick late merge into the buffer instead of punching CN
    /// holes; only a REAL network gap drains it to comfort-noise.
    transcode_armed: bool,
    /// TranscodePeer: decoded + resampled PCM carried over between ticks.
    /// Peers whose ptime does not divide evenly into this leg's ptime (e.g. a
    /// 10 ms opus peer into a 20 ms ptime leg) leave partial frames here that
    /// combine with the next tick's input, so no audio is lost between the
    /// pull-cadence mismatch and the fixed output cadence.
    transcode_pending: Vec<i16>,
    /// PCM samples dropped from `transcode_pending` because a peer produces
    /// faster than this leg consumes for a sustained period (bounded queue —
    /// drop-oldest, mirroring the receiver ring's own overflow policy).
    transcode_overflow_samples: u64,
}

/// Maximum PCM carried between ticks for [`EgressSource::TranscodePeer`], in
/// output frames (8 × 20 ms ≈ 160 ms). Bounds memory and added latency when a
/// burst of peer frames arrives; steady-state peers never reach it.
const TRANSCODE_PENDING_MAX_FRAMES: usize = 8;

impl EgressTask {
    /// Continue the paced timeline after the rewrite bridge released the wire.
    /// The next frame resumes `last_wire_ts + ptime ticks` sequenced at
    /// `next_seq` with the marker bit set.
    fn apply_adopt_wire_timeline(&mut self, last_wire_ts: u32, next_seq: u16) {
        self.next_rtp_timestamp = last_wire_ts.wrapping_add(self.codec_rtp_ticks_per_frame());
        // Continue the wire's sequence space in the emitted frames as well --
        // the paced sender keeps its own continuous output counter (seeded by
        // the relay via note_external_packet), but frames must not carry a
        // stale private sequence either.
        self.sequence_number = next_seq;
        self.marker_pending = true;
        self.dtmf_event_timestamp = None;
    }

    async fn run(
        mut self,
        mut cmd_rx: mpsc::Receiver<EgressCmd>,
        ptime: Duration,
        cancel: CancellationToken,
    ) {
        // Wall-clock anchored pacing. Every tick emits exactly one ptime of
        // audio and advances the RTP timeline by that ptime. A plain
        // `tokio::time::interval` with `MissedTickBehavior::Skip` does NOT make
        // up a late tick, so the egress clock permanently falls behind the wall
        // clock (measured 91.7% of real time on a debug build over 20 s): the
        // receiver's jitter buffer drains, PLC starts filling gaps and the
        // audio turns muffled/watery. Here the schedule is an absolute
        // deadline, so short stalls are caught up by the following ticks, and
        // the catch-up burst is capped at [`MAX_CATCHUP_FRAMES`] to keep a long
        // stall from flooding the sender.
        let mut next_deadline = tokio::time::Instant::now();
        let mut catchup_frames: u32 = 0;
        // Tracks the relay/gated parked state so the pacing clock can be
        // re-anchored on both edges: while parked no tick is polled, and the
        // pending schedule would otherwise replay the whole parked span as one
        // back-to-back burst of frames.
        let mut was_parked = false;
        loop {
            // RewriteRelay parks the pacing loop: the rewrite bridge owns the
            // ICE send channel exclusively, so no frames must be produced.
            let is_relay = matches!(self.source, EgressSource::RewriteRelay { .. });
            // While gated (call not answered yet) the pipeline parks too — a
            // leg must not emit audio (even silence) to its remote before the
            // call is answered. Early-media playback switches the source to
            // Media, which still produces frames; only Silence is parked.
            let gated = self
                .gate
                .as_ref()
                .is_some_and(|g| g.load(Ordering::Acquire))
                && matches!(self.source, EgressSource::Silence);
            // While parked (relay or pre-answer silence) no frames are produced,
            // so don't arm the ptime timer at all: 1600 legs waking at 50 Hz to
            // run an empty tick branch is pure CPU. Use a pending future so the
            // select only wakes on commands/cancel.
            let parked = is_relay || gated;
            if parked != was_parked {
                // Entering/leaving the parked state is a pacing discontinuity:
                // drop whatever backlog the schedule accumulated so the unpark
                // cannot dump the parked span into the sender at once.
                next_deadline = tokio::time::Instant::now();
                catchup_frames = 0;
                was_parked = parked;
            }
            let tick: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> =
                if parked {
                    Box::pin(std::future::pending())
                } else {
                    Box::pin(tokio::time::sleep_until(next_deadline))
                };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                cmd = cmd_rx.recv() => match cmd {
                    Some(EgressCmd::FinalizeVolume(completed)) => {
                        // Terminal CDR capture owns the final window; later ticks cannot overwrite it.
                        if let Some(mut volume) = self.volume.take() { volume.finish(); }
                        if let Some(mut volume) = self.ingress_volume.take() { volume.finish(); }
                        let _ = completed.send(());
                    }
                    Some(EgressCmd::VolumeStats { enabled, config, identity }) => {
                        self.volume = enabled.then(|| crate::volume_stats::VolumeSampler::new(config, self.volume_sink.clone(), identity));
                        if !enabled { *self.volume_sink.lock() = Default::default(); }
                    }
                    Some(EgressCmd::SetSource(s, ingress)) => {
                        if let Some(mut volume) = self.ingress_volume.take() { volume.finish(); }
                        self.ingress_volume = ingress;
                        if let Some(volume) = self.volume.as_mut() { volume.reset(); }
                        let was_relay = matches!(&self.source, EgressSource::RewriteRelay { .. });
                        let will_relay = matches!(&s, EgressSource::RewriteRelay { .. });
                        // If we are switching AWAY from an active Media source,
                        // fire its on_end as interrupted so the app knows the
                        // playback was cut short (e.g. stop_play / DTMF barge).
                        let prev_on_end = match &self.source {
                            EgressSource::Media { on_end, .. } => on_end.clone(),
                            _ => None,
                        };
                        if let Some(cb) = prev_on_end {
                            cb(true);
                        }
                        // A pending EOF tail belongs to the previous source;
                        // the switch above already reported it as interrupted.
                        self.eof_tail_remaining = 0;
                        // Resample Media sources to the codec's sample rate
                        // before encoding (e.g. 24 kHz MP3 → 48 kHz opus).
                        let s = match s {
                            EgressSource::Media {
                                audio,
                                loop_playback,
                                on_end,
                            } => EgressSource::Media {
                                audio: media_source_for_codec(audio, self.codec.codec),
                                loop_playback,
                                on_end,
                            },
                            other => other,
                        };
                        // Auto-configure the resampler for TranscodePeer based
                        // on src/dst sample rate mismatch. Use the codec's actual
                        // PCM sample rate (samplerate), NOT the RTP clock_rate —
                        // G.722 has clock_rate 8000 but samplerate 16000; using
                        // clock_rate skips the resampler and doubles the pitch.
                        if let EgressSource::TranscodePeer { peer, src_sample_rate, .. } = &s {
                            // IVR/hold can leave incoming audio queued without a
                            // consumer. Start this live route at current audio,
                            // not at the oldest frame retained by the receiver.
                            // Drain here, between ticks, before this task starts
                            // consuming the new source; never wait for input.
                            std::future::poll_fn(|cx| {
                                while let std::task::Poll::Ready(Ok(_)) = peer.recv().as_mut().poll(cx) {}
                                std::task::Poll::Ready(())
                            }).await;
                            let dst_sample_rate = self.codec.codec.samplerate();
                            if *src_sample_rate != dst_sample_rate {
                                self.resampler = Some(
                                    BoxedResampler::new(
                                        *src_sample_rate as usize,
                                        dst_sample_rate as usize,
                                    )
                                    .expect("valid sample rates"),
                                );
                            } else {
                                self.resampler = None;
                            }
                        } else {
                            self.resampler = None;
                        }
                        if was_relay && !will_relay {
                            self.marker_pending = true;
                        }
                        // Silence/CNG → Media is a decoder discontinuity
                        // (especially Opus). Mark the first speech frame.
                        if matches!(&self.source, EgressSource::Silence)
                            && matches!(&s, EgressSource::Media { .. })
                        {
                            self.marker_pending = true;
                        }
                        self.dtmf_event_timestamp = None;
                        // A pending transcode accumulator belongs to the
                        // previous peer/source — never carry it across.
                        self.transcode_pending.clear();
                        // Re-anchor the pacing clock on a source switch. While
                        // the loop is parked (pre-answer gate / relay) the
                        // schedule keeps accumulating; dropping it here keeps
                        // the unpark from dumping the parked span at once.
                        next_deadline = tokio::time::Instant::now();
                        catchup_frames = 0;
                        self.source = s;
                    }
                    Some(EgressCmd::UpdateCodec(new_codec)) => {
                        self.codec = new_codec;
                        self.encoder = create_egress_encoder(new_codec.codec);
                        // Rebuild the PCM staging buffer for the new sample rate.
                        self.pcm_buf = vec![0i16; pcm_samples_per_frame(new_codec.codec, self.ptime)];
                        // Drop any resampler: TranscodePeer re-derives it on next SetSource.
                        self.resampler = None;
                        self.marker_pending = true;
                        self.dtmf_event_timestamp = None;
                        // The Inject timestamp offset is expressed in the old
                        // codec's RTP ticks; re-anchor on the next frame.
                        if let EgressSource::Inject {
                            timestamp_offset, ..
                        } = &mut self.source
                        {
                            *timestamp_offset = None;
                        }
                        // Pending PCM was decoded for the old codec rate.
                        self.transcode_pending.clear();
                    }
                    Some(EgressCmd::AdoptWireTimeline {
                        last_wire_ts,
                        next_seq,
                    }) => self.apply_adopt_wire_timeline(last_wire_ts, next_seq),
                    None => break,
                },
                _ = tick => {
                    let now = tokio::time::Instant::now();
                    if let Some(behind) = advance_pacing(
                        &mut next_deadline,
                        now,
                        ptime,
                        &mut catchup_frames,
                    ) && behind >= ptime
                    {
                        // Rate-limit: repeated stalls of the same class are
                        // one incident; only re-warn when the stall grows.
                        // After a 60s quiet stretch reset the bar so a NEW,
                        // smaller incident still warns.
                        let behind_ms = behind.as_millis() as u64;
                        if let Some((_, at)) = self.last_pacing_warn {
                            if now - at >= tokio::time::Duration::from_secs(60) {
                                self.last_pacing_warn = None;
                            }
                        }
                        let notify = self
                            .last_pacing_warn
                            .map(|(last, _)| behind_ms > last + 100)
                            .unwrap_or(true);
                        if notify {
                            self.last_pacing_warn = Some((behind_ms, now));
                            if let Some(id) = &self.identity {
                                warn!(
                                    session_leg = %id,
                                    behind_ms,
                                    max_catchup_frames = MAX_CATCHUP_FRAMES,
                                    "egress pacing fell behind; dropped the remaining backlog"
                                );
                            } else {
                                warn!(
                                    behind_ms,
                                    max_catchup_frames = MAX_CATCHUP_FRAMES,
                                    "egress pacing fell behind; dropped the remaining backlog"
                                );
                            }
                        }
                    }
                    if let Some(volume) = self.volume.as_mut() {
                        volume.advance(now);
                    }
                    if let Some(volume) = self.ingress_volume.as_mut() {
                        volume.advance(now);
                    }
                    if let Some(frame) = self.next_frame().await {
                        let clear_marker = self.marker_pending;
                        let stamp_ts = frame.rtp_timestamp;
                        let stamp_seq = frame.sequence_number;
                        if self.sender.try_send(MediaSample::Audio(frame)).is_err() {
                            // Frame never reached the packetizer. Roll back the
                            // paced timeline so we do not leave a seq/ts hole —
                            // Chrome treats those as loss and PLC clicks (app
                            // IVR only; RewriteRelay parks this loop).
                            self.rollback_unsent_timeline(stamp_ts, stamp_seq);
                            trace!(
                                "egress: sender full, dropped frame and rolled back timeline"
                            );
                        } else if clear_marker {
                            self.marker_pending = false;
                        }
                    }
                }
            }
        }
        if let Some(volume) = self.volume.as_mut() { volume.finish(); }
        if let Some(volume) = self.ingress_volume.as_mut() { volume.finish(); }
    }

    /// Produce exactly one frame for this tick. Sources that have no data fall
    /// back to silence so the outgoing stream never gaps.
    async fn next_frame(&mut self) -> Option<AudioFrame> {
        // Move the source out so other `self` fields (encoder, pcm_buf) are
        // freely accessible inside the match (avoids &mut-self / &mut-source
        // aliasing). Put it back at the end.
        let mut source = std::mem::replace(&mut self.source, EgressSource::Silence);

        let frame = match &mut source {
            EgressSource::RewriteRelay { .. } => {
                // The pacing loop skips ticks while a relay is active, so we
                // should never get here; keep a silent fallback just in case.
                let encoded = self.encode_silence();
                self.build_frame(encoded)
            }
            EgressSource::Silence => {
                let encoded = self.encode_silence();
                self.build_frame(encoded)
            }
            EgressSource::Media {
                audio,
                loop_playback,
                on_end,
                ..
            } => {
                let n = audio.read_samples(&mut self.pcm_buf);
                let encoded: Bytes = if n == 0 {
                    if !audio.has_data() {
                        // True EOF (file ended / channel sender dropped + drained).
                        //
                        // Keep streaming silence for a short grace tail before
                        // signaling completion: frames already handed to the
                        // sender still need queue + network + remote
                        // jitter-buffer time to actually play out, and apps
                        // hang up the moment they get the completion event.
                        if !*loop_playback && self.eof_tail_total > 0 {
                            if self.eof_tail_remaining == 0 {
                                self.eof_tail_remaining = self.eof_tail_total;
                            }
                            self.eof_tail_remaining -= 1;
                            if self.eof_tail_remaining == 0 {
                                if let Some(cb) = on_end.take() {
                                    cb(false);
                                }
                                source = EgressSource::Silence;
                            }
                            // else: stay in Media; the tail keeps ticking.
                        } else {
                            if let Some(cb) = on_end.take() {
                                cb(false);
                            }
                            source = EgressSource::Silence;
                        }
                        self.encode_silence()
                    } else if *loop_playback {
                        let _ = audio.reset();
                        let n2 = audio.read_samples(&mut self.pcm_buf);
                        if n2 == 0 {
                            self.encode_silence()
                        } else {
                            self.encode_pcm_frame(n2)
                        }
                    } else {
                        // Live source underrun (ChannelAudioSource between app
                        // TTS chunks). Keep RTP cadence with digital silence —
                        // comfort noise here pops when the next chunk arrives.
                        //
                        // Brief gaps are NORMAL (every chunk boundary);
                        // sustained silence is what listeners hear as a hole
                        // (2026-11-23 production: 5.85s of silent hold music).
                        // Warn only once the hole persists ~1s.
                        self.underrun_ticks = self.underrun_ticks.saturating_add(1);
                        let now = std::time::Instant::now();
                        if underrun_warn_due(
                            self.underrun_ticks,
                            self.last_media_underrun_warn,
                            now,
                        ) {
                            self.last_media_underrun_warn = Some(now);
                            warn!(
                                session_leg = self.identity.as_deref().unwrap_or(""),
                                underrun_ticks = self.underrun_ticks,
                                "media source underrun sustained >1s; emitting \
                                 digital silence (listeners hear a hole — \
                                 upstream stall/fetch)"
                            );
                        }
                        self.encode_digital_silence()
                    }
                } else {
                    self.encode_pcm_frame(n)
                };
                self.build_frame(encoded)
            }
            EgressSource::Inject { rx, timestamp_offset, behind_frames } => {
                // Drain-to-live: play the newest queued frame and shed anything
                // older. A pipeline stall elsewhere (this task late, mixer
                // hiccup) must surface as a brief content skip — never as
                // seconds of accumulated lag (production 2026-11-23: repeated
                // 0.4-0.7s pacing stalls grew merged-conference delay to
                // seconds because every queued frame was replayed late).
                let mut newest: Option<MediaSample> = None;
                let mut shed = 0u64;
                {
                    let mut rx = rx.lock();
                    while let Ok(sample) = rx.try_recv() {
                        if newest.is_some() {
                            shed += 1;
                        }
                        newest = Some(sample);
                    }
                }
                let passed = newest.and_then(|sample| match sample {
                    MediaSample::Audio(frame) => Some(frame),
                    MediaSample::Video(_) => None,
                });
                if shed > 0 {
                    // Routine small sheds are expected under CPU-quota
                    // throttling (throttle-as-norm); only a drop big enough
                    // to hear (>= ~250ms of content) is warn-worthy.
                    let now = std::time::Instant::now();
                    let shed_ms = shed * self.ptime.as_millis() as u64;
                    let warn_worthy = shed_ms >= 250;
                    let min_gap = if warn_worthy {
                        Duration::from_secs(1)
                    } else {
                        Duration::from_secs(5)
                    };
                    if self
                        .last_inject_shed_warn
                        .map(|t| now - t >= min_gap)
                        .unwrap_or(true)
                    {
                        self.last_inject_shed_warn = Some(now);
                        if warn_worthy {
                            warn!(
                                session_leg = self.identity.as_deref().unwrap_or(""),
                                shed_frames = shed,
                                shed_ms,
                                "conference downlink backlog shed to live \
                                 (stall became a skip, not lag)"
                            );
                        } else {
                            debug!(
                                session_leg = self.identity.as_deref().unwrap_or(""),
                                shed_frames = shed,
                                shed_ms,
                                "conference downlink backlog shed to live \
                                 (routine under CPU throttling)"
                            );
                        }
                    }
                }
                match passed {
                    Some(frame) => {
                        // Follow the producer's timeline (the mixer/forward
                        // loop), not the egress ticker: that removes the
                        // clock drift that used to punch periodic silence
                        // into a conference stream. The first frame only
                        // establishes an offset, so switching an existing
                        // leg onto Inject does not jump its SSRC timeline.
                        let target = match *timestamp_offset {
                            Some(offset) => frame.rtp_timestamp.wrapping_add(offset),
                            None => {
                                *timestamp_offset = Some(
                                    self.next_rtp_timestamp
                                        .wrapping_sub(frame.rtp_timestamp),
                                );
                                self.next_rtp_timestamp
                            }
                        };
                        // Never rewind; when the producer has fallen behind
                        // (underrun already advanced the timeline) the frame
                        // is played at the current position instead. If that
                        // keeps happening, the producer's timeline was
                        // rebuilt: re-anchor the offset once at the current
                        // position so later producer jumps are followed
                        // again, without ever moving the wire backwards.
                        let delta = target.wrapping_sub(self.next_rtp_timestamp) as i32;
                        if delta >= 0 {
                            self.next_rtp_timestamp = target;
                            *behind_frames = 0;
                        } else {
                            *behind_frames = behind_frames.saturating_add(1);
                            if *behind_frames >= INJECT_REANCHOR_FRAMES {
                                *timestamp_offset = Some(
                                    self.next_rtp_timestamp
                                        .wrapping_sub(frame.rtp_timestamp),
                                );
                                *behind_frames = 0;
                            }
                        }
                        let mut output = self.build_frame(frame.data);
                        output.marker |= frame.marker;
                        output
                    }
                    None => {
                        // Same as live Media underrun: do not insert CNG between
                        // app-injected bursts.
                        let encoded = self.encode_digital_silence();
                        self.build_frame(encoded)
                    }
                }
            }
            EgressSource::TranscodePeer {
                peer,
                decoder,
                source_audio_payload_type,
                src_sample_rate,
                primed,
                ..
            } => {
                // Jitter-tolerant transcode pull. Per tick: non-blockingly
                // drain EVERY frame the peer's receiver track already holds
                // (decode → accumulate), then emit one ptime from the
                // accumulator. A frame that arrives late is decoded on the
                // next tick and carried in `transcode_pending` instead of
                // colliding with an inserted silence frame — under network
                // jitter the old per-tick blocking `timeout(ptime, recv)`
                // punched silent slots between speech frames (production
                // incident 2026-11-13: broadband noise after hold/resume on
                // G729↔PCMA calls). Only a REAL network gap (accumulator
                // drained) falls back to comfort-noise here.
                let frame_samples = self.pcm_buf.len();
                let mut drained_any = false;
                let mut dtmf_input: Option<AudioFrame> = None;
                std::future::poll_fn(|cx| {
                    loop {
                        // Cap first: trim the oldest surplus even when no new
                        // frame arrives this round (burst guard).
                        let excess =
                            self.transcode_pending.len().saturating_sub(frame_samples * TRANSCODE_PENDING_MAX_FRAMES);
                        if excess > 0 {
                            self.transcode_pending.drain(..excess);
                            self.transcode_overflow_samples += excess as u64;
                        }
                        if dtmf_input.is_some()
                            || self.transcode_pending.len()
                                >= frame_samples * TRANSCODE_PENDING_MAX_FRAMES
                        {
                            return std::task::Poll::Ready(());
                        }
                        match peer.recv().as_mut().poll(cx) {
                            std::task::Poll::Ready(Ok(MediaSample::Audio(input))) => {
                                if input
                                    .payload_type
                                    .is_none_or(|pt| pt == *source_audio_payload_type)
                                {
                                    let mut pcm = decoder.decode(&input.data);
                                    if let Some(volume) = self.ingress_volume.as_mut() {
                                        volume.observe(&pcm, *src_sample_rate);
                                    }
                                    if let Some(rs) = &mut self.resampler {
                                        pcm = rs.resample(&pcm);
                                    }
                                    self.transcode_pending.extend_from_slice(&pcm);
                                    *primed = true;
                                    drained_any = true;
                                } else {
                                    // Telephone-event frame popped mid-drain:
                                    // emit it on this tick, exactly like a
                                    // DTMF frame arriving before the drain.
                                    dtmf_input = Some(input);
                                    return std::task::Poll::Ready(());
                                }
                            }
                            std::task::Poll::Ready(Ok(_)) => {}
                            std::task::Poll::Ready(Err(_)) => {
                                return std::task::Poll::Ready(())
                            }
                            std::task::Poll::Pending => return std::task::Poll::Ready(()),
                        }
                    }
                })
                .await;
                if let Some(input) = dtmf_input {
                    match self.build_dtmf_frame(&input) {
                        Some(frame) => frame,
                        // `primed` is already true here (a first audio frame
                        // was decoded earlier), so a non-mappable event emits
                        // silence instead of skipping the tick.
                        None => {
                            let encoded = self.encode_silence();
                            self.build_frame(encoded)
                        }
                    }
                } else if !self.transcode_armed {
                    // Prebuffer: hold emitting until two full frames are on
                    // hand so ordinary network jitter (±1 tick arrival) is
                    // absorbed by the buffer instead of emitting CN holes.
                    if self.transcode_pending.len() >= frame_samples * 2 {
                        self.transcode_armed = true;
                        let encoded = self.encode_pending_frame(frame_samples);
                        self.build_frame(encoded)
                    } else if *primed {
                        let encoded = self.encode_silence();
                        self.build_frame(encoded)
                    } else {
                        self.source = source;
                        return None;
                    }
                } else if self.transcode_pending.len() >= frame_samples {
                    // At least one full frame accumulated: emit exactly one
                    // ptime, carry the remainder over.
                    let encoded = self.encode_pending_frame(frame_samples);
                    self.build_frame(encoded)
                } else if *primed {
                    // Real network gap: comfort-noise so the remote PLC
                    // covers it. Late frames continue to merge into the
                    // following slots without punching holes.
                    tracing::trace!("transcode: accumulator drained, emitting comfort noise");
                    let encoded = self.encode_silence();
                    self.build_frame(encoded)
                } else {
                    // Still unprimed (ICE/DTLS setup): skip the tick entirely
                    // so the setup window does not inflate the callee's
                    // silence_frames.
                    self.source = source;
                    return None;
                }
            }
        };

        self.source = source;
        self.advance_sequence();
        Some(frame)
    }

    fn build_dtmf_frame(&mut self, source: &AudioFrame) -> Option<AudioFrame> {
        let payload_type = self.codec.dtmf_payload_type?;
        let payload = crate::telephone_event::map_telephone_event_duration(
            &source.data,
            source.clock_rate,
            self.codec.clock_rate,
        )?;

        let rtp_timestamp = match self.dtmf_event_timestamp {
            Some((source_timestamp, output_timestamp))
                if source_timestamp == source.rtp_timestamp =>
            {
                output_timestamp
            }
            _ => {
                let output_timestamp = self.next_rtp_timestamp;
                self.dtmf_event_timestamp = Some((source.rtp_timestamp, output_timestamp));
                output_timestamp
            }
        };
        if payload[1] & 0x80 != 0 {
            let duration = u16::from_be_bytes([payload[2], payload[3]]) as u32;
            let event_end = rtp_timestamp.wrapping_add(duration);
            if event_end.wrapping_sub(self.next_rtp_timestamp) as i32 > 0 {
                self.next_rtp_timestamp = event_end;
            }
        }

        Some(AudioFrame {
            rtp_timestamp,
            clock_rate: self.codec.clock_rate,
            data: Bytes::from(payload),
            sequence_number: Some(self.sequence_number),
            payload_type: Some(payload_type),
            marker: source.marker,
            header_extension: None,
            source_addr: None,
            raw_packet: None,
        })
    }

    fn encode_observed_pcm(&mut self) -> Bytes {
        if let Some(volume) = self.volume.as_mut() {
            volume.observe(&self.pcm_buf, self.codec.codec.samplerate());
        }
        self.encoder.encode(&self.pcm_buf).into()
    }

    /// Encode a full ptime PCM frame. Short reads (EOF tail) are zero-padded
    /// so Opus/PCMU always see a complete frame matching the RTP timestamp step.
    fn encode_pcm_frame(&mut self, n: usize) -> Bytes {
        if n < self.pcm_buf.len() {
            self.pcm_buf[n..].fill(0);
        }
        self.encode_observed_pcm()
    }

    /// True digital silence (zeros). Used for live underruns so the decoder
    /// does not hear comfort-noise → speech transitions as clicks.
    fn encode_digital_silence(&mut self) -> Bytes {
        self.pcm_buf.fill(0);
        self.encode_observed_pcm()
    }

    /// Zero-fill the PCM buffer (silence).
    fn encode_silence(&mut self) -> Bytes {
        if self.codec.comfort_noise && self.noise_amplitude > 0.0 {
            for s in self.pcm_buf.iter_mut() {
                // LCG uniform in (-1, 1).
                self.noise_state = self
                    .noise_state
                    .wrapping_mul(1_664_525)
                    .wrapping_add(1_013_904_223);
                let white = ((self.noise_state as f32 / u32::MAX as f32) * 2.0) - 1.0;
                // One-pole lowpass → soft "room tone" instead of harsh static.
                self.noise_lp += 0.15 * (white - self.noise_lp);
                *s = (self.noise_lp * self.noise_amplitude) as i16;
            }
        } else {
            for s in self.pcm_buf.iter_mut() {
                *s = 0;
            }
        }
        self.encode_observed_pcm()
    }

    /// Encode exactly one ptime frame from the transcode accumulator,
    /// consuming the samples. Caller guarantees at least `frame_samples`
    /// samples are pending (`frame_samples == self.pcm_buf.len()`).
    fn encode_pending_frame(&mut self, frame_samples: usize) -> Bytes {
        self.pcm_buf
            .copy_from_slice(&self.transcode_pending[..frame_samples]);
        self.transcode_pending.drain(..frame_samples);
        self.encode_observed_pcm()
    }

    /// Encode a zero-padded frame from a partial transcode accumulator
    /// (fewer than one frame pending), consuming the samples: every sample
    /// is emitted exactly once. Without the drain the partial would also be
    /// folded into the next full frame — an audible repeat after any dry
    /// tick on a short-ptime peer.
    #[allow(dead_code)]
    fn encode_pending_padded(&mut self, frame_samples: usize) -> Bytes {
        let n = self.transcode_pending.len().min(frame_samples);
        self.pcm_buf[..n].copy_from_slice(&self.transcode_pending[..n]);
        self.pcm_buf[n..].fill(0);
        self.transcode_pending.drain(..n);
        self.encode_observed_pcm()
    }

    /// Build the outbound `AudioFrame` from an already-encoded payload.
    fn build_frame(&mut self, data: Bytes) -> AudioFrame {
        let rtp_timestamp = self.next_rtp_timestamp;
        self.next_rtp_timestamp = self
            .next_rtp_timestamp
            .wrapping_add(self.codec_rtp_ticks_per_frame());
        AudioFrame {
            rtp_timestamp,
            clock_rate: self.codec.clock_rate,
            data,
            sequence_number: Some(self.sequence_number),
            payload_type: Some(self.codec.payload_type),
            marker: self.marker_pending,
            header_extension: None,
            source_addr: None,
            raw_packet: None,
        }
    }

    fn advance_sequence(&mut self) {
        self.sequence_number = self.sequence_number.wrapping_add(1);
    }

    /// Undo [`Self::next_frame`] timeline advances for a frame that never left
    /// the egress task (e.g. `try_send` WouldBlock). Next successful frame
    /// reuses the same RTP timestamp and sequence number.
    fn rollback_unsent_timeline(&mut self, rtp_timestamp: u32, sequence_number: Option<u16>) {
        self.next_rtp_timestamp = rtp_timestamp;
        if let Some(seq) = sequence_number {
            self.sequence_number = seq;
        }
        // Keep `marker_pending`: the unsent frame may have carried the marker.
    }

    fn codec_rtp_ticks_per_frame(&self) -> u32 {
        ((self.codec.clock_rate as u128 * self.ptime.as_nanos()) / 1_000_000_000) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustrtc::media::MediaKind;
    use rustrtc::media::track::sample_track;

    #[test]
    fn underrun_warn_only_when_sustained() {
        let now = std::time::Instant::now();
        // Short gaps: never warn regardless of history.
        assert!(!underrun_warn_due(1, None, now));
        assert!(!underrun_warn_due(49, None, now));
        // Crosses the 1s mark: warn.
        assert!(underrun_warn_due(50, None, now));
        assert!(underrun_warn_due(51, None, now));
        // Persisting: re-warn only every 5s.
        assert!(!underrun_warn_due(60, Some(now - Duration::from_secs(1)), now));
        assert!(underrun_warn_due(60, Some(now - Duration::from_secs(6)), now));
        // A NEW short hole after an old warning stays quiet.
        assert!(!underrun_warn_due(10, Some(now - Duration::from_secs(30)), now));
    }

    /// A minimal AudioSource that emits a constant-amplitude PCM sine-ish ramp,
    /// looping forever.
    struct LoopingBeep {
        rate: u32,
        pos: usize,
    }

    impl AudioSource for LoopingBeep {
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
        fn reset(&mut self) -> Result<()> {
            self.pos = 0;
            Ok(())
        }
    }

    fn pcmu_codec() -> EgressCodec {
        EgressCodec {
            codec: CodecType::PCMU,
            payload_type: 0,
            clock_rate: 8000,
            dtmf_payload_type: Some(101),
            comfort_noise: false,
            comfort_noise_level_db: -35.0,
        }
    }

    #[test]
    fn egress_opus_encoder_uses_mono_toc() {
        let mut enc = create_egress_encoder(CodecType::Opus);
        let pkt = enc.encode(&vec![1_000i16; 960]);
        assert!(!pkt.is_empty(), "mono Opus must encode");
        assert_eq!(
            pkt[0] & 0x04,
            0,
            "egress Opus TOC must be mono (Chrome offer has no stereo=1)"
        );
    }

    #[test]
    fn stock_create_encoder_opus_is_stereo_toc() {
        // Guards against silently flipping create_egress_encoder back to the
        // stock stereo default — that path is what we intentionally avoid.
        let mut enc = create_encoder(CodecType::Opus);
        let pkt = enc.encode(&vec![1_000i16; 960]);
        assert!(!pkt.is_empty());
        assert_ne!(pkt[0] & 0x04, 0, "stock create_encoder(Opus) is stereo");
    }

    #[tokio::test]
    async fn silence_pipeline_emits_frames_at_ptime() {
        let (sender, _track, _fb) = sample_track(MediaKind::Audio, 64);
        let pipe = EgressPipeline::start_with_gate(
            sender,
            pcmu_codec(),
            EgressSource::Silence,
            Some(20),
            None,
            None,
        );

        assert!(pipe.volume_summary(Duration::from_secs(2)).is_none());
        let config = crate::quality_stats::QualityStatsConfig {
            sample_interval_ms: 250, ..Default::default()
        };
        pipe.set_volume_stats(true, config.clone(), None)
            .unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        let volume = pipe.volume_summary(Duration::from_secs(2)).unwrap();
        assert!(volume.sample_count > 0);
        assert_eq!(volume.rms, 0.0);
        assert_eq!(volume.attenuation_dbov, 127, "observed silence is distinct from unavailable PCM");
        pipe.set_volume_stats(false, config, None)
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(pipe.volume_summary(Duration::from_secs(2)).is_none());
        // Let a few ticks elapse, then stop and inspect via the shared sender
        // drop_count isn't exposed; instead we just assert the task runs and
        // stops cleanly. The frame content is verified in the unit test below.
        tokio::time::sleep(Duration::from_millis(70)).await;
        pipe.stop();
        // No panic = the pacing task produced frames without error.
    }

    #[tokio::test]
    async fn comfort_noise_emits_nonzero_silence_frames() {
        let (sender, _track, _fb) = sample_track(MediaKind::Audio, 64);
        let codec = EgressCodec {
            codec: CodecType::PCMU,
            payload_type: 0,
            clock_rate: 8000,
            dtmf_payload_type: Some(101),
            comfort_noise: true,
            comfort_noise_level_db: -30.0,
        };
        let spf = pcm_samples_per_frame(codec.codec, Duration::from_millis(20));
        let mut task = EgressTask {
            volume: None,
            volume_sink: Arc::new(parking_lot::Mutex::new(Default::default())),
            sender,
            codec,
            encoder: create_encoder(CodecType::PCMU),
            source: EgressSource::Silence,
            resampler: None,
            ptime: Duration::from_millis(20),
            gate: None,
            next_rtp_timestamp: 0,
            sequence_number: 0,
            marker_pending: false,
            dtmf_event_timestamp: None,
            pcm_buf: vec![0i16; spf],
            noise_state: 0x9E37_79B9,
            noise_amplitude: 10f32.powf(-30.0 / 20.0) * i16::MAX as f32,
            noise_lp: 0.0,
            eof_tail_total: 0,
            eof_tail_remaining: 0,
            transcode_pending: Vec::new(),
            transcode_overflow_samples: 0,
            transcode_armed: false,
            ingress_volume: None,
            identity: None,
            last_pacing_warn: None,
            last_inject_shed_warn: None,
            last_media_underrun_warn: None,
            underrun_ticks: 0,
        };
        // With CNG on, the encoded silence frame must differ from a pure
        // zero-encode: a zero PCMU frame is all 0xFF (μ-law of 0) and any
        // deviation proves non-zero samples reached the encoder.
        let with_noise = task.next_frame().await.expect("frame").data;
        let zeros = vec![0u8; with_noise.len()];
        assert_ne!(
            &with_noise[..],
            &zeros[..],
            "CNG must not be digital silence"
        );
        assert!(
            with_noise.iter().any(|&b| b != 0xFF),
            "CNG Silence path must not encode as digital μ-law silence (0xFF)"
        );
    }

    /// Regression: when the egress→packetizer ring is full, older code dropped
    /// the frame but kept the advanced RTP timestamp/seq. Chrome then saw a
    /// hole and PLC-clicked (app/IVR only). Rollback must reuse the same stamp.
    #[tokio::test]
    async fn unsent_frame_rollback_reuses_timestamp_and_seq() {
        let (sender, _track, _fb) = sample_track(MediaKind::Audio, 1);
        let codec = EgressCodec {
            codec: CodecType::PCMU,
            payload_type: 0,
            clock_rate: 8000,
            dtmf_payload_type: Some(101),
            comfort_noise: false,
            comfort_noise_level_db: -35.0,
        };
        let spf = pcm_samples_per_frame(codec.codec, Duration::from_millis(20));
        let mut task = EgressTask {
            volume: None,
            volume_sink: Arc::new(parking_lot::Mutex::new(Default::default())),
            sender: sender.clone(),
            codec,
            encoder: create_encoder(CodecType::PCMU),
            source: EgressSource::Silence,
            resampler: None,
            ptime: Duration::from_millis(20),
            gate: None,
            next_rtp_timestamp: 10_000,
            sequence_number: 42,
            marker_pending: true,
            dtmf_event_timestamp: None,
            pcm_buf: vec![0i16; spf],
            noise_state: 1,
            noise_amplitude: 0.0,
            noise_lp: 0.0,
            eof_tail_total: 0,
            eof_tail_remaining: 0,
            transcode_pending: Vec::new(),
            transcode_overflow_samples: 0,
            transcode_armed: false,
            ingress_volume: None,
            identity: None,
            last_pacing_warn: None,
            last_inject_shed_warn: None,
            last_media_underrun_warn: None,
            underrun_ticks: 0,
        };

        let first = task.next_frame().await.expect("first frame");
        assert_eq!(first.rtp_timestamp, 10_000);
        assert_eq!(first.sequence_number, Some(42));
        assert!(first.marker);

        // Queue depth 1: accept first, second WouldBlock.
        sender.try_send(MediaSample::Audio(first.clone())).unwrap();
        let second = task.next_frame().await.expect("second frame");
        assert_eq!(second.rtp_timestamp, 10_160);
        assert_eq!(second.sequence_number, Some(43));
        assert!(
            sender.try_send(MediaSample::Audio(second.clone())).is_err(),
            "capacity-1 ring must WouldBlock on second push"
        );
        task.rollback_unsent_timeline(second.rtp_timestamp, second.sequence_number);
        assert!(
            task.marker_pending,
            "rollback must keep marker for the unsent frame"
        );

        let retried = task.next_frame().await.expect("retried frame");
        assert_eq!(
            retried.rtp_timestamp, second.rtp_timestamp,
            "retried frame must reuse the rolled-back timestamp (no wire hole)"
        );
        assert_eq!(
            retried.sequence_number, second.sequence_number,
            "retried frame must reuse the rolled-back sequence"
        );
    }

    /// Regression: switching a relayed leg's egress to the paced pipeline
    /// (hold music, IVR prompt on a bridged call) adopted only the wire RTP
    /// timestamp, not the sequence number -- the emitted frames carried a
    /// stale private sequence on the same SSRC. The adopt must resume the
    /// wire sequence space.
    #[tokio::test]
    async fn adopt_wire_timeline_resumes_wire_sequence_space() {
        let (sender, _track, _fb) = sample_track(MediaKind::Audio, 8);
        let codec = EgressCodec {
            codec: CodecType::PCMU,
            payload_type: 0,
            clock_rate: 8000,
            dtmf_payload_type: Some(101),
            comfort_noise: false,
            comfort_noise_level_db: -35.0,
        };
        let spf = pcm_samples_per_frame(codec.codec, Duration::from_millis(20));
        let mut task = EgressTask {
            volume: None,
            volume_sink: Arc::new(parking_lot::Mutex::new(Default::default())),
            sender: sender.clone(),
            codec,
            encoder: create_encoder(CodecType::PCMU),
            source: EgressSource::Silence,
            resampler: None,
            ptime: Duration::from_millis(20),
            gate: None,
            // Stale private counter: the pipeline never emitted while the
            // relay owned the wire.
            next_rtp_timestamp: 500,
            sequence_number: 3,
            marker_pending: false,
            dtmf_event_timestamp: None,
            pcm_buf: vec![0i16; spf],
            noise_state: 1,
            noise_amplitude: 0.0,
            noise_lp: 0.0,
            eof_tail_total: 0,
            eof_tail_remaining: 0,
            transcode_pending: Vec::new(),
            transcode_overflow_samples: 0,
            transcode_armed: false,
            ingress_volume: None,
            identity: None,
            last_pacing_warn: None,
            last_inject_shed_warn: None,
            last_media_underrun_warn: None,
            underrun_ticks: 0,
        };

        // The relay left the wire at ts 777_600 with the receiver having
        // consumed sequences up to 9_000.
        task.apply_adopt_wire_timeline(777_600, 9_001);

        let first = task.next_frame().await.expect("first adopted frame");
        assert_eq!(
            first.rtp_timestamp,
            777_600 + 160,
            "timestamp must continue one ptime past the wire"
        );
        assert_eq!(
            first.sequence_number,
            Some(9_001),
            "sequence must continue the wire space, not the stale private counter"
        );
        assert!(first.marker, "source switch must mark a talkspurt start");
        // The run loop clears marker_pending once the frame is accepted by
        // the sender ring -- emulate that for the second tick.
        task.marker_pending = false;

        let second = task.next_frame().await.expect("second frame");
        assert_eq!(second.sequence_number, Some(9_002));
        assert!(!second.marker, "marker applies to the first frame only");
    }

    /// Regression: app/TTS streaming (`ChannelAudioSource`) underruns used to
    /// insert comfort noise. CNG→speech at every chunk boundary sounded like
    /// a periodic pop (~1 s). Hold/`Silence` may still use CNG; live underruns
    /// must stay digital silence. Prior tests never exercised this path
    /// (IVR file play has no underrun; p2p uses RewriteRelay).
    #[tokio::test]
    async fn live_channel_underrun_emits_digital_silence_not_cng() {
        let (pcm_tx, pcm_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(8);
        let (sender, _track, _fb) = sample_track(MediaKind::Audio, 64);
        let codec = EgressCodec {
            codec: CodecType::PCMU,
            payload_type: 0,
            clock_rate: 8000,
            dtmf_payload_type: Some(101),
            comfort_noise: true,
            comfort_noise_level_db: -20.0,
        };
        let spf = pcm_samples_per_frame(codec.codec, Duration::from_millis(20));
        let mut task = EgressTask {
            volume: None,
            volume_sink: Arc::new(parking_lot::Mutex::new(Default::default())),
            sender,
            codec,
            encoder: create_encoder(CodecType::PCMU),
            source: EgressSource::Media {
                audio: Box::new(crate::audio_source::ChannelAudioSource::new(pcm_rx, 8000)),
                loop_playback: false,
                on_end: None,
            },
            resampler: None,
            ptime: Duration::from_millis(20),
            gate: None,
            next_rtp_timestamp: 0,
            sequence_number: 0,
            marker_pending: false,
            dtmf_event_timestamp: None,
            pcm_buf: vec![0i16; spf],
            noise_state: 0x9E37_79B9,
            noise_amplitude: 10f32.powf(-20.0 / 20.0) * i16::MAX as f32,
            noise_lp: 0.0,
            eof_tail_total: 0,
            eof_tail_remaining: 0,
            transcode_pending: Vec::new(),
            transcode_overflow_samples: 0,
            transcode_armed: false,
            ingress_volume: None,
            identity: None,
            last_pacing_warn: None,
            last_inject_shed_warn: None,
            last_media_underrun_warn: None,
            underrun_ticks: 0,
        };

        pcm_tx.try_send(vec![2_000i16; spf]).unwrap();
        let speech = task.next_frame().await.expect("speech frame");

        let mut ref_enc = create_encoder(CodecType::PCMU);
        let digital_ref: Bytes = ref_enc.encode(&vec![0i16; spf]).into();
        assert_ne!(
            speech.data, digital_ref,
            "speech frame should not be silence"
        );

        // No more PCM queued → live underrun (sender still alive).
        let gap = task.next_frame().await.expect("underrun frame");
        assert_eq!(
            gap.data, digital_ref,
            "live underrun must match digital-silence encode, not CNG"
        );
        assert!(
            matches!(task.source, EgressSource::Media { .. }),
            "underrun must not EOF while the PCM sender is alive"
        );

        // Resume with another chunk — still Media, still contiguous cadence.
        pcm_tx.try_send(vec![3_000i16; spf]).unwrap();
        let resume = task.next_frame().await.expect("resumed speech");
        assert_ne!(resume.data, digital_ref);
        assert_eq!(
            resume.rtp_timestamp,
            gap.rtp_timestamp.wrapping_add(160),
            "timestamp must keep ptime steps across the underrun"
        );

        // Separate sanity: Silence+CNG is distinguishable from digital silence.
        task.source = EgressSource::Silence;
        let cng = task.next_frame().await.expect("cng frame");
        assert_ne!(
            cng.data, digital_ref,
            "sanity: EgressSource::Silence with CNG must not equal digital silence"
        );
    }

    /// Same underrun contract for [`EgressSource::Inject`] (MCU / app push).
    #[tokio::test]
    async fn inject_underrun_emits_digital_silence_not_cng() {
        let (inj_tx, inj_rx) = tokio::sync::mpsc::channel::<MediaSample>(4);
        let (sender, _track, _fb) = sample_track(MediaKind::Audio, 64);
        let codec = EgressCodec {
            codec: CodecType::PCMU,
            payload_type: 0,
            clock_rate: 8000,
            dtmf_payload_type: Some(101),
            comfort_noise: true,
            comfort_noise_level_db: -20.0,
        };
        let spf = pcm_samples_per_frame(codec.codec, Duration::from_millis(20));
        let mut task = EgressTask {
            volume: None,
            volume_sink: Arc::new(parking_lot::Mutex::new(Default::default())),
            sender,
            codec,
            encoder: create_encoder(CodecType::PCMU),
            source: EgressSource::Inject {
                rx: parking_lot::Mutex::new(inj_rx),
                timestamp_offset: None,
                behind_frames: 0,
            },
            resampler: None,
            ptime: Duration::from_millis(20),
            gate: None,
            next_rtp_timestamp: 0,
            sequence_number: 0,
            marker_pending: false,
            dtmf_event_timestamp: None,
            pcm_buf: vec![0i16; spf],
            noise_state: 0x9E37_79B9,
            noise_amplitude: 10f32.powf(-20.0 / 20.0) * i16::MAX as f32,
            noise_lp: 0.0,
            eof_tail_total: 0,
            eof_tail_remaining: 0,
            transcode_pending: Vec::new(),
            transcode_overflow_samples: 0,
            transcode_armed: false,
            ingress_volume: None,
            identity: None,
            last_pacing_warn: None,
            last_inject_shed_warn: None,
            last_media_underrun_warn: None,
            underrun_ticks: 0,
        };

        let mut ref_enc = create_encoder(CodecType::PCMU);
        let digital_ref: Bytes = ref_enc.encode(&vec![0i16; spf]).into();
        let gap = task.next_frame().await.expect("inject underrun frame");
        assert_eq!(
            gap.data, digital_ref,
            "Inject underrun must match digital-silence encode, not CNG"
        );

        // A mixer supplies its own unrelated timestamp/sequence. Its payload
        // must use the same leg timeline as the silence before and after it.
        let injected = AudioFrame {
            rtp_timestamp: 1_000_000,
            clock_rate: 8000,
            data: ref_enc.encode(&vec![2_000i16; spf]).into(),
            sequence_number: Some(5000),
            payload_type: Some(0),
            marker: true,
            header_extension: None,
            raw_packet: None,
            source_addr: None,
        };
        inj_tx.try_send(MediaSample::Audio(injected.clone())).unwrap();
        let speech = task.next_frame().await.unwrap();
        assert_eq!(speech.data, injected.data);
        assert!(speech.marker);
        assert_eq!(speech.rtp_timestamp, gap.rtp_timestamp.wrapping_add(160));
        assert_eq!(speech.sequence_number, Some(1));

        let underrun = task.next_frame().await.unwrap();
        assert_eq!(underrun.data, digital_ref);
        assert_eq!(underrun.rtp_timestamp, speech.rtp_timestamp.wrapping_add(160));
        assert_eq!(underrun.sequence_number, Some(2));

        inj_tx.try_send(MediaSample::Audio(AudioFrame {
            rtp_timestamp: 1_000_160,
            sequence_number: Some(5001),
            ..injected.clone()
        })).unwrap();
        let resumed = task.next_frame().await.unwrap();
        assert_eq!(resumed.data, injected.data);
        assert_eq!(resumed.rtp_timestamp, underrun.rtp_timestamp.wrapping_add(160));
        assert_eq!(resumed.sequence_number, Some(3));

        task.source = EgressSource::Silence;
        let after = task.next_frame().await.unwrap();
        assert_eq!(after.rtp_timestamp, resumed.rtp_timestamp.wrapping_add(160));
        assert_eq!(after.sequence_number, Some(4));
    }

    fn inject_task() -> (EgressTask, mpsc::Sender<MediaSample>) {
        let (tx, rx) = mpsc::channel::<MediaSample>(8);
        let (sender, _track, _fb) = sample_track(MediaKind::Audio, 64);
        let codec = EgressCodec {
            codec: CodecType::PCMU,
            payload_type: 0,
            clock_rate: 8000,
            dtmf_payload_type: Some(101),
            comfort_noise: true,
            comfort_noise_level_db: -20.0,
        };
        let spf = pcm_samples_per_frame(codec.codec, Duration::from_millis(20));
        let task = EgressTask {
            volume: None,
            volume_sink: Arc::new(parking_lot::Mutex::new(Default::default())),
            sender,
            codec,
            encoder: create_encoder(CodecType::PCMU),
            source: EgressSource::Inject {
                rx: parking_lot::Mutex::new(rx),
                timestamp_offset: None,
                behind_frames: 0,
            },
            resampler: None,
            ptime: Duration::from_millis(20),
            gate: None,
            next_rtp_timestamp: 0,
            sequence_number: 0,
            marker_pending: false,
            dtmf_event_timestamp: None,
            pcm_buf: vec![0i16; spf],
            noise_state: 0x9E37_79B9,
            noise_amplitude: 10f32.powf(-20.0 / 20.0) * i16::MAX as f32,
            noise_lp: 0.0,
            eof_tail_total: 0,
            eof_tail_remaining: 0,
            transcode_pending: Vec::new(),
            transcode_overflow_samples: 0,
            transcode_armed: false,
            ingress_volume: None,
            identity: None,
            last_pacing_warn: None,
            last_inject_shed_warn: None,
            last_media_underrun_warn: None,
            underrun_ticks: 0,
        };
        (task, tx)
    }

    fn injected_audio(rtp_timestamp: u32) -> MediaSample {
        MediaSample::Audio(AudioFrame {
            rtp_timestamp,
            clock_rate: 8000,
            data: Bytes::from_static(&[0x55u8; 160]),
            sequence_number: None,
            payload_type: Some(0),
            marker: false,
            header_extension: None,
            raw_packet: None,
            source_addr: None,
        })
    }

    /// R5 regression: the injected stream follows the producer's (mixer's)
    /// timestamps instead of the egress ticker, including forward jumps when
    /// the producer skips a frame.
    #[tokio::test]
    async fn inject_follows_producer_timeline() {
        let (mut task, tx) = inject_task();

        tx.try_send(injected_audio(5_000)).unwrap();
        let first = task.next_frame().await.unwrap();
        assert_eq!(first.rtp_timestamp, 0, "first frame anchors the timeline");

        tx.try_send(injected_audio(5_320)).unwrap();
        let second = task.next_frame().await.unwrap();
        assert_eq!(
            second.rtp_timestamp, 320,
            "a producer gap must advance the wire timestamp, not be ignored"
        );

        tx.try_send(injected_audio(5_480)).unwrap();
        let third = task.next_frame().await.unwrap();
        assert_eq!(third.rtp_timestamp, 480);
        assert_eq!(third.sequence_number, Some(2));
    }

    /// An underrun advances the timeline; a producer frame that is now behind
    /// it must play at the current position and never rewind the SSRC.
    #[tokio::test]
    async fn inject_never_rewinds_timeline_after_underrun() {
        let (mut task, tx) = inject_task();

        tx.try_send(injected_audio(7_000)).unwrap();
        assert_eq!(task.next_frame().await.unwrap().rtp_timestamp, 0);

        let silence = task.next_frame().await.unwrap();
        assert_eq!(silence.rtp_timestamp, 160, "underrun keeps the cadence");

        tx.try_send(injected_audio(7_160)).unwrap();
        let late = task.next_frame().await.unwrap();
        assert_eq!(
            late.rtp_timestamp, 320,
            "a late producer frame must not move the wire timeline backwards"
        );
    }

    /// After the producer's timeline is rebuilt (a new base far behind the
    /// leg's timeline), `INJECT_REANCHOR_FRAMES` behind-frames re-establish
    /// the offset once so later producer jumps are followed again — without
    /// ever moving the wire timeline backwards.
    #[tokio::test]
    async fn inject_reanchors_after_producer_timeline_restart() {
        let (mut task, tx) = inject_task();

        tx.try_send(injected_audio(1_000_000)).unwrap();
        let first = task.next_frame().await.unwrap();
        assert_eq!(first.rtp_timestamp, 0);

        // Producer restarts at a much lower base: every frame arrives behind,
        // and the wire keeps its own 20 ms cadence without rewinding.
        let mut last = first.rtp_timestamp;
        for i in 0..INJECT_REANCHOR_FRAMES {
            tx.try_send(injected_audio(100 + u32::from(i) * 160)).unwrap();
            let frame = task.next_frame().await.unwrap();
            assert_eq!(
                frame.rtp_timestamp,
                last.wrapping_add(160),
                "behind frames must play on the leg's own cadence"
            );
            last = frame.rtp_timestamp;
        }
        assert_eq!(last, 160 * INJECT_REANCHOR_FRAMES);

        // Offset was re-anchored at the last frame (mapped 7940 onto its
        // play position 8000). The producer's +320 jump is followed exactly.
        tx.try_send(injected_audio(100 + INJECT_REANCHOR_FRAMES * 160 + 160)).unwrap();
        let jumped = task.next_frame().await.unwrap();
        assert_eq!(
            jumped.rtp_timestamp,
            last.wrapping_add(320),
            "re-anchor must restore adoption of producer jumps"
        );
    }

    /// Partial app chunks must not be zero-padded into a frame (that click
    /// every chunk boundary). Channel holds until a full ptime is available;
    /// egress then sees underrun → digital silence, then one clean frame.
    #[tokio::test]
    async fn partial_app_chunk_does_not_emit_padded_speech_frame() {
        let (pcm_tx, pcm_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(8);
        let (sender, _track, _fb) = sample_track(MediaKind::Audio, 64);
        let codec = EgressCodec {
            codec: CodecType::PCMU,
            payload_type: 0,
            clock_rate: 8000,
            dtmf_payload_type: Some(101),
            comfort_noise: true,
            comfort_noise_level_db: -20.0,
        };
        let spf = pcm_samples_per_frame(codec.codec, Duration::from_millis(20));
        assert_eq!(spf, 160);
        let mut task = EgressTask {
            volume: None,
            volume_sink: Arc::new(parking_lot::Mutex::new(Default::default())),
            sender,
            codec,
            encoder: create_encoder(CodecType::PCMU),
            source: EgressSource::Media {
                audio: Box::new(crate::audio_source::ChannelAudioSource::new(pcm_rx, 8000)),
                loop_playback: false,
                on_end: None,
            },
            resampler: None,
            ptime: Duration::from_millis(20),
            gate: None,
            next_rtp_timestamp: 0,
            sequence_number: 0,
            marker_pending: false,
            dtmf_event_timestamp: None,
            pcm_buf: vec![0i16; spf],
            noise_state: 0x9E37_79B9,
            noise_amplitude: 10f32.powf(-20.0 / 20.0) * i16::MAX as f32,
            noise_lp: 0.0,
            eof_tail_total: 0,
            eof_tail_remaining: 0,
            transcode_pending: Vec::new(),
            transcode_overflow_samples: 0,
            transcode_armed: false,
            ingress_volume: None,
            identity: None,
            last_pacing_warn: None,
            last_inject_shed_warn: None,
            last_media_underrun_warn: None,
            underrun_ticks: 0,
        };

        let mut ref_enc = create_encoder(CodecType::PCMU);
        let digital_ref: Bytes = ref_enc.encode(&vec![0i16; spf]).into();

        // Half a ptime of loud samples — old code would pad with zeros and
        // emit a mixed frame (pop). New code holds and underruns instead.
        pcm_tx.try_send(vec![10_000i16; 80]).unwrap();
        let first = task.next_frame().await.expect("held → underrun silence");
        assert_eq!(
            first.data, digital_ref,
            "partial chunk must not produce a padded speech frame"
        );

        pcm_tx.try_send(vec![10_000i16; 80]).unwrap();
        let second = task.next_frame().await.expect("completed frame");
        assert_ne!(
            second.data, digital_ref,
            "once a full ptime is buffered, speech must go out"
        );
    }

    #[tokio::test]
    async fn switch_source_from_silence_to_media() {
        let (sender, _track, _fb) = sample_track(MediaKind::Audio, 64);
        let pipe = EgressPipeline::start_with_gate(
            sender,
            pcmu_codec(),
            EgressSource::Silence,
            Some(20),
            None,
            None,
        );
        // Switch to a looping media source mid-stream.
        pipe.set_source(EgressSource::Media {
            audio: Box::new(LoopingBeep { rate: 8000, pos: 0 }),
            loop_playback: true,
            on_end: None,
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        pipe.stop();
    }

    #[tokio::test]
    async fn playback_after_relay_marks_once_and_reuses_local_timeline() {
        let (sender, track, _fb) = sample_track(MediaKind::Audio, 64);
        let peer_pc = PeerConnection::new(rustrtc::RtcConfiguration::webrtc());
        let pipe = EgressPipeline::start_with_gate(
            sender,
            pcmu_codec(),
            EgressSource::RewriteRelay {
                peer_pc: peer_pc.clone(),
                options: RtpRewriteBridgeOptions::default(),
                rules: Vec::new(),
                video_payload_types: Vec::new(),
                on_arm_failed: None,
            },
            Some(20),
            None,
        None,
        );

        pipe.set_source(EgressSource::Media {
            audio: Box::new(LoopingBeep { rate: 8000, pos: 0 }),
            loop_playback: true,
            on_end: None,
        })
        .await
        .unwrap();

        let first = tokio::time::timeout(Duration::from_secs(1), track.recv())
            .await
            .expect("first playback frame timeout")
            .expect("first playback frame");
        let MediaSample::Audio(first) = first else {
            panic!("expected audio");
        };
        assert!(
            first.marker,
            "first local packet after relay must be marked"
        );

        let second = tokio::time::timeout(Duration::from_secs(1), track.recv())
            .await
            .expect("second playback frame timeout")
            .expect("second playback frame");
        let MediaSample::Audio(second) = second else {
            panic!("expected audio");
        };
        assert!(!second.marker, "marker is only for the source transition");

        pipe.set_source(EgressSource::RewriteRelay {
            peer_pc: peer_pc.clone(),
            options: RtpRewriteBridgeOptions::default(),
            rules: Vec::new(),
            video_payload_types: Vec::new(),
            on_arm_failed: None,
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        pipe.set_source(EgressSource::Media {
            audio: Box::new(LoopingBeep { rate: 8000, pos: 0 }),
            loop_playback: true,
            on_end: None,
        })
        .await
        .unwrap();
        let third = tokio::time::timeout(Duration::from_secs(1), track.recv())
            .await
            .expect("next playback frame timeout")
            .expect("next playback frame");
        let MediaSample::Audio(third) = third else {
            panic!("expected audio");
        };

        assert!(
            third.marker,
            "playback after relay must mark the SSRC switch"
        );
        assert_eq!(
            third.rtp_timestamp,
            second.rtp_timestamp.wrapping_add(160),
            "playback after relay must continue the monotonic timeline"
        );
        assert_eq!(
            third.sequence_number,
            second.sequence_number.map(|seq| seq.wrapping_add(1)),
            "local playback sequence must continue"
        );

        pipe.stop();
        peer_pc.close();
    }

    /// A Media source whose sample rate differs from the egress codec must be
    /// resampled to the codec's rate before encoding. Here a 24 kHz source
    /// feeds an opus (48 kHz) codec: each 20 ms opus frame must consume only
    /// 480 source samples (24k * 20ms), not 960 (48k * 20ms) — otherwise the
    /// audio plays at 2× tempo.
    #[tokio::test]
    async fn media_source_at_different_rate_is_resampled_to_codec_rate() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        struct CountingSource {
            rate: u32,
            consumed: Arc<AtomicUsize>,
        }
        impl AudioSource for CountingSource {
            fn read_samples(&mut self, buffer: &mut [i16]) -> usize {
                let n = buffer.len();
                self.consumed.fetch_add(n, AtomicOrdering::Relaxed);
                buffer.fill(2000);
                n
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
            fn reset(&mut self) -> Result<()> {
                Ok(())
            }
        }

        let codec = EgressCodec {
            codec: CodecType::Opus,
            payload_type: 111,
            clock_rate: 48000,
            dtmf_payload_type: Some(101),
            comfort_noise: false,
            comfort_noise_level_db: -35.0,
        };
        let (sender, track, _fb) = sample_track(MediaKind::Audio, 64);
        let pipe =
            EgressPipeline::start_with_gate(sender, codec, EgressSource::Silence, Some(20), None, None);

        let consumed = Arc::new(AtomicUsize::new(0));
        pipe.set_source(EgressSource::Media {
            audio: Box::new(CountingSource {
                rate: 24000,
                consumed: consumed.clone(),
            }),
            loop_playback: true,
            on_end: None,
        })
        .await
        .unwrap();

        // Drain until the media source is definitely being read (consumed > 0),
        // then observe how many source samples 8 more frames consume.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while consumed.load(AtomicOrdering::Relaxed) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "media source never consumed"
            );
            let _ = tokio::time::timeout(Duration::from_millis(500), track.recv()).await;
        }
        let before = consumed.load(AtomicOrdering::Relaxed);
        for _ in 0..8 {
            let _ = tokio::time::timeout(Duration::from_millis(500), track.recv()).await;
        }
        let after = consumed.load(AtomicOrdering::Relaxed);
        let consumed_in_8 = after - before;

        // 8 frames × 480 = 3840 for correct 24k→48k resampling; 8 × 960 = 7680
        // if the source is (wrongly) read at the codec's 48 kHz rate.
        assert!(
            consumed_in_8 >= 3072 && consumed_in_8 <= 4800,
            "expected ~3840 source samples consumed over 8 opus frames (24k→48k resample), got {consumed_in_8}"
        );

        pipe.stop();
    }

    #[tokio::test]
    async fn next_frame_silence_encodes_nonempty() {
        let (_sender, _track, _fb) = sample_track(MediaKind::Audio, 64);
        // Build a task directly to inspect frame contents.
        let codec = pcmu_codec();
        let spf = pcm_samples_per_frame(codec.codec, Duration::from_millis(20));
        let mut task = EgressTask {
            volume: None,
            volume_sink: Arc::new(parking_lot::Mutex::new(Default::default())),
            sender: _sender,
            codec,
            encoder: create_encoder(CodecType::PCMU),
            source: EgressSource::Silence,
            resampler: None,
            ptime: Duration::from_millis(20),
            gate: None,
            next_rtp_timestamp: 0,
            sequence_number: 0,
            marker_pending: false,
            dtmf_event_timestamp: None,
            pcm_buf: vec![0i16; spf],
            noise_state: 0x9E37_79B9,
            noise_amplitude: 0.0,
            noise_lp: 0.0,
            eof_tail_total: 0,
            eof_tail_remaining: 0,
            transcode_pending: Vec::new(),
            transcode_overflow_samples: 0,
            transcode_armed: false,
            ingress_volume: None,
            identity: None,
            last_pacing_warn: None,
            last_inject_shed_warn: None,
            last_media_underrun_warn: None,
            underrun_ticks: 0,
        };
        let f = task.next_frame().await.expect("silence yields a frame");
        assert_eq!(f.clock_rate, 8000);
        assert_eq!(f.payload_type, Some(0));
        assert!(
            !f.data.is_empty(),
            "PCMU silence must encode to non-empty bytes"
        );
        assert_eq!(task.sequence_number, 1);
    }

    #[tokio::test]
    async fn starting_transcode_discards_ivr_backlog_and_forwards_live_audio() {
        let (peer_sender, peer_track, _) = sample_track(MediaKind::Audio, 64);
        let (sender, output_track, _) = sample_track(MediaKind::Audio, 64);
        let mut opus_encoder = create_egress_encoder(CodecType::Opus);
        let old_audio = opus_encoder.encode(&vec![0i16; 960]);
        for i in 0..64 {
            peer_sender.try_send(MediaSample::Audio(AudioFrame {
                data: Bytes::from(old_audio.clone()),
                payload_type: Some(111),
                rtp_timestamp: i * 960,
                clock_rate: 48_000,
                ..Default::default()
            })).unwrap();
        }
        let pipeline = EgressPipeline::start_with_gate(
            sender, pcmu_codec(), EgressSource::Silence, Some(20),
            Some(Arc::new(AtomicBool::new(true))),
        None,
        );
        pipeline.set_source(EgressSource::TranscodePeer {
            peer: peer_track,
            decoder: audio_codec::create_decoder(CodecType::Opus),
            source_audio_payload_type: 111,
            src_sample_rate: 48_000,
            primed: false,
        }).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(100), output_track.recv()).await.is_err(),
            "pre-connection audio must not be replayed to the newly connected peer");

        // Two fresh frames: the armed pre-buffer emits after two full frames
        // of decoded PCM are on hand (the first may surface as a priming
        // silence frame).
        for i in 0..2u32 {
            let pcm: Vec<i16> = (0..960).map(|j| {
                (((j as f32 + 960.0 * i as f32) * 440.0 * std::f32::consts::TAU / 48_000.0)
                    .sin() * 8000.0) as i16
            }).collect();
            peer_sender.try_send(MediaSample::Audio(AudioFrame {
                data: Bytes::from(opus_encoder.encode(&pcm)),
                payload_type: Some(111),
                rtp_timestamp: (64 + i) * 960,
                clock_rate: 48_000,
                ..Default::default()
            })).unwrap();
        }
        // New speech must be forwarded without the queued 1.28-second backlog
        // delay: within the timeout one of the first frames carries real
        // audio (not priming silence).
        let mut saw_speech = false;
        for _ in 0..3 {
            let MediaSample::Audio(frame) = tokio::time::timeout(Duration::from_millis(500), output_track.recv())
                .await.expect("new speech must be forwarded without the queued 1.28-second delay").unwrap()
            else { panic!("expected audio"); };
            assert_eq!(frame.payload_type, Some(0));
            let pcm = audio_codec::create_decoder(CodecType::PCMU).decode(&frame.data);
            if pcm.iter().any(|s| s.unsigned_abs() > 100) {
                saw_speech = true;
                break;
            }
        }
        assert!(saw_speech, "fresh speech must survive transcoding");
        pipeline.cancel.cancel();
    }

    #[tokio::test]
    async fn transcode_peer_returns_audio_or_dtmf_with_one_sequence_owner() {
        let (peer_sender, peer_track, _peer_fb) = sample_track(MediaKind::Audio, 8);
        let (sender, output_track, _output_fb) = sample_track(MediaKind::Audio, 8);

        let dtmf = |duration: u16, end: bool| AudioFrame {
            rtp_timestamp: 77_000,
            clock_rate: 48_000,
            data: Bytes::from(vec![
                5,
                if end { 0x80 | 7 } else { 7 },
                duration.to_be_bytes()[0],
                duration.to_be_bytes()[1],
            ]),
            sequence_number: None,
            payload_type: Some(101),
            marker: !end,
            header_extension: None,
            source_addr: None,
            raw_packet: None,
        };
        peer_sender
            .try_send(MediaSample::Audio(dtmf(960, false)))
            .unwrap();
        peer_sender
            .try_send(MediaSample::Audio(dtmf(4800, true)))
            .unwrap();

        let mut opus_encoder = create_encoder(CodecType::Opus);
        let opus = opus_encoder.encode(&vec![0i16; 960]);
        peer_sender
            .try_send(MediaSample::Audio(AudioFrame {
                rtp_timestamp: 78_000,
                clock_rate: 48_000,
                data: Bytes::from(opus),
                sequence_number: None,
                payload_type: Some(111),
                marker: false,
                header_extension: None,
                source_addr: None,
                raw_packet: None,
            }))
            .unwrap();

        let codec = pcmu_codec();
        let spf = pcm_samples_per_frame(codec.codec, Duration::from_millis(20));
        let mut task = EgressTask {
            volume: None,
            volume_sink: Arc::new(parking_lot::Mutex::new(Default::default())),
            sender,
            codec,
            encoder: create_encoder(CodecType::PCMU),
            source: EgressSource::TranscodePeer {
                peer: peer_track,
                decoder: audio_codec::create_decoder(CodecType::Opus),
                source_audio_payload_type: 111,
                src_sample_rate: 48_000,
                primed: true,
            },
            resampler: Some(BoxedResampler::new(48_000, 8000).expect("valid sample rates")),
            ptime: Duration::from_millis(20),
            gate: None,
            next_rtp_timestamp: 0,
            sequence_number: 0,
            marker_pending: false,
            dtmf_event_timestamp: None,
            pcm_buf: vec![0i16; spf],
            noise_state: 0x9E37_79B9,
            noise_amplitude: 0.0,
            noise_lp: 0.0,
            eof_tail_total: 0,
            eof_tail_remaining: 0,
            transcode_pending: Vec::new(),
            transcode_overflow_samples: 0,
            transcode_armed: false,
            ingress_volume: None,
            identity: None,
            last_pacing_warn: None,
            last_inject_shed_warn: None,
            last_media_underrun_warn: None,
            underrun_ticks: 0,
        };

        let first = task.next_frame().await.expect("first DTMF frame");
        assert_eq!(task.next_rtp_timestamp, first.rtp_timestamp);
        let second = task.next_frame().await.expect("second DTMF frame");
        assert_eq!(
            task.next_rtp_timestamp,
            second.rtp_timestamp.wrapping_add(800)
        );
        let audio = task.next_frame().await.expect("transcoded audio frame");

        assert_eq!(first.payload_type, Some(101));
        assert_eq!(first.sequence_number, Some(0));
        assert_eq!(u16::from_be_bytes([first.data[2], first.data[3]]), 160);
        assert_eq!(second.payload_type, Some(101));
        assert_eq!(second.sequence_number, Some(1));
        assert_eq!(second.rtp_timestamp, first.rtp_timestamp);
        assert_eq!(u16::from_be_bytes([second.data[2], second.data[3]]), 800);
        assert_eq!(audio.payload_type, Some(0));
        assert_eq!(audio.sequence_number, Some(2));
        assert_eq!(audio.rtp_timestamp, second.rtp_timestamp.wrapping_add(800));
        assert_eq!(task.sequence_number, 3);
        assert!(
            tokio::time::timeout(Duration::from_millis(1), output_track.recv())
                .await
                .is_err(),
            "next_frame must return packets without sending them directly"
        );
    }

    #[tokio::test]
    async fn next_frame_media_falls_back_to_silence_on_eof_without_loop() {
        let (sender, _track, _fb) = sample_track(MediaKind::Audio, 64);
        let codec = pcmu_codec();
        let spf = pcm_samples_per_frame(codec.codec, Duration::from_millis(20));

        struct Empty;
        impl AudioSource for Empty {
            fn read_samples(&mut self, _b: &mut [i16]) -> usize {
                0
            }
            fn sample_rate(&self) -> u32 {
                8000
            }
            fn channels(&self) -> u16 {
                1
            }
            fn has_data(&self) -> bool {
                false
            }
            fn reset(&mut self) -> Result<()> {
                Ok(())
            }
        }

        let mut task = EgressTask {
            volume: None,
            volume_sink: Arc::new(parking_lot::Mutex::new(Default::default())),
            sender,
            codec,
            encoder: create_encoder(CodecType::PCMU),
            source: EgressSource::Media {
                audio: Box::new(Empty),
                loop_playback: false,
                on_end: None,
            },
            resampler: None,
            ptime: Duration::from_millis(20),
            gate: None,
            next_rtp_timestamp: 0,
            sequence_number: 0,
            marker_pending: false,
            dtmf_event_timestamp: None,
            pcm_buf: vec![0i16; spf],
            noise_state: 0x9E37_79B9,
            noise_amplitude: 0.0,
            noise_lp: 0.0,
            eof_tail_total: 0,
            eof_tail_remaining: 0,
            transcode_pending: Vec::new(),
            transcode_overflow_samples: 0,
            transcode_armed: false,
            ingress_volume: None,
            identity: None,
            last_pacing_warn: None,
            last_inject_shed_warn: None,
            last_media_underrun_warn: None,
            underrun_ticks: 0,
        };
        // has_data() false + no loop → source becomes Silence, still yields a frame.
        let f = task
            .next_frame()
            .await
            .expect("EOF media yields silence frame");
        assert!(matches!(task.source, EgressSource::Silence));
        assert!(!f.data.is_empty());
    }

    #[test]
    fn pcm_samples_per_frame_is_correct() {
        // PCMU @ 8kHz, 20ms → 160 samples
        assert_eq!(
            pcm_samples_per_frame(CodecType::PCMU, Duration::from_millis(20)),
            160
        );
        // Opus @ 48kHz, 20ms → 960 samples
        assert_eq!(
            pcm_samples_per_frame(CodecType::Opus, Duration::from_millis(20)),
            960
        );
    }

    /// The catch-up after a stall is wall-clock anchored but bounded: at most
    /// [`MAX_CATCHUP_FRAMES`] frames go out back to back, then the remaining
    /// backlog is dropped by re-anchoring `next_deadline` to `now + ptime`.
    #[test]
    fn pacing_catchup_is_bounded_after_a_stall() {
        use tokio::time::{Duration, Instant};

        let ptime = Duration::from_millis(20);
        let t0 = Instant::now();
        let mut deadline = t0;
        let mut catchup = 0u32;

        // On-time cadence: no catch-up, no drops, deadline stays wall-anchored.
        for i in 0..5u32 {
            let now = t0 + ptime * i;
            assert_eq!(
                advance_pacing(&mut deadline, now, ptime, &mut catchup),
                None
            );
            assert_eq!(catchup, 0);
        }
        assert_eq!(deadline, t0 + ptime * 5);

        // A 300 ms stall (15 frames of backlog): only MAX_CATCHUP_FRAMES
        // back-to-back frames plus the current one are emitted; the rest is
        // dropped and the deadline re-anchors one ptime after `now`.
        let now = t0 + Duration::from_millis(300);
        let mut dropped = Duration::ZERO;
        for _ in 0..=MAX_CATCHUP_FRAMES {
            if let Some(d) = advance_pacing(&mut deadline, now, ptime, &mut catchup) {
                dropped = d;
            }
        }
        assert!(
            dropped >= ptime,
            "a 300 ms stall must drop the excess backlog, dropped {dropped:?}"
        );
        assert_eq!(deadline, now + ptime, "schedule re-anchors to now + ptime");
        assert_eq!(catchup, 0, "cap resets the catch-up counter");

        // The re-anchored schedule resumes the normal cadence: the next frame
        // is on time, not an immediate catch-up tick.
        assert_eq!(
            advance_pacing(&mut deadline, now + ptime, ptime, &mut catchup),
            None
        );
        assert_eq!(catchup, 0);
    }

    /// `media_source_for_codec` must wrap a 24 kHz source in a resampler that
    /// produces 48 kHz PCM: a 960-sample read (20 ms @48k) consumes exactly 480
    /// source samples and the output, once decoded from opus, is 960 @48k.
    #[test]
    fn media_source_for_codec_resamples_upsample_24k_to_48k() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        struct FixedRateSource {
            rate: u32,
            consumed: Arc<AtomicUsize>,
        }
        impl AudioSource for FixedRateSource {
            fn read_samples(&mut self, buffer: &mut [i16]) -> usize {
                let n = buffer.len();
                self.consumed.fetch_add(n, AtomicOrdering::Relaxed);
                buffer.fill(2000);
                n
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
            fn reset(&mut self) -> Result<()> {
                Ok(())
            }
        }

        let consumed = Arc::new(AtomicUsize::new(0));
        let mut wrapped = media_source_for_codec(
            Box::new(FixedRateSource {
                rate: 24000,
                consumed: consumed.clone(),
            }),
            CodecType::Opus,
        );
        assert_eq!(
            wrapped.sample_rate(),
            48000,
            "resampled source reports codec rate"
        );

        let mut buf = vec![0i16; 960];
        let read = wrapped.read_samples(&mut buf);
        assert_eq!(read, 960, "one 20ms frame must yield 960 PCM samples");
        assert_eq!(
            consumed.load(AtomicOrdering::Relaxed),
            480,
            "24000→48000: 960 output samples must consume 480 source samples"
        );
    }

    /// `media_source_for_codec` is a passthrough when the source rate already
    /// matches the codec rate (no resampler, no extra buffering).
    #[test]
    fn media_source_for_codec_passthrough_when_rates_match() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        struct FixedRateSource {
            rate: u32,
            consumed: Arc<AtomicUsize>,
        }
        impl AudioSource for FixedRateSource {
            fn read_samples(&mut self, buffer: &mut [i16]) -> usize {
                let n = buffer.len();
                self.consumed.fetch_add(n, AtomicOrdering::Relaxed);
                buffer.fill(2000);
                n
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
            fn reset(&mut self) -> Result<()> {
                Ok(())
            }
        }

        let consumed = Arc::new(AtomicUsize::new(0));
        let mut source = media_source_for_codec(
            Box::new(FixedRateSource {
                rate: 8000,
                consumed: consumed.clone(),
            }),
            CodecType::PCMU,
        );
        assert_eq!(source.sample_rate(), 8000);

        let mut buf = vec![0i16; 160];
        let read = source.read_samples(&mut buf);
        assert_eq!(read, 160);
        assert_eq!(
            consumed.load(AtomicOrdering::Relaxed),
            160,
            "matching rates → direct read, no intermediate buffer"
        );
    }

    /// A Media source with a finite tail of data before EOF.
    struct FiniteSource {
        frames_left: u32,
    }
    impl AudioSource for FiniteSource {
        fn read_samples(&mut self, buffer: &mut [i16]) -> usize {
            if self.frames_left == 0 {
                return 0;
            }
            self.frames_left -= 1;
            buffer.fill(2_000);
            buffer.len()
        }
        fn sample_rate(&self) -> u32 {
            8000
        }
        fn channels(&self) -> u16 {
            1
        }
        fn has_data(&self) -> bool {
            self.frames_left > 0
        }
        fn reset(&mut self) -> Result<()> {
            Ok(())
        }
    }

    /// Regression for the clipped-final-syllable bug: natural EOF must not
    /// fire `on_end(false)` immediately. The pipeline streams silence for
    /// `eof_tail_total` ticks first, so the frames already handed to the
    /// sender can drain through the queue / network / remote jitter buffer
    /// before the app sees the completion event (apps may hang up on it).
    #[tokio::test]
    async fn natural_eof_fires_on_end_after_grace_tail() {
        let (end_tx, mut end_rx) = tokio::sync::mpsc::unbounded_channel();
        let (sender, _track, _fb) = sample_track(MediaKind::Audio, 64);
        let codec = pcmu_codec();
        let spf = pcm_samples_per_frame(codec.codec, Duration::from_millis(20));
        let tail = 3;
        let mut task = EgressTask {
            volume: None,
            volume_sink: Arc::new(parking_lot::Mutex::new(Default::default())),
            sender,
            codec,
            encoder: create_encoder(CodecType::PCMU),
            source: EgressSource::Media {
                audio: Box::new(FiniteSource { frames_left: 1 }),
                loop_playback: false,
                on_end: Some(Arc::new(move |interrupted| {
                    end_tx.send(interrupted).unwrap();
                })),
            },
            resampler: None,
            ptime: Duration::from_millis(20),
            gate: None,
            next_rtp_timestamp: 0,
            sequence_number: 0,
            marker_pending: false,
            dtmf_event_timestamp: None,
            pcm_buf: vec![0i16; spf],
            noise_state: 0x9E37_79B9,
            noise_amplitude: 10f32.powf(-35.0 / 20.0) * i16::MAX as f32,
            noise_lp: 0.0,
            eof_tail_total: tail,
            eof_tail_remaining: 0,
            transcode_pending: Vec::new(),
            transcode_overflow_samples: 0,
            transcode_armed: false,
            ingress_volume: None,
            identity: None,
            last_pacing_warn: None,
            last_inject_shed_warn: None,
            last_media_underrun_warn: None,
            underrun_ticks: 0,
        };

        let speech_ref: Bytes = create_encoder(CodecType::PCMU)
            .encode(&vec![2_000i16; spf])
            .into();
        let silence_ref: Bytes = create_encoder(CodecType::PCMU)
            .encode(&vec![0i16; spf])
            .into();

        // Tick 1: the only real frame.
        let f = task.next_frame().await.expect("speech frame");
        assert_eq!(f.data, speech_ref, "first tick must carry the source audio");

        // Ticks 2..tail: the grace tail streams silence, completion not yet
        // fired.
        for _ in 0..tail - 1 {
            let f = task.next_frame().await.expect("tail frame");
            assert_eq!(f.data, silence_ref, "tail ticks must emit silence");
            assert!(
                matches!(task.source, EgressSource::Media { .. }),
                "tail must keep the Media source alive"
            );
            assert!(
                end_rx.try_recv().is_err(),
                "on_end must not fire before the tail expires"
            );
        }

        // Tail expiry: on_end(false) fires exactly once and Media drains to
        // Silence.
        let f = task.next_frame().await.expect("tail expiry frame");
        assert!(matches!(task.source, EgressSource::Silence));
        assert_eq!(f.data, silence_ref);
        assert_eq!(
            end_rx.try_recv().ok(),
            Some(false),
            "on_end must fire with interrupted=false at tail expiry"
        );
        assert!(end_rx.try_recv().is_err(), "on_end must not fire twice");
    }

    /// Switching sources during the grace tail reports the playback as
    /// interrupted immediately (barge-in / stop_play must not wait out the
    /// tail).
    #[tokio::test]
    async fn source_switch_during_tail_fires_interrupted() {
        let (end_tx, mut end_rx) = tokio::sync::mpsc::unbounded_channel();
        let (sender, track, _fb) = sample_track(MediaKind::Audio, 64);
        let codec = pcmu_codec();
        let pipe =
            EgressPipeline::start_with_gate(sender, codec, EgressSource::Silence, Some(20), None, None);

        pipe.set_source(EgressSource::Media {
            audio: Box::new(FiniteSource { frames_left: 1 }),
            loop_playback: false,
            on_end: Some(Arc::new(move |interrupted| {
                end_tx.send(interrupted).unwrap();
            })),
        })
        .await
        .unwrap();

        // Drain the real frame plus one tail frame (default tail ≫ 1 tick),
        // then switch away mid-tail.
        let _ = tokio::time::timeout(Duration::from_millis(500), track.recv())
            .await
            .expect("speech frame")
            .expect("sample");
        let _ = tokio::time::timeout(Duration::from_millis(500), track.recv())
            .await
            .expect("first tail frame")
            .expect("sample");

        pipe.set_source(EgressSource::Silence).await.unwrap();
        let interrupted = tokio::time::timeout(Duration::from_millis(500), end_rx.recv())
            .await
            .expect("on_end fired promptly on switch")
            .expect("callback sent");
        assert!(
            interrupted,
            "switch during tail must report interrupted=true, not natural EOF"
        );
        assert!(end_rx.try_recv().is_err(), "on_end must not fire twice");

        pipe.stop();
    }
}

/// Regression tests for the TranscodePeer drain fix: peers whose ptime is
/// shorter than this leg's ptime (e.g. 10 ms opus into a 20 ms ptime leg)
/// must not lose frames to the receiver ring's drop-oldest overflow between
/// pacing ticks.
#[cfg(test)]
mod transcode_drain_tests {
    use super::*;
    use audio_codec::{create_decoder, create_encoder};
    use rustrtc::media::MediaKind;
    use rustrtc::media::track::sample_track;

    fn pcma_codec() -> EgressCodec {
        EgressCodec {
            codec: CodecType::PCMA,
            payload_type: 8,
            clock_rate: 8000,
            dtmf_payload_type: Some(101),
            comfort_noise: false,
            comfort_noise_level_db: -35.0,
        }
    }

    /// Build an `EgressTask` with a `TranscodePeer` source (PCMU peer →
    /// `codec` output) without spawning the pacing loop, so tests can drive
    /// `next_frame()` deterministically.
    fn make_transcode_task(
        sender: SampleStreamSource,
        peer: Arc<dyn MediaStreamTrack>,
        codec: EgressCodec,
    ) -> EgressTask {
        EgressTask {
            volume: None,
            volume_sink: Arc::new(parking_lot::Mutex::new(Default::default())),
            sender,
            codec,
            encoder: create_egress_encoder(codec.codec),
            source: EgressSource::TranscodePeer {
                peer,
                decoder: create_decoder(CodecType::PCMU),
                source_audio_payload_type: 0,
                src_sample_rate: 8000,
                primed: false,
            },
            resampler: None,
            ptime: Duration::from_millis(20),
            gate: None,
            next_rtp_timestamp: 1000,
            sequence_number: 0,
            marker_pending: false,
            dtmf_event_timestamp: None,
            pcm_buf: vec![0i16; pcm_samples_per_frame(codec.codec, Duration::from_millis(20))],
            noise_state: 0x9E37_79B9,
            noise_amplitude: 0.0,
            noise_lp: 0.0,
            eof_tail_total: 0,
            eof_tail_remaining: 0,
            transcode_pending: Vec::new(),
            transcode_overflow_samples: 0,
            transcode_armed: false,
            ingress_volume: None,
            identity: None,
            last_pacing_warn: None,
            last_inject_shed_warn: None,
            last_media_underrun_warn: None,
            underrun_ticks: 0,
        }
    }

    /// A PCMU RTP audio frame: `ms` milliseconds of μ-law silence
    /// (8 samples per ms at 8 kHz, one byte per sample).
    fn pcmu_frame(ms: u32, ts: u32, seq: u16) -> MediaSample {
        MediaSample::Audio(AudioFrame {
            rtp_timestamp: ts,
            clock_rate: 8000,
            data: Bytes::from(vec![0xFFu8; ms as usize * 8]),
            sequence_number: Some(seq),
            payload_type: Some(0),
            marker: false,
            header_extension: None,
            source_addr: None,
            raw_packet: None,
        })
    }

    #[tokio::test(start_paused = true)]
    async fn transcode_pacing_publishes_ingress_volume_when_input_stops() {
        use tracing::instrument::WithSubscriber;

        let logs = crate::volume_stats::tests::Logs::default();
        let captured = logs.0.clone();
        let (out_sender, _out_track, _fb) = sample_track(MediaKind::Audio, 64);
        let (in_sender, in_track, _ifb) = sample_track(MediaKind::Audio, 16);
        in_sender.try_send(pcmu_frame(20, 0, 1)).unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let mut task = make_transcode_task(out_sender, in_track, pcma_codec());
        task.ingress_volume = Some(crate::volume_stats::VolumeSampler::ingress(
            crate::quality_stats::QualityStatsConfig {
                sample_interval_ms: 500,
                log_interval_ms: 2000,
                ..Default::default()
            },
            ("paused-call".into(), "peer".into()),
        ));
        let cancel = CancellationToken::new();
        let pacing = tokio::spawn(
            task.run(cmd_rx, Duration::from_millis(20), cancel.clone())
                .with_subscriber(logs),
        );

        tokio::time::sleep(Duration::from_millis(1990)).await;
        assert!(captured.lock().is_empty(), "do not emit before the reporting boundary");
        tokio::time::sleep(Duration::from_millis(60)).await;
        {
            let values = captured.lock();
            assert_eq!(values.len(), 1, "publish with the route still active and no new PCM");
            assert_eq!(values[0]["sample_count"], 160, "do not count generated silence");
        }
        drop(in_sender);
        drop(cmd_tx);
        cancel.cancel();
        pacing.await.unwrap();
        assert_eq!(captured.lock().len(), 1, "do not duplicate the published window");
    }

    /// THE regression: a 10 ms-ptime peer feeding a 20 ms ptime leg must come
    /// out lossless. Before the drain, one frame per tick was consumed and
    /// every other frame was dropped by the receiver ring (recording duration
    /// ≈ half the call duration).
    #[tokio::test]
    async fn drain_consumes_short_peer_frames_without_loss() {
        let (out_sender, _out_track, _fb) = sample_track(MediaKind::Audio, 64);
        let (in_sender, in_track, _ifb) = sample_track(MediaKind::Audio, 512);
        for i in 0..200u16 {
            in_sender
                .try_send(MediaSample::Audio(AudioFrame {
                    rtp_timestamp: i as u32 * 80,
                    clock_rate: 8000,
                    data: Bytes::from(vec![0xFFu8; 80]),
                    sequence_number: Some(i),
                    payload_type: Some(0),
                    marker: false,
                    header_extension: None,
                    source_addr: None,
                    raw_packet: None,
                }))
                .expect("ring holds all frames");
        }
        assert_eq!(in_sender.drop_count(), 0, "input ring sized to fit");

        let mut task = make_transcode_task(out_sender, in_track, pcma_codec());
        for i in 0..100 {
            let frame = task
                .next_frame()
                .await
                .unwrap_or_else(|| panic!("frame {i} missing — input was pre-buffered"));
            assert_eq!(frame.data.len(), 160, "each output is one full 20 ms PCMA frame");
        }
        // 200 × 10 ms in → 100 × 20 ms out: zero loss, nothing pending,
        // nothing dropped by either the ring or the accumulator cap.
        assert_eq!(task.transcode_pending.len(), 0);
        assert_eq!(task.transcode_overflow_samples, 0);
        assert_eq!(
            in_sender.drop_count(),
            0,
            "steady drain must keep the receiver ring empty (drop-oldest never fires)"
        );
    }

    /// Unchanged behaviour guard: a peer whose ptime equals the leg's ptime
    /// maps one frame to one frame, exactly like the pre-drain code path.
    #[tokio::test]
    async fn same_ptime_peer_maps_one_to_one() {
        let (out_sender, _out_track, _fb) = sample_track(MediaKind::Audio, 64);
        let (in_sender, in_track, _ifb) = sample_track(MediaKind::Audio, 256);
        for i in 0..100u16 {
            in_sender
                .try_send(pcmu_frame(20, i as u32 * 160, i))
                .expect("ring holds all frames");
        }
        let mut task = make_transcode_task(out_sender, in_track, pcma_codec());
        let mut prev_seq: i64 = -1;
        for i in 0..100 {
            let frame = task.next_frame().await.expect("frame expected");
            assert_eq!(frame.data.len(), 160);
            let seq = frame.sequence_number.expect("seq stamped") as i64;
            assert_eq!(seq, prev_seq + 1, "sequence stays gapless");
            prev_seq = seq;
            let _ = i;
        }
        assert_eq!(task.transcode_pending.len(), 0);
        assert_eq!(task.transcode_overflow_samples, 0);
        assert_eq!(in_sender.drop_count(), 0);
    }

    /// Peer ptime longer than the leg's ptime (30 ms → 20 ms): the remainder
    /// must carry across ticks and, once the queue runs dry, the timeout tick
    /// flushes accumulated full frames instead of emitting silence — total
    /// output duration must equal total input duration.
    #[tokio::test(start_paused = true)]
    async fn long_ptime_peer_carries_remainder_without_loss() {
        let (out_sender, _out_track, _fb) = sample_track(MediaKind::Audio, 64);
        let (in_sender, in_track, _ifb) = sample_track(MediaKind::Audio, 64);
        let mut task = make_transcode_task(out_sender, in_track, pcma_codec());
        // Feed frames one at a time (paced like a real 30 ms peer): the first
        // tick primes (the armed pre-buffer holds one frame); from the second
        // on, each tick merges the carried remainder with the new frame and
        // emits exactly one 20 ms output.
        let mut audio_frames = 0usize;
        for i in 0..6u16 {
            in_sender.try_send(pcmu_frame(30, i as u32 * 240, i)).unwrap();
            let frame = task.next_frame().await.expect("frame while peer alive");
            assert_eq!(frame.data.len(), 160);
            if i > 0 {
                audio_frames += 1;
            }
        }
        // Queues drained: 640 samples (640 ms worth minus the two-frame
        // arming stock) still carried — timeout ticks must flush it instead
        // of emitting silence (paused time fires instantly).
        for _ in 0..6 {
            if task.transcode_pending.len() < 160 {
                break;
            }
            let frame = task.next_frame().await.expect("carry flush tick");
            assert_eq!(frame.data.len(), 160);
            audio_frames += 1;
        }
        // 6 × 30 ms = 180 ms = 1440 samples = exactly 9 × 20 ms frames — the
        // priming silence plus 9 audio frames carry every input sample out
        // with no loss and no repetition.
        assert_eq!(audio_frames, 9, "every input sample emitted exactly once");
        assert_eq!(task.transcode_pending.len(), 0, "all PCM flushed");
        assert_eq!(task.transcode_overflow_samples, 0, "carry never hits the cap");
        assert_eq!(in_sender.drop_count(), 0);
    }

    /// Sustained overload (peer produces 1.5× the leg's output rate) must be
    /// bounded: the accumulator drops oldest beyond its cap and counts the
    /// dropped samples instead of growing without limit.
    #[tokio::test]
    async fn accumulator_cap_bounds_sustained_overload() {
        let (out_sender, _out_track, _fb) = sample_track(MediaKind::Audio, 64);
        let (in_sender, in_track, _ifb) = sample_track(MediaKind::Audio, 128);
        for i in 0..64u16 {
            in_sender
                .try_send(pcmu_frame(30, i as u32 * 240, i))
                .expect("ring holds all frames");
        }
        let mut task = make_transcode_task(out_sender, in_track, pcma_codec());
        for _ in 0..64 {
            let _ = task.next_frame().await;
        }
        assert!(
            task.transcode_overflow_samples > 0,
            "1.5× overload must eventually hit the cap"
        );
        assert!(
            task.transcode_pending.len()
                <= 160 * TRANSCODE_PENDING_MAX_FRAMES,
            "accumulator must stay within the cap"
        );
    }

    /// A telephone-event frame encountered mid-drain is emitted on the very
    /// tick that popped it (pre-drain semantics), and audio continues after.
    #[tokio::test]
    async fn dtmf_frame_mid_drain_emits_and_recovers() {
        let (out_sender, _out_track, _fb) = sample_track(MediaKind::Audio, 64);
        let (in_sender, in_track, _ifb) = sample_track(MediaKind::Audio, 64);
        // a1, a2 (10 ms audio), then an RFC 2833 event, then a3 (20 ms) + a4 (10 ms).
        for (idx, sample) in [
            pcmu_frame(10, 0, 0),
            pcmu_frame(10, 80, 1),
            MediaSample::Audio(AudioFrame {
                rtp_timestamp: 160,
                clock_rate: 8000,
                // event=5, flags=volume 10 (no end bit), duration=160
                data: Bytes::from_static(&[0x05, 0x0A, 0x00, 0xA0]),
                sequence_number: Some(2),
                payload_type: Some(101),
                marker: false,
                header_extension: None,
                source_addr: None,
                raw_packet: None,
            }),
            pcmu_frame(20, 240, 3),
            pcmu_frame(10, 400, 4),
        ]
        .into_iter()
        .enumerate()
        {
            in_sender
                .try_send(sample)
                .unwrap_or_else(|e| panic!("push {idx}: {e}"));
        }
        let mut task = make_transcode_task(out_sender, in_track, pcma_codec());

        // Tick 1 pops a1 + a2 via drain, hits the DTMF frame, emits it —
        // immediately, ahead of the armed pre-buffer (payload priority).
        let first = task.next_frame().await.expect("dtmf tick");
        assert_eq!(first.payload_type, Some(101), "DTMF frame emitted on its tick");

        // Tick 2 drains a3: 240 carried samples sit below the two-frame
        // arming threshold, so the tick emits priming silence while the
        // carried audio holds.
        let second = task.next_frame().await.expect("audio tick after dtmf");
        assert_eq!(second.payload_type, Some(8));
        assert_eq!(second.data.len(), 160);
        assert_eq!(task.transcode_pending.len(), 240);

        // Fresh audio arms the pre-buffer: a1+a2 emit as one full frame, a3
        // carries forward, a4 fills behind — no loss, no overflow.
        in_sender.try_send(pcmu_frame(20, 400, 4)).unwrap();
        let third = task.next_frame().await.expect("armed audio tick");
        assert_eq!(third.payload_type, Some(8));
        assert_eq!(third.data.len(), 160);
        let fourth = task.next_frame().await.expect("carry tick");
        assert_eq!(fourth.payload_type, Some(8));
        assert_eq!(fourth.data.len(), 160);

        // a4's 80-sample tail stays carried for future audio
        // (no loss, no overflow).
        assert_eq!(task.transcode_pending.len(), 80);
        assert_eq!(task.transcode_overflow_samples, 0);
        assert_eq!(in_sender.drop_count(), 0);
    }

    /// Pre-priming behaviour is unchanged: no input → skip tick (None); first
    /// frame → Some; empty afterwards → silence (never None). The jitter
    /// absorber (2026-11-13) holds the priming frame in its two-frame
    /// pre-buffer instead of emitting it, so the carried PCM stays pending
    /// until armed — the paced stream still never gaps.
    #[tokio::test(start_paused = true)]
    async fn primed_gate_semantics_unchanged() {
        let (out_sender, _out_track, _fb) = sample_track(MediaKind::Audio, 64);
        let (in_sender, in_track, _ifb) = sample_track(MediaKind::Audio, 64);
        let mut task = make_transcode_task(out_sender, in_track, pcma_codec());

        assert!(
            task.next_frame().await.is_none(),
            "timeout before first audio must skip the tick"
        );

        in_sender.try_send(pcmu_frame(20, 0, 0)).unwrap();
        let first = task.next_frame().await.expect("first audio primes");
        assert_eq!(first.payload_type, Some(8));
        assert!(matches!(
            task.source,
            EgressSource::TranscodePeer { primed: true, .. }
        ));
        // First frame primes the stream and stays in the 2-frame prebuffer.
        assert_eq!(task.transcode_pending.len(), 160);

        // Second frame arms the prebuffer and emits the first real frame.
        in_sender.try_send(pcmu_frame(20, 160, 1)).unwrap();
        let second = task.next_frame().await.expect("second audio arms");
        assert_eq!(second.payload_type, Some(8));
        assert_eq!(task.transcode_pending.len(), 160);

        // Next tick flushes the remaining buffered frame; the following empty
        // tick emits silence (never None — the paced stream must not gap).
        let third = task.next_frame().await.expect("flush buffered frame");
        assert_eq!(third.payload_type, Some(8));
        assert_eq!(task.transcode_pending.len(), 0);

        // After priming an empty tick emits silence (never None — the paced
        // stream must not gap) and the pre-buffer stays drained.
        let silence = task.next_frame().await.expect("post-primed silence");
        assert_eq!(silence.payload_type, Some(8));
        assert_eq!(task.transcode_pending.len(), 0);
    }

    /// Partial peer frames must remain ordered and appear once after jitter prebuffering.
    #[tokio::test(start_paused = true)]
    async fn padded_partial_frame_is_not_repeated() {
        let (out_sender, _out_track, _fb) = sample_track(MediaKind::Audio, 64);
        let (in_sender, in_track, _ifb) = sample_track(MediaKind::Audio, 64);
        let mut task = make_transcode_task(out_sender, in_track, pcma_codec());
        let mut pcma_dec = create_decoder(CodecType::PCMA);
        let mut pcmu_enc = create_encoder(CodecType::PCMU);

        // Distinct constant amplitudes: a lone 10 ms frame first (the partial
        // the pre-fix bug repeated), then full 20 ms frames.
        let amps = [6_000i16, -6_000, 3_000, -3_000];
        let mut expected = Vec::new();
        let mut emitted_pcm = Vec::new();
        // Collect a decoded frame's audible span (trimming the CN/zero edges)
        // — frames straddling audio and a silence emit contribute only their
        // audio core.
        let mut append_audible = |dst: &mut Vec<i16>, decoded: &[i16]| {
            let Some(first) = decoded.iter().position(|s| s.abs() > 400) else {
                return;
            };
            let last = decoded
                .iter()
                .rposition(|s| s.abs() > 400)
                .unwrap_or(first);
            dst.extend_from_slice(&decoded[first..=last]);
        };

        for (i, amp) in amps.into_iter().enumerate() {
            let samples = if i == 0 { 80 } else { 160 };
            let data = pcmu_enc.encode(&vec![amp; samples]);
            in_sender
                .try_send(MediaSample::Audio(AudioFrame {
                    rtp_timestamp: i as u32 * samples as u32,
                    clock_rate: 8000,
                    data: data.into(),
                    sequence_number: Some(i as u16),
                    payload_type: Some(0),
                    marker: false,
                    header_extension: None,
                    source_addr: None,
                    raw_packet: None,
                }))
                .unwrap();
            expected.extend_from_slice(&vec![amp; samples]);

            let frame = task.next_frame().await.expect("paced frame");
            assert_eq!(frame.data.len(), 160, "one full 20 ms PCMA frame");
            let decoded = pcma_dec.decode(&frame.data);
            assert_eq!(decoded.len(), 160);
            // Priming/hold ticks emit (near-)silence while the armed
            // pre-buffer stocks; audio ticks emit the accumulated PCM.
            // Collect the audible frames for the ordering invariant below.
            append_audible(&mut emitted_pcm, &decoded);
        }
        // Flush the carry so the tail samples surface: the armed stream only
        // emits on fresh input once it drains, so push one silence frame to
        // carry the final remainder out.
        in_sender
            .try_send(MediaSample::Audio(AudioFrame {
                rtp_timestamp: 80 + 3 * 160,
                clock_rate: 8000,
                data: pcmu_enc.encode(&vec![0i16; 160]).into(),
                sequence_number: Some(4),
                payload_type: Some(0),
                marker: false,
                header_extension: None,
                source_addr: None,
                raw_packet: None,
            }))
            .unwrap();
        for _ in 0..4 {
            if task.transcode_pending.len() < 160 {
                break;
            }
            let frame = task.next_frame().await.expect("carry flush tick");
            let decoded = pcma_dec.decode(&frame.data);
            append_audible(&mut emitted_pcm, &decoded);
        }

        // Every input sample is emitted EXACTLY ONCE, in order: the
        // concatenation of the audible output equals the concatenation of the
        // input — no padding-then-repeat (the pre-fix bug), no jitter-buffer
        // duplication or loss.
        assert_eq!(
            emitted_pcm.len(),
            expected.len(),
            "no sample dropped or duplicated: emitted {} vs expected {}",
            emitted_pcm.len(),
            expected.len()
        );
        for (j, (s, amp)) in emitted_pcm.iter().zip(expected.iter()).enumerate() {
            assert_eq!(
                s.signum(),
                amp.signum(),
                "sample {j}: {s} does not match expected {amp} (repetition or reorder)"
            );
            assert!(
                ((*s as i32) - *amp as i32).abs() < amp.unsigned_abs() as i32 / 2 + 64,
                "sample {j}: {s} not close to {amp}"
            );
        }
        assert_eq!(task.transcode_overflow_samples, 0);
        assert_eq!(in_sender.drop_count(), 0);
    }
}
