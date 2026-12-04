use crate::negotiate::NegotiatedLegProfile;
use crate::wav_writer::CodecWavWriter;
use anyhow::Result;
use audio_codec::{CodecType, Decoder, Encoder, create_decoder, create_encoder};
use bytes::Bytes;
use rustrtc::media::MediaSample;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};
use tracing::debug;

// Keep ordinary packet-arrival jitter contiguous, but do not let a slow
// sender's sample clock accumulate seconds of stereo misalignment.
const CAPTURE_DRIFT_TOLERANCE_MS: u32 = 100;

// Maximum sequence gap/reorder window (~5 s at 20 ms ptime) still treated as
// part of the active RTP stream.
const RTP_SEQ_REORDER_WINDOW: u16 = 256;
// Maximum RTP timestamp step (in seconds) accepted on the active RTP anchor.
const RTP_MAX_TS_STEP_SECS: u32 = 2;
// Maximum mismatch (in milliseconds) allowed between a packet's RTP timestamp
// step and its wall-clock capture step before re-anchoring onto wall-clock.
// Absorbs ordinary arrival jitter, slow sender clocks, and startup bursts while
// catching sub-2s RTP jumps and frozen-RTP-clock pauses.
const RTP_WALLCLOCK_STEP_TOLERANCE_MS: u32 = 250;

/// Stereo channel assignment policy for two-party recordings.
///
/// The recorder taps the caller leg, so "caller" is leg A (ingress of the
/// tapped leg) and "callee" is leg B (egress toward the tapped peer).
/// Resolution into the effective swap happens at recording-install time in
/// the session (see `SipSession::resolve_stereo_assignment`); the recorder
/// itself only consumes the final `stereo_swap` bool.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum StereoChannelMode {
    /// Caller → left, callee → right (historical default).
    #[default]
    CallerLeft,
    /// Callee → left, caller → right (legacy `stereo_swap = true`).
    CalleeLeft,
    /// External party → left, internal party → right. Falls back to
    /// caller-left when the sides cannot be distinguished (both internal or
    /// both external).
    ExternalLeft,
    /// External party → right, internal party → left. The mirror of
    /// [`Self::ExternalLeft`]. Falls back to caller-right when the sides
    /// cannot be distinguished (both internal or both external).
    ExternalRight,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct RecorderOption {
    #[serde(default)]
    pub recorder_file: String,
    /// Explicit output rate in Hz selects resampled signed 16-bit PCM WAV.
    /// Unset preserves the codec-based WAV format and rate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub samplerate: Option<u32>,
    /// File flush interval in milliseconds; unset uses 500 ms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ptime: Option<u32>,
    /// Channel assignment policy (`caller_left` / `callee_left` /
    /// `external_left` / `external_right`). Takes precedence over the legacy
    /// `stereo_swap`.
    #[serde(alias = "stereo_mode", skip_serializing_if = "Option::is_none")]
    pub stereo_mode: Option<StereoChannelMode>,
    /// Legacy direct channel swap. Deprecated in favour of `stereo_mode`:
    /// honoured only when no layer configures a stereo mode. `true` ≡
    /// `stereo_mode = "callee_left"`.
    #[serde(alias = "stereo_swap", skip_serializing_if = "Option::is_none")]
    pub stereo_swap: Option<bool>,
}

impl RecorderOption {
    pub fn new(recorder_file: String) -> Self {
        Self {
            recorder_file,
            ..Default::default()
        }
    }
}

impl Default for RecorderOption {
    fn default() -> Self {
        Self {
            recorder_file: "".to_string(),
            samplerate: None,
            ptime: None,
            stereo_mode: None,
            stereo_swap: None,
        }
    }
}

/// Which side of the 2-party bridge a leg occupies. Alias of
/// [`crate::media_bridge::LegSide`] so the recorder shares the same A/B type
/// as the rest of the media pipeline.
pub use crate::media_bridge::LegSide as Leg;

#[derive(Debug, Clone, Copy)]
struct DtmfEventState {
    digit_code: u8,
    rtp_timestamp: u32,
    absolute_timestamp: u32,
    duration_samples: u32,
}

struct CaptureClock {
    origin_micros: u64,
    offset_samples: u32,
    latest_samples: u32,
}

#[derive(Debug, Clone, Copy)]
struct RtpTiming {
    ssrc: Option<u32>,
    seq: Option<u16>,
    timestamp: u32,
    clock_rate: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PacketPlacement {
    /// Correct forward continuation on the active RTP stream: write at its
    /// RTP-timestamp-derived sample position.
    Timestamp(u32),
    /// In-window late/reordered/duplicate packet (`dseq <= 0`, `dts <= 0`):
    /// fill its historical sample slot if still un-flushed and free.
    Reordered(Option<u32>),
    /// Discontinuous packet (first packet, SSRC/clock change, sequence jump,
    /// backward reset, >2s step, RTP-vs-wallclock step mismatch, or anchor
    /// fallen behind committed output): re-anchor onto wall-clock `capture_ts`.
    ReanchorWallclock,
}

#[derive(Debug, Clone, Copy)]
struct ReanchorRun {
    floor_pos: u32,
    run_start_pos: u32,
    compacting: bool,
}

#[derive(Debug, Clone, Copy)]
struct RtpAnchor {
    ssrc: Option<u32>,
    clock_rate: u32,
    last_seq: Option<u16>,
    /// Exact scaling reference `(anchor_rtp_ts, anchor_pos)` so resampled
    /// clocks (e.g. 48 kHz -> 8 kHz) do not accumulate integer division drift.
    anchor_rtp_ts: u32,
    anchor_pos: i64,
    /// Sample position of the latest forward packet accepted on this anchor.
    last_pos: u32,
    /// Wall-clock sample timestamp of the latest forward packet accepted on
    /// this anchor (`None` when synthetic callers pass `received_at_micros == 0`).
    last_capture_ts: Option<u32>,
    /// Mid-stream wall-clock re-anchor tracking so post-stall catch-up bursts
    /// backfill un-flushed silence (and cap forward lead at `capture_ts`)
    /// rather than ratcheting the leg ahead of wall-clock.
    reanchor_run: Option<ReanchorRun>,
}

impl RtpAnchor {
    fn new(
        timing: RtpTiming,
        pos: u32,
        capture_ts: Option<u32>,
        reanchor_run: Option<ReanchorRun>,
    ) -> Self {
        Self {
            ssrc: timing.ssrc,
            clock_rate: timing.clock_rate,
            last_seq: timing.seq,
            anchor_rtp_ts: timing.timestamp,
            anchor_pos: i64::from(pos),
            last_pos: pos,
            last_capture_ts: capture_ts,
            reanchor_run,
        }
    }

    /// Classify an incoming packet against the active RTP timeline (`sample_rate` Hz).
    ///
    /// A packet stays on the RTP-timestamp timeline only when its SSRC and clock
    /// rate match, its sequence stays within [`RTP_SEQ_REORDER_WINDOW`], its RTP
    /// step stays within `0 < dts <= 2 s`, its RTP step agrees with wall-clock
    /// arrival within [`RTP_WALLCLOCK_STEP_TOLERANCE_MS`], and the resulting
    /// sample offset has not fallen behind already-committed output. Anything
    /// else returns [`PacketPlacement::ReanchorWallclock`].
    fn classify(
        &mut self,
        timing: RtpTiming,
        capture_ts: Option<u32>,
        sample_rate: u32,
        leg_end_ts: u32,
        next_flush_ts: u32,
    ) -> PacketPlacement {
        if self.clock_rate != timing.clock_rate || self.ssrc != timing.ssrc {
            return PacketPlacement::ReanchorWallclock;
        }
        let dseq = self
            .last_seq
            .zip(timing.seq)
            .map(|(last, seq)| seq.wrapping_sub(last) as i16);
        if dseq.is_some_and(|d| d.unsigned_abs() > RTP_SEQ_REORDER_WINDOW) {
            return PacketPlacement::ReanchorWallclock;
        }

        let delta_in = i64::from(timing.timestamp.wrapping_sub(self.anchor_rtp_ts) as i32);
        let (delta_out, exact) = if timing.clock_rate == sample_rate {
            (delta_in, true)
        } else {
            let num = delta_in * i64::from(sample_rate);
            (
                num / i64::from(timing.clock_rate),
                num % i64::from(timing.clock_rate) == 0,
            )
        };
        let raw_pos = self.anchor_pos + delta_out;
        let dts = raw_pos - i64::from(self.last_pos);
        let max_step = i64::from(sample_rate.saturating_mul(RTP_MAX_TS_STEP_SECS));
        if dts.abs() > max_step {
            return PacketPlacement::ReanchorWallclock;
        }

        if dseq.is_some_and(|d| d <= 0) && dts <= 0 {
            return PacketPlacement::Reordered(u32::try_from(raw_pos).ok());
        }

        if dseq.is_some_and(|d| d <= 0) || dts <= 0 {
            return PacketPlacement::ReanchorWallclock;
        }
        let Ok(out_pos) = u32::try_from(raw_pos) else {
            return PacketPlacement::ReanchorWallclock;
        };

        let step_tol =
            i64::from(sample_rate) * i64::from(RTP_WALLCLOCK_STEP_TOLERANCE_MS) / 1000;
        if let Some((prev_cap, cur_cap)) = self.last_capture_ts.zip(capture_ts) {
            let d_wall = i64::from(cur_cap) - i64::from(prev_cap);
            if (dts - d_wall).abs() > step_tol {
                return PacketPlacement::ReanchorWallclock;
            }
        }

        if out_pos < next_flush_ts || i64::from(leg_end_ts) - i64::from(out_pos) > step_tol {
            return PacketPlacement::ReanchorWallclock;
        }

        if let Some(seq) = timing.seq {
            self.last_seq = Some(seq);
        }
        self.last_pos = out_pos;
        if capture_ts.is_some() {
            self.last_capture_ts = capture_ts;
        }
        if exact {
            self.anchor_rtp_ts = timing.timestamp;
            self.anchor_pos = i64::from(out_pos);
        }
        PacketPlacement::Timestamp(out_pos)
    }
}

pub(crate) struct Recorder {
    pub path: String,
    pub codec: CodecType,
    written_bytes: u32,
    sample_rate: u32,
    channels: u16,
    dtmf_gen: DtmfGenerator,
    encoder: Option<Box<dyn Encoder>>,

    // Dynamic decoders and resamplers per leg and payload type
    decoders: HashMap<(Leg, u8), Box<dyn Decoder>>,
    resamplers: HashMap<(Leg, u8), audio_codec::BoxedResampler>,

    // Buffers store encoded data indexed by absolute recording position (in samples)
    buffer_a: BTreeMap<u32, Bytes>,
    buffer_b: BTreeMap<u32, Bytes>,

    last_flush: Instant,

    profile: NegotiatedLegProfile,
    dtmf_state_a: Option<DtmfEventState>,
    dtmf_state_b: Option<DtmfEventState>,
    leg_a_started: bool,
    leg_b_started: bool,
    capture_clock: Option<CaptureClock>,

    /// Per-leg RTP timeline anchor. Intra-leg continuity is derived from RTP
    /// timestamp deltas while the stream stays continuous (same SSRC, clock
    /// rate, sequence window, and <= 2 s timestamp step), so a sender pacing
    /// slightly slower than real time still lands packets contiguously. Any
    /// stream discontinuity (first packet, SSRC/clock switch, seq/ts jump)
    /// re-anchors onto the wall-clock capture position.
    rtp_anchor_a: Option<RtpAnchor>,
    rtp_anchor_b: Option<RtpAnchor>,

    next_flush_ts: u32, // The next timestamp to be flushed
    ptime: Duration,

    written_samples: u64,
    writer: CodecWavWriter,

    /// When true, swap stereo channels: callee→left, caller→right.
    /// Default (false): caller→left, callee→right.
    pub stereo_swap: bool,

    /// When true and `channels == 1`, write only leg A (the caller's ingress)
    /// into the mono output instead of mixing both legs. Used by single-party
    /// recordings (e.g. voicemail) where the egress leg is silence, avoiding
    /// the amplitude loss that mixing with silence would cause.
    pub mono_caller_only: bool,
}

impl Recorder {
    /// Create a stereo (2-channel) recorder.
    #[cfg(test)]
    pub async fn new(path: &str, codec: CodecType) -> Result<Self> {
        Self::new_with_channels(&RecorderOption::new(path.to_string()), codec, 2, false).await
    }

    /// Create a recorder with an explicit channel count.
    ///
    /// `channels == 2` interleaves both legs as stereo. `channels == 1` mixes
    /// both legs to mono, unless `mono_caller_only` is set — then only leg A
    /// (caller ingress) is written at full amplitude (used by voicemail where
    /// the egress leg is silence).
    pub async fn new_with_channels(
        option: &RecorderOption,
        codec: CodecType,
        channels: u16,
        mono_caller_only: bool,
    ) -> Result<Self> {
        let path = &option.recorder_file;
        if let Some(rate) = option.samplerate {
            anyhow::ensure!(
                (8000..=192000).contains(&rate),
                "recording sample rate must be between 8000 and 192000 Hz"
            );
        }
        if let Some(ptime) = option.ptime {
            anyhow::ensure!(ptime > 0, "recording ptime must be greater than zero");
        }
        let src_codec = codec;
        let codec = match codec {
            CodecType::Opus => CodecType::PCMU,
            CodecType::G722 => CodecType::PCMU,
            CodecType::G729 => CodecType::PCMU,
            _ => codec,
        };

        let sample_rate = option.samplerate.unwrap_or_else(|| codec.samplerate());
        let encoder = option.samplerate.is_none().then(|| create_encoder(codec));
        debug!(
            "Creating recorder: path={}, src_codec={:?} codec={:?}",
            path, src_codec, codec
        );
        let writer = CodecWavWriter::create(
            path,
            sample_rate,
            channels,
            option.samplerate.is_none().then_some(codec),
        ).await?;

        Ok(Self {
            path: path.to_string(),
            codec,
            written_bytes: 0,
            sample_rate,
            channels,
            dtmf_gen: DtmfGenerator::new(sample_rate),
            encoder,
            decoders: HashMap::new(),
            resamplers: HashMap::new(),
            buffer_a: BTreeMap::new(),
            buffer_b: BTreeMap::new(),
            last_flush: Instant::now(),
            profile: NegotiatedLegProfile::default(),
            rtp_anchor_a: None,
            rtp_anchor_b: None,
            dtmf_state_a: None,
            dtmf_state_b: None,
            next_flush_ts: 0,
            written_samples: 0,
            writer,
            // Flush cadence: batches ~0.5 s of audio (~8 KB stereo PCMU) per
            // write syscall. Larger intervals reduce blocking-pool dispatches
            // and syscalls at high concurrency; buffered audio is bounded by
            // the 2 s slow-leg safety valve in flush_impl.
            ptime: Duration::from_millis(option.ptime.unwrap_or(500) as u64),
            stereo_swap: option.stereo_swap.unwrap_or(false),
            mono_caller_only,
            leg_a_started: false,
            leg_b_started: false,
            capture_clock: None,
        })
    }

    pub fn set_profile(&mut self, profile: NegotiatedLegProfile) {
        self.profile = profile;
    }

    pub(crate) fn resume_capture_clock(&mut self) {
        // The next capture starts at the recorded end, excluding the pause
        // from both channels while preserving their existing relative positions.
        self.capture_clock = None;
        // A pause is a timeline discontinuity: dropped packets leave a hole
        // in each leg's RTP timeline, so re-anchor both legs at their next
        // packet instead of stretching that hole into the resumed audio.
        self.rtp_anchor_a = None;
        self.rtp_anchor_b = None;
        self.dtmf_state_a = None;
        self.dtmf_state_b = None;
    }

    pub(crate) async fn write_sample_with_profile(
        &mut self,
        leg: Leg,
        sample: &MediaSample,
        dtmf_pt: Option<u8>,
        dtmf_clock_rate: Option<u32>,
        codec_hint: Option<CodecType>,
        profile: Option<&NegotiatedLegProfile>,
        received_at_micros: u64,
    ) -> Result<()> {
        let frame = match sample {
            MediaSample::Audio(frame) => frame,
            _ => return Ok(()),
        };
        // Zero is the legacy direct-injection sentinel: no capture clock is
        // available. File recording uses the timestamps captured before queuing.
        let capture_ts = if received_at_micros == 0 {
            None
        } else {
            let end = self.leg_end_ts(Leg::A).max(self.leg_end_ts(Leg::B));
            let clock = self.capture_clock.get_or_insert(CaptureClock {
                origin_micros: received_at_micros,
                offset_samples: end,
                latest_samples: end,
            });
            let timestamp = clock.offset_samples.saturating_add(
                (received_at_micros.saturating_sub(clock.origin_micros) as u128 * self.sample_rate as u128
                    / 1_000_000).min(u32::MAX as u128) as u32,
            );
            clock.latest_samples = clock.latest_samples.max(timestamp);
            Some(timestamp)
        };

        let (
            profile_audio_pt,
            profile_audio_codec,
            profile_audio_clock_rate,
            profile_dtmf_pt,
            profile_dtmf_clock_rate,
            profile_dtmf_pts,
        ) = {
            let profile = profile.unwrap_or(&self.profile);
            (
                profile.audio.as_ref().map(|codec| codec.payload_type),
                profile.audio.as_ref().map(|codec| codec.codec),
                profile.audio.as_ref().map(|codec| codec.clock_rate),
                profile.dtmf.as_ref().map(|codec| codec.payload_type),
                profile.dtmf.as_ref().map(|codec| codec.clock_rate),
                profile.dtmf_pts(),
            )
        };
        // RFC 3389 narrowband Comfort Noise (static PT 13): leave silent on the
        // WAV timeline without feeding it to the DTMF heuristic or audio decoder.
        if frame.payload_type == Some(crate::dtx::COMFORT_NOISE_PT)
            && profile_audio_pt != Some(crate::dtx::COMFORT_NOISE_PT)
        {
            if let Some(resampler) = profile_audio_codec
                .and_then(|c| self.resamplers.get_mut(&(leg, c.payload_type())))
            {
                resampler.reset();
            }
            if self.last_flush.elapsed() >= self.ptime {
                self.flush().await?;
            }
            return Ok(());
        }

        let dtmf_pt = dtmf_pt.or(profile_dtmf_pt);
        let dtmf_clock_rate = dtmf_clock_rate.or(profile_dtmf_clock_rate);
        if let Some(pt) = frame.payload_type
            && (dtmf_pt == Some(pt) || profile_dtmf_pts.contains(&pt))
        {
            let clock = if dtmf_pt == Some(pt) {
                dtmf_clock_rate.unwrap_or(self.sample_rate)
            } else if frame.clock_rate > 0 {
                frame.clock_rate
            } else {
                dtmf_clock_rate.unwrap_or(self.sample_rate)
            };
            return self
                .write_dtmf_payload_at(leg, &frame.data, frame.rtp_timestamp, clock, capture_ts)
                .await;
        }

        // DTMF fallback: when a secondary telephone-event PT wasn't recorded in
        // the profile, detect RFC 4733 by payload shape — NEVER on the
        // negotiated audio PT (e.g. a 4-byte Opus frame) or PT 13 CN.
        let is_audio_pt = frame
            .payload_type
            .is_some_and(|pt| profile_audio_pt == Some(pt));
        if (dtmf_pt.is_some() || !profile_dtmf_pts.is_empty())
            && !is_audio_pt
            && frame.data.len() == 4
        {
            let code = frame.data[0];
            if crate::telephone_event::dtmf_code_to_char(code).is_some() {
                return self
                    .write_dtmf_payload_at(
                        leg,
                        &frame.data,
                        frame.rtp_timestamp,
                        frame.clock_rate.max(8000),
                        capture_ts,
                    )
                    .await;
            }
        }

        let mut codec_hint = codec_hint.or(match (frame.payload_type, profile_audio_pt) {
            (Some(pt), Some(audio_pt)) if pt == audio_pt => profile_audio_codec,
            _ => None,
        });

        // Extract payload (prefer raw RTP payload when available).
        let (mut encoded, _frame_clock_rate) = match sample {
            MediaSample::Audio(frame) => match frame.raw_packet.as_ref() {
                Some(packet) => (
                    Bytes::copy_from_slice(&packet.payload),
                    frame.clock_rate.max(1),
                ),
                None => (frame.data.clone(), frame.clock_rate.max(1)),
            },
            _ => return Ok(()),
        };

        // Handle RFC 2198 RED: JsSIP/Chrome WebRTC clients send Opus wrapped
        // in RED (PT 63).  Parse the RED header blocks to extract the primary
        // (newest) payload and decode it as the profile's audio codec.
        //
        // RED format:
        //   Block header (not-last): [F=1 | PT(7)] [ts_off_hi(8)] [ts_off_lo(6)|len_hi(2)] [len_lo(8)]
        //   Block header (last):     [F=0 | PT(7)]
        //   Then payloads in order (oldest first, primary last).
        if codec_hint.is_none() && encoded.len() > 1 {
            let first_pt = encoded[0] & 0x7F;
            if Some(first_pt) == profile_audio_pt {
                // Walk the header chain to find total header size and
                // the cumulative length of all redundant (non-primary) payloads.
                let hdr_end;
                let mut redundant_len = 0usize; // total bytes of non-primary payloads
                let mut pos = 0usize;
                let mut ok = true;
                loop {
                    if pos >= encoded.len() {
                        ok = false;
                        break;
                    }
                    let hdr = encoded[pos];
                    let f_bit = hdr & 0x80 != 0;
                    let _pt = hdr & 0x7F;
                    pos += 1;
                    if f_bit {
                        // Not-last block: 3 more header bytes (ts offset + length)
                        if pos + 2 >= encoded.len() {
                            ok = false;
                            break;
                        }
                        let blen =
                            ((encoded[pos + 1] as usize & 0x03) << 8) | encoded[pos + 2] as usize;
                        redundant_len += blen;
                        pos += 3;
                    } else {
                        // Last header block found — primary payload follows
                        break;
                    }
                }
                hdr_end = pos;
                if ok && hdr_end + redundant_len < encoded.len() {
                    // Primary payload = everything after headers + redundant payloads
                    let primary_start = hdr_end + redundant_len;
                    encoded = encoded.slice(primary_start..);
                    codec_hint = profile_audio_codec;
                }
            }
        }

        let decoder_type = match codec_hint {
            Some(codec) => codec,
            None => match CodecType::try_from(frame.payload_type.unwrap_or(0)) {
                Ok(c) => c,
                Err(_) => return Ok(()), // Unknown PT — skip silently
            },
        };

        if decoder_type != self.codec || self.encoder.is_none() {
            let decoder = self
                .decoders
                .entry((leg, decoder_type.payload_type()))
                .or_insert_with(|| create_decoder(decoder_type));
            encoded = match crate::dtx::decode_audio_packet(
                decoder_type,
                decoder.as_mut(),
                &encoded,
            ) {
                crate::dtx::DecodedAudio::Speech { pcm, enter_dtx } => {
                    let resampler = self
                        .resamplers
                        .entry((leg, decoder_type.payload_type()))
                        .or_insert_with(|| {
                            audio_codec::BoxedResampler::new(
                                decoder.sample_rate() as usize,
                                self.sample_rate as usize,
                            )
                            .expect("valid sample rates")
                        });
                    let pcm = resampler.resample(&pcm);
                    if enter_dtx {
                        resampler.reset();
                    }
                    if let Some(enc) = self.encoder.as_mut() {
                        enc.encode(&pcm)
                    } else {
                        audio_codec::samples_to_bytes(&pcm)
                    }
                    .into()
                }
                crate::dtx::DecodedAudio::Silence => {
                    if let Some(resampler) = self
                        .resamplers
                        .get_mut(&(leg, decoder_type.payload_type()))
                    {
                        resampler.reset();
                    }
                    // Empty block advances the leg's RTP timeline through DTX
                    // silence without writing CNG/PLC audio bytes.
                    Bytes::new()
                }
                crate::dtx::DecodedAudio::Ignore => Bytes::new(),
            };
        }

        let rtp_clock_rate = profile_audio_clock_rate
            .filter(|rate| *rate > 0 && profile_audio_codec == Some(decoder_type))
            .or_else(|| (frame.clock_rate > 0).then_some(frame.clock_rate))
            .unwrap_or_else(|| {
                // G.722 decodes at 16 kHz but uses an 8 kHz RTP clock.
                if decoder_type == CodecType::G722 {
                    8000
                } else {
                    decoder_type.samplerate()
                }
            });
        let timing = RtpTiming {
            ssrc: frame.raw_packet.as_ref().map(|packet| packet.header.ssrc),
            seq: frame
                .sequence_number
                .or_else(|| frame.raw_packet.as_ref().map(|packet| packet.header.sequence_number)),
            timestamp: frame.rtp_timestamp,
            clock_rate: rtp_clock_rate,
        };
        self.place_rtp_audio(leg, timing, capture_ts, encoded);
        if self.last_flush.elapsed() >= self.ptime {
            self.flush().await?;
        }
        Ok(())
    }

    fn leg_end_ts(&self, leg: Leg) -> u32 {
        self.leg_max_ts(leg).max(self.next_flush_ts)
    }

    /// End-of-buffer sample position of non-DTMF audio on `leg`.
    ///
    /// While a synthesized RFC 4733 DTMF tone sits at the tail of `leg`'s
    /// buffer (`leg_max_ts <= dtmf_end`), simultaneous audio RTP packets must
    /// still resolve against the underlying audio cursor rather than being
    /// pushed past `dtmf_end` (which would bypass [`Self::insert_audio_block`]'s
    /// DTMF-overlap trimmer and permanently shift the leg late).
    fn leg_audio_end_ts(&self, leg: Leg) -> u32 {
        let max_ts = self.leg_max_ts(leg);
        if let Some(state) = self.active_dtmf_state(leg) {
            let dtmf_start = state.absolute_timestamp;
            let dtmf_end = dtmf_start.saturating_add(state.duration_samples);
            if max_ts <= dtmf_end {
                let pre_dtmf_end = self
                    .leg_buffer(leg)
                    .range(..dtmf_start)
                    .next_back()
                    .map(|(k, v)| k + self.block_span_samples(v))
                    .unwrap_or(0);
                return pre_dtmf_end.max(self.next_flush_ts);
            }
        }
        max_ts.max(self.next_flush_ts)
    }

    fn recording_position(&self, leg: Leg, capture_ts: Option<u32>) -> u32 {
        let end = self.leg_end_ts(leg);
        let Some(capture_ts) = capture_ts else {
            return end;
        };
        let started = match leg {
            Leg::A => self.leg_a_started,
            Leg::B => self.leg_b_started,
        };
        let tolerance = self.sample_rate * CAPTURE_DRIFT_TOLERANCE_MS / 1000;
        let target = if started {
            // Correct only the excess drift: a 1 ms clock deficit adds 1 ms,
            // rather than periodically inserting the whole jitter allowance.
            capture_ts.saturating_sub(tolerance)
        } else {
            capture_ts
        };
        end.max(target)
    }

    fn buffer_range_is_free(&self, leg: Leg, start_ts: u32, len_samples: u32) -> bool {
        let end_ts = start_ts.saturating_add(len_samples);
        let buf = self.leg_buffer(leg);
        if let Some((&prev_ts, prev_data)) = buf.range(..=start_ts).next_back()
            && (prev_ts == start_ts
                || prev_ts.saturating_add(self.block_span_samples(prev_data)) > start_ts)
        {
            return false;
        }
        if let Some((&next_ts, _)) = buf.range(start_ts..).next()
            && next_ts < end_ts
        {
            return false;
        }
        true
    }

    fn wallclock_position(&self, leg: Leg, capture_ts: Option<u32>) -> u32 {
        let end = self.leg_audio_end_ts(leg);
        capture_ts.map_or(end, |ts| end.max(ts))
    }

    /// Pull a mid-stream wall-clock-reanchored burst back into any un-flushed
    /// pre-reanchor silence gap (and drop already-flushed prefix frames if a
    /// long (>2 s) stall exceeded the flush buffer) whenever a catch-up burst
    /// tries to push `pos` past `capture_ts`.
    fn compact_reanchor_burst(&mut self, leg: Leg, pos: u32, cur_cap: u32) -> u32 {
        let step_tol = self.sample_rate * RTP_WALLCLOCK_STEP_TOLERANCE_MS / 1000;
        let (samples_per_block, _) = self.block_info();
        let next_flush_ts = self.next_flush_ts;

        let Some(anchor) = self.rtp_anchor_mut(leg).as_mut() else {
            return pos;
        };
        let Some(mut run) = anchor.reanchor_run else {
            return pos;
        };
        if pos <= cur_cap {
            run.compacting = false;
            anchor.reanchor_run = Some(run);
            return pos;
        }
        let excess = pos - cur_cap;
        if !run.compacting && excess <= step_tol {
            return pos;
        }
        run.compacting = true;
        let floor = run.floor_pos.max(next_flush_ts);
        let max_shift = pos.saturating_sub(floor);
        let shift_wanted = (excess.min(max_shift) / samples_per_block) * samples_per_block;
        if shift_wanted == 0 {
            anchor.reanchor_run = Some(run);
            return pos;
        }

        let avail = run.run_start_pos.saturating_sub(floor);
        let pullback = shift_wanted.min(avail);
        let drop_front = shift_wanted - pullback;

        let keys: Vec<u32> = self
            .leg_buffer(leg)
            .range(run.run_start_pos..)
            .map(|(k, _)| *k)
            .collect();
        let mut moved = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(data) = self.leg_buffer_mut(leg).remove(&key) {
                moved.push((key - pullback, data));
            }
        }
        let cutoff = floor.saturating_add(drop_front);
        for (ts, data) in moved {
            if drop_front == 0 {
                self.leg_buffer_mut(leg).insert(ts, data);
                continue;
            }
            let block_end = ts.saturating_add(self.block_span_samples(&data));
            if block_end <= cutoff {
                continue;
            }
            if ts < cutoff {
                if let Some((trimmed, suffix)) = self.trim_front(&data, cutoff - ts) {
                    let new_ts = ts.saturating_add(trimmed).saturating_sub(drop_front);
                    self.leg_buffer_mut(leg).insert(new_ts, suffix);
                }
            } else {
                self.leg_buffer_mut(leg).insert(ts - drop_front, data);
            }
        }

        run.run_start_pos = run.run_start_pos.saturating_sub(pullback).max(floor);
        if let Some(anchor) = self.rtp_anchor_mut(leg).as_mut() {
            anchor.anchor_pos -= i64::from(shift_wanted);
            anchor.last_pos = anchor.last_pos.saturating_sub(shift_wanted);
            anchor.reanchor_run = Some(run);
        }
        pos.saturating_sub(shift_wanted)
    }

    /// Write an audio block at its RTP-timestamp-derived sample position when
    /// `timing` is a valid continuation of `leg`'s active stream, or re-anchor
    /// onto the wall-clock capture position otherwise.
    fn place_rtp_audio(
        &mut self,
        leg: Leg,
        timing: RtpTiming,
        capture_ts: Option<u32>,
        encoded: Bytes,
    ) {
        let sample_rate = self.sample_rate;
        let audio_end_ts = self.leg_audio_end_ts(leg);
        let next_flush_ts = self.next_flush_ts;
        let had_anchor = self.rtp_anchor_mut(leg).is_some();
        let placement = match self.rtp_anchor_mut(leg).as_mut() {
            Some(anchor) => {
                anchor.classify(timing, capture_ts, sample_rate, audio_end_ts, next_flush_ts)
            }
            None => PacketPlacement::ReanchorWallclock,
        };
        match placement {
            PacketPlacement::Timestamp(out_pos) => {
                let mut pos = audio_end_ts.max(out_pos);
                if let Some(cur_cap) = capture_ts {
                    pos = self.compact_reanchor_burst(leg, pos, cur_cap);
                }
                self.insert_audio_block(leg, pos, encoded);
            }
            PacketPlacement::Reordered(Some(pos))
                if pos >= next_flush_ts
                    && self.buffer_range_is_free(leg, pos, self.block_span_samples(&encoded)) =>
            {
                if let Some(anchor) = self.rtp_anchor_mut(leg).as_mut()
                    && let Some(run) = anchor.reanchor_run.as_mut()
                    && pos >= run.floor_pos
                    && pos < run.run_start_pos
                {
                    run.run_start_pos = pos;
                }
                self.insert_audio_block(leg, pos, encoded);
            }
            PacketPlacement::Reordered(_) => {}
            PacketPlacement::ReanchorWallclock => {
                let floor_pos = self.leg_end_ts(leg);
                let pos = self.wallclock_position(leg, capture_ts);
                let reanchor_run =
                    (had_anchor && capture_ts.is_some_and(|ts| ts >= floor_pos) && pos >= floor_pos)
                        .then_some(ReanchorRun {
                            floor_pos,
                            run_start_pos: pos,
                            compacting: false,
                        });
                *self.rtp_anchor_mut(leg) =
                    Some(RtpAnchor::new(timing, pos, capture_ts, reanchor_run));
                self.insert_audio_block(leg, pos, encoded);
            }
        }
    }

    fn rtp_anchor_mut(&mut self, leg: Leg) -> &mut Option<RtpAnchor> {
        match leg {
            Leg::A => &mut self.rtp_anchor_a,
            Leg::B => &mut self.rtp_anchor_b,
        }
    }

    fn block_span_samples(&self, data: &[u8]) -> u32 {
        let (samples_per_block, bytes_per_block) = self.block_info();
        (data.len() / bytes_per_block) as u32 * samples_per_block
    }

    fn active_dtmf_state(&self, leg: Leg) -> Option<DtmfEventState> {
        match leg {
            Leg::A => self.dtmf_state_a,
            Leg::B => self.dtmf_state_b,
        }
    }

    fn set_dtmf_state(&mut self, leg: Leg, state: DtmfEventState) {
        match leg {
            Leg::A => self.dtmf_state_a = Some(state),
            Leg::B => self.dtmf_state_b = Some(state),
        }
    }

    fn trim_front(&self, data: &Bytes, drop_samples: u32) -> Option<(u32, Bytes)> {
        let (samples_per_block, bytes_per_block) = self.block_info();
        let drop_blocks = drop_samples.div_ceil(samples_per_block) as usize;
        let drop_bytes = drop_blocks * bytes_per_block;
        if drop_bytes >= data.len() {
            None
        } else {
            Some((
                drop_blocks as u32 * samples_per_block,
                Bytes::copy_from_slice(&data[drop_bytes..]),
            ))
        }
    }

    fn trim_back(&self, data: &Bytes, keep_samples: u32) -> Option<Bytes> {
        let (samples_per_block, bytes_per_block) = self.block_info();
        let keep_blocks = (keep_samples / samples_per_block) as usize;
        let keep_bytes = keep_blocks * bytes_per_block;
        if keep_bytes == 0 {
            None
        } else {
            Some(Bytes::copy_from_slice(&data[..keep_bytes.min(data.len())]))
        }
    }

    fn overlay_dtmf_range(&mut self, leg: Leg, start_ts: u32, end_ts: u32, encoded: Bytes) {
        let overlapping_keys: Vec<u32> = self
            .leg_buffer_mut(leg)
            .range(..end_ts)
            .map(|(k, _)| *k)
            .collect();

        for key in overlapping_keys {
            let data = self.leg_buffer_mut(leg).remove(&key);
            let Some(data) = data else {
                continue;
            };
            let block_end = key.saturating_add(self.block_span_samples(&data));
            if block_end <= start_ts || key >= end_ts {
                self.leg_buffer_mut(leg).insert(key, data);
                continue;
            }

            if key < start_ts
                && let Some(prefix) = self.trim_back(&data, start_ts - key)
            {
                self.leg_buffer_mut(leg).insert(key, prefix);
            }

            if block_end > end_ts
                && let Some((trimmed_samples, suffix)) =
                    self.trim_front(&data, end_ts.saturating_sub(key))
            {
                let suffix_ts = key.saturating_add(trimmed_samples);
                self.leg_buffer_mut(leg).insert(suffix_ts, suffix);
            }
        }

        self.leg_buffer_mut(leg).insert(start_ts, encoded);
    }

    fn insert_audio_block(&mut self, leg: Leg, start_ts: u32, encoded: Bytes) {
        match leg {
            Leg::A => self.leg_a_started = true,
            Leg::B => self.leg_b_started = true,
        }
        let mut inserts = vec![(start_ts, encoded)];
        if let Some(state) = self.active_dtmf_state(leg) {
            let dtmf_start = state.absolute_timestamp;
            let dtmf_end = state
                .absolute_timestamp
                .saturating_add(state.duration_samples);
            let mut next_inserts = Vec::new();

            for (ts, data) in inserts {
                let block_end = ts.saturating_add(self.block_span_samples(&data));
                if block_end <= dtmf_start || ts >= dtmf_end {
                    next_inserts.push((ts, data));
                    continue;
                }

                if ts < dtmf_start
                    && let Some(prefix) = self.trim_back(&data, dtmf_start - ts)
                {
                    next_inserts.push((ts, prefix));
                }

                if block_end > dtmf_end
                    && let Some((trimmed_samples, suffix)) =
                        self.trim_front(&data, dtmf_end.saturating_sub(ts))
                {
                    next_inserts.push((ts.saturating_add(trimmed_samples), suffix));
                }
            }
            inserts = next_inserts;
        }

        for (ts, data) in inserts {
            let buf = self.leg_buffer_mut(leg);
            if data.is_empty() && buf.contains_key(&ts) {
                continue;
            }
            buf.insert(ts, data);
        }
    }

    pub(crate) async fn write_dtmf_payload_at(
        &mut self,
        leg: Leg,
        payload: &[u8],
        rtp_timestamp: u32,
        clock_rate: u32,
        capture_ts: Option<u32>,
    ) -> Result<()> {
        if payload.len() < 4 {
            return Ok(());
        }
        let digit_code = payload[0];
        let Some(digit) = crate::telephone_event::dtmf_code_to_char(digit_code) else {
            return Ok(());
        };

        let end_bit = (payload[1] & 0x80) != 0;
        let duration = u16::from_be_bytes([payload[2], payload[3]]) as u32;
        let duration_samples =
            (duration as u64 * self.sample_rate as u64).div_ceil(clock_rate.max(1) as u64) as u32;
        let duration_ms = (duration as u64 * 1000).div_ceil(clock_rate.max(1) as u64) as u32;

        let existing_state = self
            .active_dtmf_state(leg)
            .filter(|state| state.digit_code == digit_code && state.rtp_timestamp == rtp_timestamp);
        if existing_state.is_some_and(|state| duration_samples <= state.duration_samples) {
            return Ok(());
        }

        let (absolute_ts, previous_duration_samples) = existing_state
            .map(|state| (state.absolute_timestamp, state.duration_samples))
            .unwrap_or_else(|| (self.recording_position(leg, capture_ts), 0));
        let write_start_ts = absolute_ts.saturating_add(previous_duration_samples);

        debug!(
            leg = ?leg,
            digit = %digit,
            duration_ms = %duration_ms,
            duration_samples,
            "Recording DTMF digit"
        );
        let pcm = self
            .dtmf_gen
            .generate_samples(digit, duration_samples as usize);
        let pcm = &pcm[previous_duration_samples as usize..];
        let encoded = if let Some(enc) = self.encoder.as_mut() {
            Bytes::from(enc.encode(pcm))
        } else {
            Bytes::from(audio_codec::samples_to_bytes(pcm))
        };
        let end_ts = absolute_ts.saturating_add(duration_samples);
        match leg {
            Leg::A => self.leg_a_started = true,
            Leg::B => self.leg_b_started = true,
        }
        self.overlay_dtmf_range(leg, write_start_ts, end_ts, encoded);

        self.set_dtmf_state(
            leg,
            DtmfEventState {
                digit_code,
                rtp_timestamp,
                absolute_timestamp: absolute_ts,
                duration_samples,
            },
        );

        if end_bit {
            self.flush().await?;
        }
        Ok(())
    }

    pub async fn flush(&mut self) -> Result<()> {
        self.flush_impl(false).await
    }

    pub async fn finalize(&mut self) -> Result<()> {
        // Long capture gaps must remain in the file without allocating the
        // entire gap at once, including when the peer first speaks at hangup.
        loop {
            let previous = self.next_flush_ts;
            self.flush_impl(true).await?;
            if self.next_flush_ts == previous {
                break;
            }
        }
        self.writer.finalize().await?;
        Ok(())
    }

    /// Duration of media written to the recording, excluding paused time.
    pub fn duration_secs(&self) -> f64 {        if self.sample_rate == 0 {
            return 0.0;
        }
        self.written_samples as f64 / self.sample_rate as f64
    }

    /// Total WAV file size in bytes (44-byte RIFF header + encoded audio bytes).
    pub fn file_size(&self) -> u64 {
        self.writer.file_size()
    }

    /// Shared flush path. Finalization bypasses slow-leg pacing, while every
    /// write remains bounded to 10 seconds of audio.
    async fn flush_impl(&mut self, final_flush: bool) -> Result<()> {
        self.last_flush = Instant::now();

        let max_ts_a = self.leg_max_ts(Leg::A);
        let max_ts_b = self.leg_max_ts(Leg::B);
        // Flush strategy — prevents silence gaps on the slower leg.
        //
        // When both legs are active, flush only up to min(a, b) to avoid
        // silence-filling the lagging leg.  When one leg is temporarily
        // stalled (no new data past next_flush_ts), WAIT (return early)
        // rather than using max — that prevents the periodic 100ms silence
        // gaps that sound like choppy/glitchy audio.
        //
        // Safety-valve: if the leading leg has >2 s of buffered data the
        // stalled leg is likely permanently done — force-flush to keep
        // memory bounded.
        // Hold back a lag cushion matching `RtpAnchor::classify`'s wall-clock /
        // reorder window on live captures so slightly late or reordered packets
        // still find their located sample slot un-flushed (`>= next_flush_ts`).
        let flush_lag = if self.capture_clock.is_some() {
            self.sample_rate * RTP_WALLCLOCK_STEP_TOLERANCE_MS / 1000
        } else {
            0
        };
        let min_advance_ts = self.next_flush_ts.saturating_add(flush_lag);
        let flush_target = if final_flush {
            max_ts_a.max(max_ts_b)
        } else if !self.leg_a_started || !self.leg_b_started {
            // Handshake backlogs can put one leg's samples ahead of capture
            // time. Do not commit that future before the other leg arrives:
            // its first packets could no longer retain their capture position.
            let target = max_ts_a.max(max_ts_b);
            self.capture_clock.as_ref().map_or(target, |clock| {
                target.min(clock.latest_samples).saturating_sub(flush_lag)
            })
        } else if max_ts_a > min_advance_ts && max_ts_b > min_advance_ts {
            max_ts_a.min(max_ts_b).saturating_sub(flush_lag)
        } else {
            // Both started, but at least one leg hasn't advanced past the lag
            // cushion.
            let max_ts = max_ts_a.max(max_ts_b);
            let buffered = max_ts.saturating_sub(self.next_flush_ts);
            if buffered > self.sample_rate * 2 {
                max_ts.saturating_sub(flush_lag) // safety-valve: leading leg >2s ahead
            } else {
                return Ok(()); // wait for slower leg
            }
        };

        if flush_target <= self.next_flush_ts {
            return Ok(());
        }

        let mut flush_len = flush_target - self.next_flush_ts;

        {
            // Limit flush length to prevent huge memory allocation (e.g., 10 seconds max)
            let max_flush_samples = self.sample_rate * 10;
            if flush_len > max_flush_samples {
                flush_len = max_flush_samples;
            }
            let (samples_per_block, _) = self.block_info();
            flush_len = (flush_len / samples_per_block) * samples_per_block;
        }

        if flush_len == 0 {
            return Ok(());
        }

        let data_a = self.get_leg_data(Leg::A, flush_len)?;
        let data_b = self.get_leg_data(Leg::B, flush_len)?;

        self.next_flush_ts += flush_len;

        let output = self.assemble_output(&data_a, &data_b)?;

        self.writer.write_packet(&output).await?;
        self.written_bytes += output.len() as u32;
        self.written_samples += flush_len as u64;

        Ok(())
    }

    /// End-of-buffer timestamp (in samples) for a leg's pending data.
    fn leg_max_ts(&self, leg: Leg) -> u32 {
        self.leg_buffer(leg)
            .last_key_value()
            .map(|(k, v)| k + self.block_span_samples(v))
            .unwrap_or(0)
    }

    /// Combine per-leg data into the recording output: mono mix (or
    /// caller-only) / stereo interleave (with optional leg swap).
    fn assemble_output(&mut self, data_a: &[u8], data_b: &[u8]) -> Result<Vec<u8>> {
        if self.channels == 1 {
            if self.mono_caller_only {
                // Voicemail / single-party capture: caller ingress only, at
                // full amplitude (the egress leg is silence, so mixing would
                // halve the level).
                Ok(data_a.to_vec())
            } else {
                // Mono: mix both legs
                self.mix(data_a, data_b)
            }
        } else {
            // Stereo: interleave both legs.
            // Default: Leg A (caller) → left, Leg B (callee) → right.
            // stereo_swap: callee → left, caller → right.
            if self.stereo_swap {
                self.interleave(data_b, data_a)
            } else {
                self.interleave(data_a, data_b)
            }
        }
    }

    fn block_info(&self) -> (u32, usize) {
        if self.encoder.is_none() {
            return (1, 2); // Signed 16-bit PCM output.
        }
        match self.codec {
            CodecType::G729 => (80, 10),
            CodecType::PCMU | CodecType::PCMA => (1, 1),
            CodecType::G722 => (2, 1),
            CodecType::Opus => (1, 2), // Buffering PCM
            _ => (1, 2),               // PCM
        }
    }

    fn leg_buffer(&self, leg: Leg) -> &BTreeMap<u32, Bytes> {
        match leg {
            Leg::A => &self.buffer_a,
            Leg::B => &self.buffer_b,
        }
    }

    fn leg_buffer_mut(&mut self, leg: Leg) -> &mut BTreeMap<u32, Bytes> {
        match leg {
            Leg::A => &mut self.buffer_a,
            Leg::B => &mut self.buffer_b,
        }
    }

    fn get_silence_bytes(&mut self, _leg: Leg, blocks: usize) -> Result<Bytes> {
        let (samples_per_block, _) = self.block_info();
        let mut num_samples = (blocks as u32 * samples_per_block) as usize;

        // Safety cap: never allocate more than 10 seconds of silence in one go
        let max_samples = (self.sample_rate * 10) as usize;
        if num_samples > max_samples {
            num_samples = max_samples;
        }

        let silence_pcm = vec![0i16; num_samples];

        if let Some(enc) = self.encoder.as_mut() {
            Ok(enc.encode(&silence_pcm).into())
        } else {
            Ok(audio_codec::samples_to_bytes(&silence_pcm).into())
        }
    }

    fn get_leg_data(&mut self, leg: Leg, samples: u32) -> Result<Vec<u8>> {
        let (samples_per_block, bytes_per_block) = self.block_info();
        let num_blocks = samples / samples_per_block;
        let mut result = Vec::with_capacity((num_blocks * bytes_per_block as u32) as usize);

        let mut current_ts = self.next_flush_ts;
        let flush_to = self.next_flush_ts + samples;

        while current_ts < flush_to {
            let next_ts = self.leg_buffer_mut(leg).first_key_value().map(|(k, _)| *k);

            if let Some(ts) = next_ts {
                if ts < flush_to {
                    // Check for gap
                    if ts > current_ts {
                        let gap_samples = ts - current_ts;
                        let gap_blocks = gap_samples / samples_per_block;
                        result.extend(self.get_silence_bytes(leg, gap_blocks as usize)?);
                        current_ts = ts;
                    }

                    let data = self.leg_buffer_mut(leg).pop_first().unwrap().1;
                    let data_samples = (data.len() / bytes_per_block) as u32 * samples_per_block;
                    if current_ts + data_samples > flush_to {
                        let keep_samples = flush_to - current_ts;
                        let keep_blocks = keep_samples / samples_per_block;
                        let keep_bytes = keep_blocks as usize * bytes_per_block;
                        if keep_bytes > 0 {
                            result.extend_from_slice(&data[..keep_bytes]);
                            let rest_bytes = &data[keep_bytes..];
                            if !rest_bytes.is_empty() {
                                let rest_ts = current_ts + (keep_blocks * samples_per_block);
                                match leg {
                                    Leg::A => self
                                        .buffer_a
                                        .insert(rest_ts, Bytes::copy_from_slice(rest_bytes)),
                                    Leg::B => self
                                        .buffer_b
                                        .insert(rest_ts, Bytes::copy_from_slice(rest_bytes)),
                                };
                            }
                            current_ts += keep_blocks * samples_per_block;
                        } else {
                            self.leg_buffer_mut(leg).insert(ts, data);
                            break;
                        }
                    } else {
                        result.extend_from_slice(&data);
                        current_ts += data_samples;
                    }
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        // Fill remaining with silence
        if current_ts < flush_to {
            let gap_samples = flush_to - current_ts;
            let gap_blocks = gap_samples / samples_per_block;
            result.extend(self.get_silence_bytes(leg, gap_blocks as usize)?);
        }

        Ok(result)
    }

    fn interleave(&mut self, data_a: &[u8], data_b: &[u8]) -> Result<Vec<u8>> {
        let (_, bytes_per_block) = self.block_info();
        Ok(rustpbx_record_common::interleave_blocks(
            data_a,
            data_b,
            bytes_per_block,
        ))
    }

    fn mix(&mut self, data_a: &[u8], data_b: &[u8]) -> Result<Vec<u8>> {
        if self.encoder.is_none() {
            return Ok(rustpbx_record_common::mix_pcm(
                data_a, data_b, rustpbx_record_common::MixMode::Average,
            ));
        }
        let (_, bytes_per_block) = self.block_info();
        let len = data_a.len().min(data_b.len());
        let mut mixed = Vec::with_capacity(len);

        match self.codec {
            CodecType::PCMU | CodecType::PCMA => {
                // For μ-law/A-law, decode to PCM, mix, and re-encode
                let mut decoder_a = create_decoder(self.codec);
                let pcm_a = decoder_a.decode(data_a);

                let mut decoder_b = create_decoder(self.codec);
                let pcm_b = decoder_b.decode(data_b);

                // Mix PCM samples (average to prevent clipping)
                let mut pcm_mixed = Vec::with_capacity(pcm_a.len().min(pcm_b.len()));
                for i in 0..pcm_a.len().min(pcm_b.len()) {
                    let sample = ((pcm_a[i] as i32 + pcm_b[i] as i32) / 2) as i16;
                    pcm_mixed.push(sample);
                }

                // Re-encode to target codec
                if let Some(enc) = self.encoder.as_mut() {
                    mixed = enc.encode(&pcm_mixed);
                } else {
                    mixed = audio_codec::samples_to_bytes(&pcm_mixed);
                }
            }
            _ => {
                // For PCM data, mix directly
                let num_blocks = len / bytes_per_block;
                for i in 0..num_blocks {
                    let start = i * bytes_per_block;
                    let end = (i + 1) * bytes_per_block;
                    for j in start..end.min(data_a.len()).min(data_b.len()) {
                        // Mix by averaging (simple approach)
                        let sample = ((data_a[j] as i16 + data_b[j] as i16) / 2) as u8;
                        mixed.push(sample);
                    }
                }
            }
        }

        Ok(mixed)
    }
}

pub use rustpbx_record_common::DtmfGenerator;

#[cfg(test)]
mod tests {
    use super::*;
    use audio_codec::{CodecType, create_decoder, create_encoder};

    #[test]
    fn stereo_mode_serializes_snake_case_and_defaults_to_caller_left() {
        assert_eq!(
            serde_json::to_value(StereoChannelMode::CallerLeft).unwrap(),
            serde_json::json!("caller_left")
        );
        assert_eq!(
            serde_json::to_value(StereoChannelMode::CalleeLeft).unwrap(),
            serde_json::json!("callee_left")
        );
        assert_eq!(
            serde_json::to_value(StereoChannelMode::ExternalLeft).unwrap(),
            serde_json::json!("external_left")
        );
        assert_eq!(
            serde_json::to_value(StereoChannelMode::ExternalRight).unwrap(),
            serde_json::json!("external_right")
        );
        for (text, expected) in [
            ("caller_left", StereoChannelMode::CallerLeft),
            ("callee_left", StereoChannelMode::CalleeLeft),
            ("external_left", StereoChannelMode::ExternalLeft),
            ("external_right", StereoChannelMode::ExternalRight),
        ] {
            let option: RecorderOption =
                serde_json::from_str(&format!("{{\"recorder_file\":\"\",\"stereo_mode\":\"{text}\"}}"))
                    .unwrap();
            assert_eq!(option.stereo_mode, Some(expected));
        }
        let legacy: RecorderOption =
            serde_json::from_str("{\"recorder_file\":\"\",\"stereoSwap\":true}").unwrap();
        assert_eq!(legacy.stereo_swap, Some(true));
        assert_eq!(legacy.stereo_mode, None);
        assert_eq!(StereoChannelMode::default(), StereoChannelMode::CallerLeft);
    }

    #[tokio::test]
    async fn file_output_ptime_controls_flushing() {
        let dir = tempfile::tempdir().unwrap();
        for ptime in [20, 500] {
            let path = dir.path().join(format!("flush-{ptime}.wav"));
            let mut recorder = Recorder::new_with_channels(
                &RecorderOption {
                    recorder_file: path.to_string_lossy().into_owned(),
                    ptime: Some(ptime),
                    ..Default::default()
                },
                CodecType::PCMU, 2, false,
            ).await.unwrap();
            recorder.last_flush = Instant::now() - Duration::from_millis(100);
            let frame = rustrtc::media::AudioFrame {
                rtp_timestamp: 0,
                payload_type: Some(0),
                data: vec![0xff; 160].into(),
                ..Default::default()
            };
            for leg in [Leg::A, Leg::B] {
                recorder.write_sample_with_profile(
                    leg, &MediaSample::Audio(frame.clone()), None, None, Some(CodecType::PCMU), None, 0,
                ).await.unwrap();
            }
            // Tokio's file write may still be queued on its blocking worker;
            // measure dispatched recording bytes, then verify the finalized file.
            if ptime == 20 {
                assert!(recorder.written_bytes > 0, "short ptime must flush before stop");
            } else {
                assert_eq!(recorder.written_bytes, 0, "long ptime must keep audio buffered");
            }
            recorder.finalize().await.unwrap();
            assert!(std::fs::metadata(&path).unwrap().len() > 44);
        }
    }

    #[test]
    fn test_mix_pcmu_both_silent() {
        // Test mixing two silent audio streams
        let mut recorder = create_test_recorder(CodecType::PCMU, 1);

        // Create silent PCM samples (all zeros)
        let pcm_silent = vec![0i16; 160];

        // Encode to PCMU
        let mut encoder = create_encoder(CodecType::PCMU);
        let data_a = encoder.encode(&pcm_silent);
        let data_b = encoder.encode(&pcm_silent);

        // Mix the data
        let mixed = recorder.mix(&data_a, &data_b).unwrap();

        // Decode and verify
        let mut decoder = create_decoder(CodecType::PCMU);
        let pcm_result = decoder.decode(&mixed);

        // All samples should be near zero (silence)
        let max_sample = pcm_result.iter().map(|&s| s.abs()).max().unwrap_or(0);
        assert!(
            max_sample < 100,
            "Mixed silent audio should remain silent, got max={}",
            max_sample
        );
    }

    #[test]
    fn test_mix_pcmu_one_silent() {
        // Test mixing one silent and one active audio stream
        let mut recorder = create_test_recorder(CodecType::PCMU, 1);

        // Create test PCM samples
        let pcm_silent = vec![0i16; 160];
        let pcm_active: Vec<i16> = (0..160)
            .map(|i| ((i as f32 / 10.0).sin() * 5000.0) as i16)
            .collect();

        // Encode to PCMU
        let mut encoder_a = create_encoder(CodecType::PCMU);
        let mut encoder_b = create_encoder(CodecType::PCMU);
        let data_a = encoder_a.encode(&pcm_silent);
        let data_b = encoder_b.encode(&pcm_active);

        // Mix the data
        let mixed = recorder.mix(&data_a, &data_b).unwrap();

        // Decode and verify
        let mut decoder = create_decoder(CodecType::PCMU);
        let pcm_result = decoder.decode(&mixed);

        // The mixed result should be roughly half the amplitude of the active stream
        // since we're averaging with silence (0)
        let mut decoder_b = create_decoder(CodecType::PCMU);
        let pcm_b_decoded = decoder_b.decode(&data_b);

        // Check that mixed amplitude is roughly half of the original
        let avg_mixed: i32 = pcm_result
            .iter()
            .take(100)
            .map(|&s| s.abs() as i32)
            .sum::<i32>()
            / 100;
        let avg_original: i32 = pcm_b_decoded
            .iter()
            .take(100)
            .map(|&s| s.abs() as i32)
            .sum::<i32>()
            / 100;

        // Both should have non-zero amplitude
        assert!(
            avg_original > 100,
            "Original signal should be non-zero, got {}",
            avg_original
        );
        assert!(
            avg_mixed > 50,
            "Mixed signal should be non-zero, got {}",
            avg_mixed
        );

        let ratio = avg_mixed as f32 / avg_original as f32;
        assert!(
            ratio > 0.35 && ratio < 0.65,
            "Mixed amplitude should be ~0.5x original, got ratio={} (mixed={}, orig={})",
            ratio,
            avg_mixed,
            avg_original
        );
    }

    #[test]
    fn test_mix_pcmu_both_active() {
        // Test mixing two active audio streams with different amplitudes
        let mut recorder = create_test_recorder(CodecType::PCMU, 1);

        // Create test PCM samples with different amplitudes
        let pcm_a: Vec<i16> = (0..160)
            .map(|i| (i as f32 * 50.0).sin() as i16 * 2000)
            .collect();
        let pcm_b: Vec<i16> = (0..160)
            .map(|i| (i as f32 * 70.0).sin() as i16 * 3000)
            .collect();

        // Encode to PCMU
        let mut encoder_a = create_encoder(CodecType::PCMU);
        let mut encoder_b = create_encoder(CodecType::PCMU);
        let data_a = encoder_a.encode(&pcm_a);
        let data_b = encoder_b.encode(&pcm_b);

        // Mix the data
        let mixed = recorder.mix(&data_a, &data_b).unwrap();

        // Verify the output length is correct (same as inputs for PCMU)
        assert_eq!(mixed.len(), data_a.len());
        assert_eq!(mixed.len(), data_b.len());

        // Decode all three and verify averaging
        let mut decoder_a = create_decoder(CodecType::PCMU);
        let mut decoder_b = create_decoder(CodecType::PCMU);
        let mut decoder_mixed = create_decoder(CodecType::PCMU);

        let pcm_a_decoded = decoder_a.decode(&data_a);
        let pcm_b_decoded = decoder_b.decode(&data_b);
        let pcm_mixed = decoder_mixed.decode(&mixed);

        // Check that mixed samples are approximately the average
        let sample_idx = 50; // Check middle sample
        let expected =
            ((pcm_a_decoded[sample_idx] as i32 + pcm_b_decoded[sample_idx] as i32) / 2) as i16;
        let actual = pcm_mixed[sample_idx];
        let diff = (expected - actual).abs();

        // Allow some tolerance due to codec quantization
        assert!(
            diff < 200,
            "Mixed sample should be average of inputs, expected ~{}, got {}, diff={}",
            expected,
            actual,
            diff
        );
    }

    #[test]
    fn test_interleave_pcmu() {
        // Test interleaving two audio streams for stereo recording
        let mut recorder = create_test_recorder(CodecType::PCMU, 2);

        // Create distinct test data
        let data_a: Vec<u8> = (0..160).map(|i| (i % 256) as u8).collect();
        let data_b: Vec<u8> = (0..160).map(|i| ((i + 128) % 256) as u8).collect();

        // Interleave the data
        let interleaved = recorder.interleave(&data_a, &data_b).unwrap();

        // Verify length is double
        assert_eq!(interleaved.len(), data_a.len() + data_b.len());

        // Verify interleaving pattern: A[0], B[0], A[1], B[1], ...
        for i in 0..10 {
            assert_eq!(
                interleaved[i * 2],
                data_a[i],
                "Interleaved data should alternate: A at position {}",
                i * 2
            );
            assert_eq!(
                interleaved[i * 2 + 1],
                data_b[i],
                "Interleaved data should alternate: B at position {}",
                i * 2 + 1
            );
        }
    }

    #[test]
    fn test_channel_selection_mono() {
        // Verify that mono recording (channels=1) uses mix
        let recorder = create_test_recorder(CodecType::PCMU, 1);
        assert_eq!(recorder.channels, 1, "Mono recorder should have 1 channel");
    }

    #[test]
    fn test_channel_selection_stereo() {
        // Verify that stereo recording (channels=2) for wideband codecs
        let recorder = create_test_recorder(CodecType::Opus, 2);
        assert_eq!(recorder.channels, 2, "Opus recorder should have 2 channels");

        let recorder_g722 = create_test_recorder(CodecType::G722, 2);
        assert_eq!(
            recorder_g722.channels, 2,
            "G722 recorder should have 2 channels"
        );
    }

    #[test]
    fn test_mix_prevents_clipping() {
        // Test that mixing prevents clipping by averaging instead of adding
        let mut recorder = create_test_recorder(CodecType::PCMU, 1);

        // Create high-amplitude samples near the maximum
        let pcm_high = vec![20000i16; 160];

        // Encode to PCMU
        let mut encoder_a = create_encoder(CodecType::PCMU);
        let mut encoder_b = create_encoder(CodecType::PCMU);
        let data_a = encoder_a.encode(&pcm_high);
        let data_b = encoder_b.encode(&pcm_high);

        // Mix the data
        let mixed = recorder.mix(&data_a, &data_b).unwrap();

        // Decode and verify no clipping
        let mut decoder = create_decoder(CodecType::PCMU);
        let pcm_result = decoder.decode(&mixed);

        // The result should be around 20000 (averaged), not 40000 (which would clip)
        let avg_result: i32 =
            pcm_result.iter().map(|&s| s as i32).sum::<i32>() / pcm_result.len() as i32;
        assert!(
            avg_result > 15000 && avg_result < 25000,
            "Mixed high-amplitude audio should not clip, avg={}",
            avg_result
        );
    }

    // Helper function to create a test recorder
    fn create_test_recorder(codec: CodecType, channels: u16) -> Recorder {
        let sample_rate = codec.samplerate();
        let encoder = Some(create_encoder(codec));

        Recorder {
            path: "test.wav".to_string(),
            codec,
            written_bytes: 0,
            sample_rate,
            channels,
            dtmf_gen: DtmfGenerator::new(sample_rate),
            encoder,
            decoders: HashMap::new(),
            resamplers: HashMap::new(),
            buffer_a: BTreeMap::new(),
            buffer_b: BTreeMap::new(),
            last_flush: Instant::now(),
            profile: NegotiatedLegProfile::default(),
            rtp_anchor_a: None,
            rtp_anchor_b: None,
            dtmf_state_a: None,
            dtmf_state_b: None,
            next_flush_ts: 0,
            written_samples: 0,
            writer: CodecWavWriter::new(
                tokio::fs::File::from_std(tempfile::tempfile().unwrap()),
                sample_rate,
                channels,
                Some(codec),
            ),
            ptime: Duration::from_millis(20),
            stereo_swap: false,
            mono_caller_only: false,
            leg_a_started: false,
            leg_b_started: false,
            capture_clock: None,
        }
    }
}
