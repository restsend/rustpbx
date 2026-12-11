//! Media Engine — protocol-agnostic media processing.
//!
//! This crate provides all real-time media operations (bridging, playback,
//! recording, DTMF, MCU mixing, transcoding) with zero SIP dependencies.

pub mod app_ingress;
pub mod audio_source;
pub mod conference_mixer;
pub mod dtmf;
pub mod dtx;
pub mod egress;
pub mod inband_dtmf;
pub mod ingress_stall;
pub mod ingress_tap;
pub mod leg;

/// Spawn a task on the dedicated media runtime (when configured) while
/// inheriting the caller's tracing span (native log correlation contract):
/// events inside the task stay attributable to the call. Falls back to
/// `tokio::spawn` when no media runtime is configured.
pub fn spawn_inherited<T>(future: T) -> tokio::task::JoinHandle<T::Output>
where
    T: std::future::Future + Send + 'static,
    T::Output: Send + 'static,
{
    use tracing::Instrument;
    let span = tracing::Span::current();
    crate::runtime::media_spawn(future.instrument(span))
}
pub mod leg_id;
pub mod leg_stats;
pub mod media_bridge;
pub mod media_health;
pub mod media_recorder;
pub mod mixer;
pub mod negotiate;
pub mod packet_diagnostics;
pub mod runtime;
pub mod pcm_analysis_tap;
pub mod quality_stats;
pub mod recorder;
pub mod rtc_track;
pub mod rtp_track_builder;
pub mod sdp_attrs;
pub mod telemetry;
pub mod telephone_event;
pub mod video_recorder;
pub mod volume_stats;
pub mod wav_reader;
pub mod wav_writer;

// Test/synthesis helper: the DTMF dual-tone generator (record-common).
pub use rustpbx_record_common::dtmf::DtmfGenerator;

#[cfg(test)]
mod media_track_tests;
#[cfg(test)]
mod mixer_tests;
#[cfg(test)]
mod recorder_tests;
// ── Re-exports ──────────────────────────────────────────────────────
pub use app_ingress::IngressStats;
pub use audio_codec::CodecType;
pub use conference_mixer::ConferenceAudioMixer;
pub use conference_mixer::MixerStats;

pub use leg_id::LegId;
pub use leg::{CaptureRoute, LegConfig};
pub use mixer::AudioMixer;
pub use negotiate::MediaNegotiationError;
pub use negotiate::{CodecInfo, MediaNegotiator, TransportMode};
pub use rtc_track::RtcTrack;
pub use rtp_track_builder::RtpTrackBuilder;

/// Create a media leg handle from a simplified [`LegConfig`].
///
/// The single construction seam for code outside this crate: callers never
/// name [`leg::LegInner`] nor touch tap internals, keeping the constructor
/// free to evolve (transports, pooling, capture wiring) without churn at
/// the call layer. `recorder_sender` wires the leg's RTP tap into the
/// call-scoped recording task; `route` picks the initial capture layout
/// (classic caller layout vs. starts-fully-off for non-owner legs).
pub fn create_leg(
    id: impl Into<String>,
    cfg: &LegConfig,
    recorder_sender: Option<media_recorder::RecorderSender>,
    route: CaptureRoute,
) -> anyhow::Result<leg::Leg> {
    let leg = leg::LegInner::new(id, cfg, recorder_sender)?;
    if route == CaptureRoute::Deferred {
        leg.ingress_tap().set_capture_route(None, None);
    }
    Ok(leg)
}

// ── Shared utility types ────────────────────────────────────────────

/// Audio frame buffer for passing PCM audio between components.
#[derive(Debug, Clone)]
pub struct AudioFrame {
    /// Raw PCM samples (16-bit signed, mono)
    pub samples: Vec<i16>,
    /// Sample rate
    pub sample_rate: u32,
    /// Position of the first sample in `samples`, counted at `sample_rate`.
    /// Producers set it so downstream mixers can place frames by time instead
    /// of by arrival; consumers must NOT interpret it as an RTP timestamp
    /// (codec clock rates differ from the decoded PCM rate, e.g. G.722).
    pub timestamp: u64,
}

impl AudioFrame {
    /// Create a new audio frame.
    pub fn new(samples: Vec<i16>, sample_rate: u32) -> Self {
        Self {
            samples,
            sample_rate,
            timestamp: 0,
        }
    }
}

pub fn get_timestamp() -> u64 {
    let now = std::time::SystemTime::now();
    now.duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
