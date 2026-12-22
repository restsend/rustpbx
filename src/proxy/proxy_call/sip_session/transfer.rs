use super::SipSession;
use super::session::PendingCustomerTransferRelease;
use crate::call::domain::{CallCommand, LegId, LegState, ReturnAppSpec};
use crate::media::dtx::{
    COMFORT_NOISE_PT, PacketDtxSignal, advance_opus_dtx_decoder, classify_codec_payload_dtx,
};
use crate::media::negotiate::MediaNegotiator;
use anyhow::{Result, anyhow};
use futures::{FutureExt, SinkExt, StreamExt};
use rsipstack::dialog::dialog::DialogState;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

/// The committed blind-transfer release rides the transferor's BYE in a
/// standard RFC 3326 `Reason` header — the release IS why the leg ends —
/// as `<protocol>;text="<base64url(JSON BlindTransferRelease)>"`. A quoted
/// string has no length limit, so the ~0.5 KB payload fits; the RFC 7433 UUI
/// header cannot carry it (256-octet cap) and custom `X-*` headers are not
/// allowed on the wire.
pub(super) const BLIND_RELEASE_REASON_PROTOCOL: &str = "RustPBX-Blind-Release";

/// Build the `Reason` header carrying `release` for the transferor's BYE.
pub(super) fn blind_release_reason_header(
    release: &crate::rwi::event::BlindTransferRelease,
) -> Option<rsipstack::sip::Header> {
    use base64::Engine as _;

    let body = serde_json::to_vec(release).ok()?;
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(body);
    Some(rsipstack::sip::Header::Reason(rsipstack::sip::Reason::new(
        format!("{BLIND_RELEASE_REASON_PROTOCOL};text=\"{encoded}\""),
    )))
}

/// Read the committed release from a BYE's `Reason` headers: exactly one
/// header with our protocol token and a well-formed payload, else `None`.
pub(super) fn blind_release_from_reason(
    headers: &rsipstack::sip::Headers,
) -> Option<crate::rwi::event::BlindTransferRelease> {
    use base64::Engine as _;

    let mut facts = headers.iter().filter_map(|header| match header {
        rsipstack::sip::Header::Reason(reason)
            if reason.value().trim_start().starts_with(BLIND_RELEASE_REASON_PROTOCOL) =>
        {
            let text = reason
                .value()
                .split_once("text=\"")
                .map(|(_, rest)| rest.strip_suffix('"').unwrap_or(rest))?;
            Some(text.trim().to_string())
        }
        _ => None,
    });
    let encoded = facts.next()?;
    if facts.next().is_some() {
        return None;
    }
    let data = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .ok()?;
    serde_json::from_slice(&data).ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransferDisposition {
    Detach,
    AwaitResult,
    Refer,
    /// API application handoffs release the agent only after successful start.
    PreserveOnFailure,
}

fn use_b2bua(blind_transfer_use_refer: bool, disposition: TransferDisposition) -> bool {
    !blind_transfer_use_refer || disposition != TransferDisposition::Detach
}

async fn wait_for_bridge_disconnect(
    session_cancel: tokio_util::sync::CancellationToken,
    bridge_cancel: tokio_util::sync::CancellationToken,
    mut forward_handle: tokio::task::JoinHandle<()>,
    mut reverse_handle: tokio::task::JoinHandle<()>,
    mut pcm_ended_rx: Option<tokio::sync::oneshot::Receiver<()>>,
) -> bool {
    enum CompletedTask {
        Session,
        Forward,
        Reverse,
    }

    let completed = tokio::select! {
        biased;
        _ = session_cancel.cancelled() => CompletedTask::Session,
        _ = &mut forward_handle => CompletedTask::Forward,
        _ = &mut reverse_handle => CompletedTask::Reverse,
    };

    match completed {
        CompletedTask::Session => {
            bridge_cancel.cancel();
            let _ = forward_handle.await;
            let _ = reverse_handle.await;
        }
        CompletedTask::Forward => {
            // Drain ChannelAudioSource before cancelling reverse so return-app
            // does not cut off the PCM tail / leave a CNG gap in recordings.
            if let Some(rx) = pcm_ended_rx.take() {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rx).await;
            }
            bridge_cancel.cancel();
            let _ = reverse_handle.await;
        }
        CompletedTask::Reverse => {
            bridge_cancel.cancel();
            let _ = forward_handle.await;
            if let Some(rx) = pcm_ended_rx.take() {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rx).await;
            }
        }
    }
    !session_cancel.is_cancelled()
}

fn take_bridge_pcm_frame(
    buffered: &mut Vec<i16>,
    samples_per_frame: usize,
    flush_tail: bool,
) -> Option<Vec<i16>> {
    if buffered.len() >= samples_per_frame {
        return Some(buffered.drain(..samples_per_frame).collect());
    }
    if flush_tail && !buffered.is_empty() {
        // A clean WS EOF is the only signal that this short chunk is final;
        // pad it once so both bridge sinks preserve the received PCM tail.
        let mut tail = std::mem::take(buffered);
        tail.resize(samples_per_frame, 0);
        return Some(tail);
    }
    None
}

/// Decoded result of one inbound RTP packet in `voip_bridge`'s reverse loop.
#[derive(Debug, PartialEq, Eq)]
enum ReverseAudio<'a> {
    /// Active speech PCM at `target_sample_rate`. When `enter_silence` is true,
    /// the last 10 ms is a G.729 Annex B SID rendered as zeros.
    Speech {
        samples: &'a [i16],
        enter_silence: bool,
    },
    /// Explicit DTX / comfort-noise packet (G.729B 2-byte SID, RFC 3389 PT 13
    /// CN, short Opus DTX) — emit 20 ms digital silence frames until the next
    /// active speech packet arrives.
    Silence,
}

/// Per-packet dynamic audio decoder + FIR resampler for `voip_bridge`'s reverse loop.
///
/// Resolves each packet's RTP payload type by static RFC 3551 audio PT
/// (`0` PCMU, `8` PCMA, `9` G.722, `18` G.729) first, then dynamic PT (`>= 96`)
/// via `audio_pt_map` (negotiated answer overriding offer), decoding and
/// resampling into reusable buffers with `BoxedResampler::resample_into`.
struct BridgeReverseDecoder {
    audio_pt_map: BTreeMap<u8, audio_codec::CodecType>,
    decoders: HashMap<u8, Box<dyn audio_codec::Decoder>>,
    target_sample_rate: u32,
    resampler: Option<(u32, audio_codec::BoxedResampler)>,
    decode_buf: Vec<i16>,
    resample_buf: Vec<i16>,
}

impl BridgeReverseDecoder {
    fn new(
        negotiated_audio: Option<(u8, audio_codec::CodecType)>,
        mut audio_pt_map: BTreeMap<u8, audio_codec::CodecType>,
        target_sample_rate: u32,
    ) -> Self {
        let mut decoders = HashMap::new();
        if let Some((pt, codec)) = negotiated_audio {
            audio_pt_map.insert(pt, codec);
            decoders.insert(codec.payload_type(), audio_codec::create_decoder(codec));
        }
        Self {
            audio_pt_map,
            decoders,
            target_sample_rate,
            resampler: None,
            decode_buf: vec![0i16; 4096],
            resample_buf: vec![0i16; 4096],
        }
    }

    fn resolve_codec(&self, pt: u8) -> Option<audio_codec::CodecType> {
        // Static RFC 3551 audio PTs (0=PCMU, 8=PCMA, 9=G722, 18=G729) first.
        if pt < 96 {
            return audio_codec::CodecType::try_from(pt)
                .ok()
                .filter(|c| c.is_audio() && !c.is_dynamic());
        }
        // Dynamic PTs (>= 96): answer overrides offer in `audio_pt_map`; DTMF/unknown → None.
        self.audio_pt_map.get(&pt).copied()
    }

    /// Decode an inbound RTP payload and resample to `target_sample_rate`.
    ///
    /// Explicit DTX / comfort-noise packets (G.729 Annex B 2-byte SID, RFC 3389
    /// PT 13 CN, Opus short DTX markers) return `Some(ReverseAudio::Silence)` so the
    /// reverse loop's 20 ms silence timer fills digital zeros until active
    /// speech resumes. DTMF and unknown PTs return `None`.
    fn decode(&mut self, pt: u8, data: &[u8]) -> Option<ReverseAudio<'_>> {
        // RFC 3389 narrowband Comfort Noise (static PT 13).
        if pt == COMFORT_NOISE_PT {
            return Some(ReverseAudio::Silence);
        }
        let codec = self.resolve_codec(pt)?;
        let decoder = self
            .decoders
            .entry(codec.payload_type())
            .or_insert_with(|| audio_codec::create_decoder(codec));
        let has_g729_sid = match (codec, classify_codec_payload_dtx(codec, data)) {
            (_, PacketDtxSignal::Ignore) => return None,
            (audio_codec::CodecType::Opus, PacketDtxSignal::EnterDtx) => {
                advance_opus_dtx_decoder(decoder.as_mut(), data, &mut self.decode_buf);
                return Some(ReverseAudio::Silence);
            }
            (audio_codec::CodecType::G729, PacketDtxSignal::EnterDtx) => true,
            _ => false,
        };
        let mut written = decoder.decode_into(data, &mut self.decode_buf).ok()?;
        if decoder.channels() == 2 {
            // `OpusDecoder::decode_into` outputs interleaved stereo, whereas
            // `Decoder::decode` downmixes stereo to mono; mirror that in place.
            let mono_len = written / 2;
            for i in 0..mono_len {
                self.decode_buf[i] =
                    ((self.decode_buf[2 * i] as i32 + self.decode_buf[2 * i + 1] as i32) / 2)
                        as i16;
            }
            written = mono_len;
        }
        // RFC 3551 §4.5.6: an Annex B SID follows any speech frames and
        // decodes to 80 samples (10 ms). Keep that duration in mixed packets.
        let sid_samples = if has_g729_sid { 80 } else { 0 };
        if written <= sid_samples {
            return has_g729_sid.then_some(ReverseAudio::Silence);
        }
        let speech_samples = written - sid_samples;
        self.decode_buf[speech_samples..written].fill(0);

        let src_rate = decoder.sample_rate();
        if src_rate == self.target_sample_rate {
            return Some(ReverseAudio::Speech {
                samples: &self.decode_buf[..written],
                enter_silence: has_g729_sid,
            });
        }

        if !matches!(self.resampler, Some((rate, _)) if rate == src_rate) {
            let r = audio_codec::BoxedResampler::new(
                src_rate as usize,
                self.target_sample_rate as usize,
            )
            .ok()?;
            self.resampler = Some((src_rate, r));
        }
        let (_, resampler) = self.resampler.as_mut()?;
        let decoded = &self.decode_buf[..written];
        let needed = resampler.max_output_samples(decoded.len());
        if self.resample_buf.len() < needed {
            self.resample_buf.resize(needed, 0);
        }
        let (speech, silence) = decoded.split_at(speech_samples);
        let mut out_len = resampler
            .resample_into(speech, &mut self.resample_buf)
            .ok()?;
        if has_g729_sid {
            // Advance the FIR phase through the SID and mute any filter tail.
            let tail = &mut self.resample_buf[out_len..];
            let silence_len = resampler.resample_into(silence, tail).ok()?;
            tail[..silence_len].fill(0);
            out_len += silence_len;
        }
        Some(ReverseAudio::Speech {
            samples: &self.resample_buf[..out_len],
            enter_silence: has_g729_sid,
        })
    }
}

/// Classify a reverse-pump failure (`ws_write` send / track recv error) so
/// end-of-call races do not surface as warnings: the WS peer frequently
/// closes just before local teardown fires the cancel token, so a failure
/// that is joined by cancellation within a short grace window means the
/// bridge was already closing — log at debug. A failure while the bridge
/// is still healthy (no cancellation in the window) is a genuine mid-call
/// drop and stays at warn.
async fn log_bridge_reverse_failure(
    reverse_cancel: &tokio_util::sync::CancellationToken,
    session_id: &str,
    leg_id: impl std::fmt::Display,
    message: &str,
) {
    let tearing_down = tokio::select! {
        biased;
        _ = reverse_cancel.cancelled() => true,
        _ = tokio::time::sleep(Duration::from_secs(1)) => false,
    };
    if tearing_down {
        tracing::debug!(session_id = %session_id, %leg_id, "{message} (bridge closing)");
    } else {
        tracing::warn!(session_id = %session_id, %leg_id, "{message}");
    }
}

/// Bridge forward loop: WS PCM16 messages → bridge sink.
///
/// Extracted from `SipSession::connect_bridge` so the close→flush wiring
/// (a clean `Message::Close`/EOF must flush the partial PCM tail) is
/// exercised at its real boundary by tests.
async fn bridge_forward_loop<S>(
    mut ws_read: S,
    forward_sink: tokio::sync::mpsc::Sender<Vec<i16>>,
    forward_cancel: tokio_util::sync::CancellationToken,
    cmd_tx_for_fwd: Option<mpsc::Sender<CallCommand>>,
    leg_id: LegId,
    session_id: String,
    ws_sample_rate: u32,
) where
    S: futures::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin
        + Send,
{
    let samples_per_frame = (ws_sample_rate * 20 / 1000) as usize;
    let mut buffered = Vec::new();

    loop {
        tokio::select! {
            biased;
            _ = forward_cancel.cancelled() => {
                info!(session_id = %session_id, %leg_id, "Bridge forward loop cancelled");
                break;
            }
            msg = ws_read.next() => {
                let stream_closed = match msg {
                    Some(Ok(Message::Binary(data))) => {
                        buffered.extend(
                            data.chunks_exact(2)
                                .map(|bytes| i16::from_ne_bytes([bytes[0], bytes[1]])),
                        );
                        false
                    }
                    Some(Ok(Message::Text(txt))) => {
                        // Outbound DTMF: WS service sends {"type":"dtmf","digit":"..."}
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                            if val.get("type").and_then(|v| v.as_str()) == Some("dtmf") {
                                if let Some(digits) = val.get("digit").and_then(|v| v.as_str()) {
                                    if let Some(ref tx) = cmd_tx_for_fwd {
                                        let cmd = CallCommand::SendDtmf {
                                            leg_id: leg_id.clone(),
                                            digits: digits.to_string(),
                                        };
                                        tokio::select! {
                                            biased;
                                            _ = forward_cancel.cancelled() => return,
                                            result = tx.send(cmd) => {
                                                if result.is_err() {
                                                    warn!(session_id = %session_id, %leg_id, "Bridge forward: cmd_tx closed");
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        info!(session_id = %session_id, %leg_id, "Bridge WS closed remotely");
                        true
                    }
                    Some(Err(e)) => {
                        warn!(session_id = %session_id, %leg_id, "Bridge WS read error: {}", e);
                        break;
                    }
                    _ => continue,
                };

                while let Some(chunk) = take_bridge_pcm_frame(
                    &mut buffered,
                    samples_per_frame,
                    stream_closed,
                ) {
                    tokio::select! {
                        biased;
                        _ = forward_cancel.cancelled() => return,
                        result = forward_sink.send(chunk) => {
                            if result.is_err() { return; }
                        }
                    }
                }
                if stream_closed {
                    break;
                }
            }
        }
    }
}

/// Discard stale RTP samples already buffered in a receiver track (e.g. 183
/// early-media ringtone or pre-bridge IVR/hold audio sitting in `rustrtc`'s
/// 64-slot ring). Retain G.729 DTX, Opus DTX or RFC 3389 comfort noise until speech resumes.
fn drain_audio_track(
    track: &dyn rustrtc::media::MediaStreamTrack,
    decoder: &BridgeReverseDecoder,
) -> (usize, bool) {
    use rustrtc::media::MediaSample;

    let mut drained = 0usize;
    let mut in_dtx = false;
    while let Some(Ok(sample)) = track.recv().now_or_never() {
        drained += 1;
        let MediaSample::Audio(frame) = sample else { continue };
        if frame.payload_type == Some(COMFORT_NOISE_PT) {
            in_dtx = true;
        } else if let Some(codec) = frame.payload_type.and_then(|pt| decoder.resolve_codec(pt)) {
            match classify_codec_payload_dtx(codec, &frame.data) {
                PacketDtxSignal::EnterDtx => in_dtx = true,
                PacketDtxSignal::Speech => in_dtx = false,
                PacketDtxSignal::Ignore => {}
            }
        }
    }
    (drained, in_dtx)
}

/// Raw return-app specification extracted from a transfer target's query
/// string.  Resolved to a concrete [`ReturnAppSpec`] by the transfer handler
/// (which has access to `data_context` for IVR file resolution).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReturnTargetSpec {
    /// Application name, e.g. `"ivr"`, `"voicemail"`.
    pub app_name: String,
    /// Primary target (IVR file name, voicemail extension, …).  `None` when
    /// the app does not need one.
    pub target: Option<String>,
    /// Extra `return_*` query params (e.g. `return_menu`, `return_step_id`).
    pub params: HashMap<String, String>,
}

impl ReturnTargetSpec {
    /// Parse `return_app` / `return_target` / `return_*` query pairs from an
    /// iterator of `(key, decoded_value)`.
    ///
    /// Returns `Some(ReturnTargetSpec)` only when a `return_app` key is
    /// present and non-empty.  All other `return_*` keys are collected into
    /// `params`.
    fn from_query_pairs<'a>(pairs: impl Iterator<Item = (&'a str, String)>) -> Option<Self> {
        let mut app_name = None;
        let mut target = None;
        let mut params = HashMap::new();
        for (key, val) in pairs {
            if val.is_empty() {
                continue;
            }
            match key {
                "return_app" => app_name = Some(val),
                "return_target" => target = Some(val),
                k if k.starts_with("return_") => {
                    params.insert(k.to_string(), val);
                }
                _ => {}
            }
        }
        app_name.map(|name| Self {
            app_name: name,
            target,
            params,
        })
    }
}

/// Apply a `return_app` spec as the queue plan's failure fallback — shared by
/// the configured-queue path and the `queue:skill-group:` synthesised path so
/// both behave identically ("on queue failure the caller is transferred back
/// to the return app").
fn apply_return_app_fallback(queue_plan: &mut crate::call::QueuePlan, spec: &ReturnTargetSpec) {
    let fallback_endpoint = match spec.app_name.as_str() {
        "ivr" => {
            let ivr_name = spec.target.as_deref().unwrap_or("");
            crate::call::TransferEndpoint::Ivr(ivr_name.to_string())
        }
        "voicemail" => {
            let ext = spec.target.as_deref().unwrap_or("");
            crate::call::TransferEndpoint::Voicemail(ext.to_string())
        }
        "queue" => {
            let name = spec.target.as_deref().unwrap_or("");
            crate::call::TransferEndpoint::Queue(name.to_string())
        }
        "conference" => {
            let id = spec.target.as_deref().unwrap_or("");
            crate::call::TransferEndpoint::Conference(id.to_string())
        }
        _ => {
            // Generic app — use IVR as the fallback endpoint with the
            // app name so it re-enters routing.  This is a best-effort
            // path for non-standard apps.
            let target = spec.target.as_deref().unwrap_or(&spec.app_name);
            crate::call::TransferEndpoint::Ivr(target.to_string())
        }
    };
    queue_plan.fallback = Some(crate::call::QueueFallbackAction::Failure(
        crate::call::FailureAction::Transfer(fallback_endpoint),
    ));
}

/// Node identity attached by the step-IVR executor to a `bridge:` target (via
/// `_rst_*` query params) so DTMF pressed during the WebSocket bridge can be
/// reported as an `ivr_step_trace` carrying the originating node context.
/// Consumer contract: menu nodes must surface `trigger.detail.digit`, and any
/// trace carrying `step_end_time` must also carry `step_start_time` (the
/// executor stamps it here) — consumers derive duration as
/// `event timestamp - step_start_time` and fall back to the envelope
/// timestamp otherwise, which would yield end < start.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub(crate) struct BridgeTraceContext {
    pub step_id: Option<String>,
    pub step_name: Option<String>,
    pub extra: Option<serde_json::Value>,
    pub step_start_time: Option<String>,
    /// Step index of the originating node as recorded by the step executor's
    /// own hand-off trace (`self.step_index + 1`), so proxy-emitted traces
    /// (bridge DTMF, suspended session_end) correlate with it instead of the
    /// historical hard-coded 0.
    pub step_index: Option<u32>,
    /// Runtime execution generation of the originating step-IVR executor
    /// (carried via `_rst_app_execution_id`). Reported on proxy-emitted
    /// traces so consumers key them to the SUSPENDED execution, never a
    /// successor that started later.
    pub app_execution_id: Option<u64>,
    /// True when the bridge is a resumable IVR hand-off
    /// (`return_ivr_resume=1`): the proxy then suppresses its eager
    /// per-digit trace, and the resumed step executor reports the bridge
    /// step itself once the successor node resolves — so the trace can
    /// carry `next_node_id` (single-notification protocol).
    #[serde(default)]
    pub resumable: bool,
}

impl BridgeTraceContext {
    fn is_empty(&self) -> bool {
        self.step_id.is_none()
            && self.step_name.is_none()
            && self.extra.is_none()
            && self.step_start_time.is_none()
            && self.step_index.is_none()
            && self.app_execution_id.is_none()
    }
}

/// Parsed representation of a transfer target URI.
///
/// Extracted so that the string-prefix dispatch in `handle_blind_transfer` is
/// type-safe and unit-testable independently of `SipSession`.
#[derive(Debug, PartialEq)]
pub(crate) enum TransferTarget {
    Queue {
        name: String,
        return_app: Option<ReturnTargetSpec>,
        target_overrides: Vec<String>,
        overflow_overrides: Option<crate::call::app::QueueOverflowOverrides>,
    },
    Ivr {
        name: String,
        params: HashMap<String, String>,
    },
    RoutePoint {
        name: String,
        params: HashMap<String, String>,
    },
    Voicemail {
        extension: String,
    },
    Conference {
        id: String,
    },
    /// Realtime (AI voice) app started with a `[[realtime]]` preset name.
    Realtime {
        preset: String,
    },
    /// WebSocket + PCM real-time bridge.
    Bridge {
        endpoint: String,
        headers: HashMap<String, String>,
        sample_rate: u32,
        codec: String,
        timeout_ms: Option<u64>,
        /// App to return to when the bridge disconnects.
        return_app: Option<ReturnTargetSpec>,
        /// Originating IVR node context for DTMF trace reporting.
        trace_context: Option<BridgeTraceContext>,
    },
    /// B2BUA SIP call leg, optionally with return-app on B‑leg hangup.
    Sip {
        uri: String,
        return_app: Option<ReturnTargetSpec>,
        from_user: Option<String>,
    },
}

/// Stable type tag for the RWI `call_transferred.transfer_target_type` field,
/// derived from a parsed [`TransferTarget`]. Mirrors the vocabulary of
/// [`crate::call::transfer_target_kind`].
pub(crate) fn transfer_target_type_str(target: &TransferTarget) -> Option<&'static str> {
    match target {
        TransferTarget::Queue { .. } => Some("queue"),
        TransferTarget::Ivr { .. } => Some("ivr"),
        TransferTarget::RoutePoint { .. } => Some("route_point"),
        TransferTarget::Voicemail { .. } => Some("voicemail"),
        TransferTarget::Conference { .. } => Some("conference"),
        TransferTarget::Realtime { .. } => Some("realtime"),
        TransferTarget::Bridge { .. } => Some("bridge"),
        TransferTarget::Sip { .. } => Some("sip"),
    }
}

/// Route-table outcome for a blind-transfer B-leg target that is not a
/// registered contact. Extends the dial-or-forward semantics of
/// [`SipSession::route_originated_leg`] with the in-session application
/// hand-offs a blind transfer supports (queue / IVR / any routed app).
enum BlindTransferRoute {
    /// Forward rewrite or not handled — dial the (possibly rewritten) location.
    Dial(crate::call::Location, Option<crate::config::DialplanHints>),
    Queue {
        queue: crate::call::QueuePlan,
        hints: Option<crate::config::DialplanHints>,
    },
    Application {
        option: rsipstack::dialog::invitation::InviteOption,
        app_name: String,
        app_params: Option<serde_json::Value>,
        auto_answer: bool,
        hints: Option<crate::config::DialplanHints>,
    },
}

/// A routed IVR jump in flight: the route point resolved to a SIP forward
/// target while the executor advertised `_ivr_resume`, so the customer leg is
/// being anchored onto a freshly dialled `transfer-*` leg instead of falling
/// back to the IVR app. Completion/failure is owned by
/// [`SipSession::complete_routed_jump`] / [`SipSession::fail_routed_jump`].
pub(super) struct RoutedJump {
    route_point: String,
    params: HashMap<String, String>,
    preserve_on_failure: bool,
    hints: Option<crate::config::DialplanHints>,
}

/// Outcome of resolving a route point for a transfer: either an application
/// was started in-session, or the route resolved to a SIP forward target that
/// the caller should dial as a routed jump (see [`RoutedJump`]).
enum RoutePointHandoff {
    Application,
    Forward(
        rsipstack::dialog::invitation::InviteOption,
        Option<crate::config::DialplanHints>,
    ),
}

/// Parse a raw transfer target string into a typed `TransferTarget`.
///
/// Delegates prefix dispatch to [`TransferEndpoint::parse`] and enriches the
/// result with transfer‑specific data (queue query params, voip_bridge options).
/// Bare strings without a recognised prefix get `sip:` prepended.
pub(crate) fn parse_transfer_target(target: &str) -> TransferTarget {
    // 1. `bridge:` is too complex for TransferEndpoint – parse inline.
    if let Some(rest) = target
        .strip_prefix("bridge:")
        .or_else(|| target.strip_prefix("voip_bridge:"))
    {
        let raw = rest.trim();
        if !raw.is_empty() {
            let mut sample_rate = 8000u32;
            let mut codec = "pcm".to_string();
            let mut timeout_ms = None;
            let mut return_query: Vec<(&str, String)> = Vec::new();
            let mut headers = HashMap::new();
            let mut passthrough_params = Vec::new();
            let mut trace_context = BridgeTraceContext::default();

            if let Ok(uri) = raw.parse::<http::Uri>() {
                if let Some(query) = uri.query() {
                    for pair in query.split('&') {
                        if pair.is_empty() {
                            continue;
                        }
                        let mut parts = pair.splitn(2, '=');
                        let key = parts.next().unwrap_or("");
                        let value = parts.next().unwrap_or("");
                        let decoded_val = super::pct_decode_query(value);
                        match key {
                            k if k.starts_with("_hdr_") => {
                                let hdr_name = &k["_hdr_".len()..];
                                headers.insert(hdr_name.to_string(), decoded_val);
                            }
                            "samplerate" => {
                                sample_rate = value.parse().unwrap_or(8000);
                            }
                            "codec" => {
                                codec = value.to_string();
                            }
                            "timeout_ms" => {
                                timeout_ms = value.parse().ok();
                            }
                            "return_app" | "return_target" => {
                                return_query.push((key, decoded_val));
                            }
                            k if k.starts_with("return_") => {
                                return_query.push((k, decoded_val));
                            }
                            // Reserved: originating IVR node context injected
                            // by the step executor. Never forwarded to the
                            // bridge endpoint.
                            "_rst_step_id" => trace_context.step_id = Some(decoded_val),
                            "_rst_step_name" => trace_context.step_name = Some(decoded_val),
                            "_rst_step_start_time" => {
                                trace_context.step_start_time = Some(decoded_val)
                            }
                            "_rst_step_index" => {
                                trace_context.step_index = decoded_val.parse().ok()
                            }
                            "_rst_app_execution_id" => {
                                trace_context.app_execution_id = decoded_val.parse().ok()
                            }
                            "_rst_extra" => {
                                trace_context.extra = serde_json::from_str(&decoded_val).ok()
                            }
                            k if k.starts_with("_rst_") => {}
                            _ => passthrough_params.push(pair.to_string()),
                        }
                    }
                }
                let mut ep = String::new();
                if let Some(scheme) = uri.scheme_str() {
                    ep.push_str(scheme);
                    ep.push_str("://");
                }
                if let Some(auth) = uri.authority() {
                    ep.push_str(auth.as_str());
                }
                ep.push_str(uri.path());
                if !passthrough_params.is_empty() {
                    ep.push('?');
                    ep.push_str(&passthrough_params.join("&"));
                }
                trace_context.resumable = return_query
                    .iter()
                    .any(|(k, v)| *k == "return_ivr_resume" && v == "1");
                return TransferTarget::Bridge {
                    endpoint: ep,
                    headers,
                    sample_rate,
                    codec,
                    timeout_ms,
                    return_app: ReturnTargetSpec::from_query_pairs(
                        return_query.into_iter().map(|(k, v)| (k.as_ref(), v)),
                    ),
                    trace_context: if trace_context.is_empty() {
                        None
                    } else {
                        Some(trace_context)
                    },
                };
            }
        }
    }

    // 2. Delegate to the canonical prefix parser.
    if let Some(ep) = crate::call::TransferEndpoint::parse(target) {
        return match ep {
            // Queue: also extract query params (return_app, target overrides).
            crate::call::TransferEndpoint::Queue(mut raw_name) => {
                let query_str = raw_name.find('?').map(|pos| {
                    let qs = raw_name[pos + 1..].to_string();
                    raw_name.truncate(pos);
                    qs
                });
                let queue_name = raw_name.trim().to_string();
                if queue_name.is_empty() {
                    TransferTarget::Sip {
                        uri: format!("sip:{}", target),
                        return_app: None,
                        from_user: None,
                    }
                } else {
                    let mut return_query: Vec<(&str, String)> = Vec::new();
                    let mut target_overrides = Vec::new();
                    let mut overflow = crate::call::app::QueueOverflowOverrides::default();
                    if let Some(ref query) = query_str {
                        for pair in query.split('&') {
                            if pair.is_empty() {
                                continue;
                            }
                            let mut parts = pair.splitn(2, '=');
                            let key = parts.next().unwrap_or("");
                            let value = parts.next().unwrap_or("");
                            let decoded = super::pct_decode_query(value);
                            match key {
                                "target" => target_overrides.push(decoded),
                                "overflow_group" => {
                                    for g in decoded
                                        .split(',')
                                        .map(|s| s.trim())
                                        .filter(|s| !s.is_empty())
                                    {
                                        overflow.groups.push(g.to_string());
                                    }
                                }
                                "overflow_after" => {
                                    if let Ok(v) = decoded.trim().parse::<u64>() {
                                        overflow.threshold_secs = Some(v);
                                    }
                                }
                                "overflow_wait" => {
                                    if let Ok(v) = decoded.trim().parse::<u64>() {
                                        overflow.max_wait_secs = Some(v);
                                    }
                                }
                                "overflow_mode" => {
                                    overflow.mode = crate::call::app
                                        ::QueueOverflowOverrides::parse_escalation_mode(&decoded);
                                }
                                "return_app" | "return_target" => {
                                    return_query.push((key, decoded));
                                }
                                k if k.starts_with("return_") => {
                                    return_query.push((k, decoded));
                                }
                                k if k.starts_with("overflow") => {
                                    // Parse failures must be visible: an old
                                    // binary or a typo (`overflow_groups=` on a
                                    // URI that means `overflow_group=`) would
                                    // otherwise silently disable the overflow
                                    // behavior the caller explicitly asked for.
                                    warn!(
                                        key = %k,
                                        "Ignoring unrecognized queue overflow query param"
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                    TransferTarget::Queue {
                        name: queue_name,
                        return_app: ReturnTargetSpec::from_query_pairs(return_query.into_iter()),
                        target_overrides,
                        overflow_overrides: (!overflow.is_empty()).then_some(overflow),
                    }
                }
            }
            crate::call::TransferEndpoint::RoutePoint(raw_name) => {
                let (name, params) = parse_named_target(raw_name);
                TransferTarget::RoutePoint { name, params }
            }
            crate::call::TransferEndpoint::Ivr(raw_name) => {
                let (name, params) = parse_named_target(raw_name);
                TransferTarget::Ivr { name, params }
            }
            crate::call::TransferEndpoint::Voicemail(extension) => {
                TransferTarget::Voicemail { extension }
            }
            crate::call::TransferEndpoint::Conference(id) => TransferTarget::Conference { id },
            crate::call::TransferEndpoint::Realtime(preset) => TransferTarget::Realtime { preset },
            // Plain SIP/TEL URI – ensure at least the `sip:` scheme.
            // Also extract `return_app` / `return_target` / `return_*` query
            // params and strip them from the URI before it reaches the callee
            // INVITE.
            crate::call::TransferEndpoint::Uri(uri) => {
                let sip = if uri.starts_with("sip:") || uri.starts_with("tel:") {
                    uri
                } else {
                    format!("sip:{}", uri)
                };
                let mut return_query: Vec<(&str, String)> = Vec::new();
                let mut from_user = None;
                let clean_uri = if let Some(qpos) = sip.find('?') {
                    let base = &sip[..qpos];
                    let qs = &sip[qpos + 1..];
                    let mut kept = Vec::new();
                    for pair in qs.split('&') {
                        if pair.is_empty() {
                            continue;
                        }
                        let mut parts = pair.splitn(2, '=');
                        let key = parts.next().unwrap_or("");
                        let value = parts.next().unwrap_or("");
                        let decoded = super::pct_decode_query(value);
                        if key == "from_user" {
                            from_user = (!decoded.is_empty()).then_some(decoded);
                        } else if key == "return_app" || key == "return_target" {
                            return_query.push((key, decoded));
                        } else if key.starts_with("return_") {
                            return_query.push((key, decoded));
                        } else {
                            kept.push(pair);
                        }
                    }
                    if kept.is_empty() {
                        base.to_string()
                    } else {
                        format!("{}?{}", base, kept.join("&"))
                    }
                } else {
                    sip
                };
                TransferTarget::Sip {
                    uri: clean_uri,
                    return_app: ReturnTargetSpec::from_query_pairs(return_query.into_iter()),
                    from_user,
                }
            }
        };
    }

    // 3. Fallback (should not normally happen).
    TransferTarget::Sip {
        uri: format!("sip:{}", target),
        return_app: None,
        from_user: None,
    }
}

fn parse_named_target(mut raw_name: String) -> (String, HashMap<String, String>) {
    let query_str = raw_name.find('?').map(|pos| {
        let qs = raw_name[pos + 1..].to_string();
        raw_name.truncate(pos);
        qs
    });
    let name = raw_name.trim().to_string();
    let mut params = HashMap::new();
    if let Some(query) = query_str {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let mut parts = pair.splitn(2, '=');
            let key = parts.next().unwrap_or("");
            let value = parts.next().unwrap_or("");
            params.insert(key.to_string(), super::pct_decode_query(value));
        }
    }
    (name, params)
}

#[derive(Debug, thiserror::Error)]
#[error("B-leg transfer failed: {code} {message}")]
pub(super) struct BlindTransferDialError {
    pub code: u16,
    pub message: String,
}

/// Pure decision behind `SipSession::transfer_event_direction`: a
/// queue-routed main call (`DialplanFlow::Queue` — the call ENTERED the
/// business through a queue route) whose realm-based classification says
/// `outbound` is an inbound business call (registered caller dialing a
/// merchant DID with a foreign Request-URI host). The dialplan direction
/// is the same value the RWI meta was built from, so the explicit field
/// never disagrees with the stored meta unless the queue-route rule
/// applies. Outbound campaign legs never traverse the queue route entry
/// (their dialplan targets the customer directly), so they keep
/// `outbound`.
fn queue_routed_transfer_direction(
    direction: Option<&str>,
    entered_via_queue_route: bool,
) -> Option<String> {
    let direction = direction?;
    if direction == "outbound" && entered_via_queue_route {
        return Some("inbound".to_string());
    }
    Some(direction.to_string())
}

impl SipSession {
    pub(in crate::proxy) async fn handle_transfer(
        &mut self,
        leg_id: LegId,
        target: String,
        attended: bool,
        disposition: TransferDisposition,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
        headers: HashMap<String, String>,
        timeouts: crate::call::domain::TransferTimeouts,
    ) -> Result<()> {
        if disposition == TransferDisposition::AwaitResult {
            self.meta.pending_transfer = Some(
                crate::proxy::proxy_call::call_meta::PendingTransfer::new(timeouts),
            );
            self.meta.pending_transfer_outcome =
                Some(crate::call::domain::TransferOutcome::NotConnected);
        }

        let has_timeouts = timeouts.connect_timeout_ms.is_some() || timeouts.max_duration_ms.is_some();
        if has_timeouts && !matches!(parse_transfer_target(&target), TransferTarget::Sip { .. }) {
            return Err(anyhow!("Transfer deadlines require a SIP target"));
        }

        let result = self
            .handle_transfer_inner(
                leg_id,
                target,
                attended,
                disposition,
                callee_state_rx,
                headers,
            )
            .await;
        if disposition == TransferDisposition::AwaitResult {
            if result.is_err() {
                // Refine the pre-seeded NotConnected using any SIP status the
                // inner path already stamped, or parse it from the error text.
                if matches!(
                    self.meta.pending_transfer_outcome,
                    Some(crate::call::domain::TransferOutcome::NotConnected) | None
                ) {
                    if let Err(ref err) = result {
                        self.meta.pending_transfer_outcome =
                            Some(crate::call::domain::TransferOutcome::from_error_message(
                                &err.to_string(),
                            ));
                    }
                }
                self.deliver_pending_transfer_result();
            } else {
                if let Some(pending) = self.meta.pending_transfer.as_mut() {
                    pending.outcome = crate::call::domain::TransferOutcome::TargetEnded;
                    pending.deadline = pending.timeouts.max_duration_ms.map(|ms| {
                        tokio::time::Instant::now() + std::time::Duration::from_millis(ms.get())
                    });
                }
                self.meta.pending_transfer_outcome =
                    Some(crate::call::domain::TransferOutcome::TargetEnded);
            }
        }
        result
    }

    /// Resolve the active callee for transfer and media commands.
    pub(super) fn resolve_transfer_leg(&self) -> LegId {
        let leg_id = LegId::from("callee");
        // The selected pair survives hold even while RTP forwarding is detached.
        // Resolve through legs rather than historical callee metadata.
        if self.bridge.legs.len() == 2 && self.bridge.contains_leg(&LegId::from("caller")) {
            if let Some(peer) = self.bridge.legs.iter().find(|id| id.as_str() != "caller"
                && self.legs.get(id).is_some_and(|leg| matches!(leg.state, LegState::Connected | LegState::Hold))) {
                return peer.clone();
            }
        }
        // A consultation/dial target can be selected before the original
        // agent is released; it is not yet the transfer source.
        if let Some(selected) = self.bridge.legs.iter().find(|id| !matches!(id.as_str(), "caller" | "consult")
            && self.legs.get(id).is_some_and(|leg| leg.source_leg.is_none()
                && matches!(leg.state, LegState::Connected | LegState::Hold))) {
            return selected.clone();
        }
        if self
            .legs
            .get(&leg_id)
            .is_some_and(|leg| matches!(leg.state, LegState::Connected | LegState::Hold))
        {
            return leg_id;
        }
        let connected: Vec<LegId> = self
            .legs
            .iter()
            .filter(|(id, leg)| {
                !matches!(id.as_str(), "caller" | "consult") && leg.source_leg.is_none() && matches!(leg.state, LegState::Connected | LegState::Hold)
            })
            .map(|(id, _)| id.clone())
            .collect();
        if connected.len() == 1 {
            connected.into_iter().next().unwrap_or(leg_id)
        } else {
            leg_id
        }
    }

    /// Resolve the CC **agent** leg for a customer-anchored transfer (the
    /// transferor to release). Prefers the CC-served agent — `resolved_agent_id`
    /// (queue dispatch / originate) or the hook-published `agent_id` extension
    /// — matched to the active callee (the classic inbound shape) or to a leg
    /// stamped with that identity. Falls back to a single agent-stamped leg
    /// (agent-DIALED call: `stamp_caller_agent_identity` marks the caller),
    /// then to the active callee. `None` when no agent leg can be identified.
    pub(super) fn resolve_cc_agent_leg(
        &self,
        operator_agent: Option<&str>,
        operator_leg_hint: Option<&str>,
    ) -> Option<LegId> {
        // Diagnosability (tier3 api_blind full-load forensics): the resolved
        // transferor depends on per-leg stamps that land at different edges
        // under load — snapshot the inputs whenever a customer-anchored
        // transfer resolves.
        let snap = |id: &LegId| {
            self.legs.get(id).map(|leg| {
                (
                    leg.agent_id.clone().unwrap_or_default(),
                    leg.purpose
                        .as_ref()
                        .map(|p| format!("{p:?}"))
                        .unwrap_or_default(),
                )
            })
        };
        debug!(
            session_id = %self.id,
            direction = %self.context.dialplan.direction,
            queue = ?self.meta.queue_name,
            pinned = ?self.pinned_agent_id(),
            caller = ?snap(&LegId::from("caller")),
            callee = ?snap(&LegId::from("callee")),
            "resolve_cc_agent_leg: state"
        );
        let callee = LegId::from("callee");
        // The CALLER leg is the CUSTOMER side of a SERVED call: the call
        // carries separate served-agent attribution — a queue context, or
        // the callee leg stamped with a DIFFERENT agent than the caller.
        // The REST transfer's `operator_leg_hint` carries the CALL's id, and
        // that id is the caller dialog's Call-ID, so the hint would
        // otherwise pin the customer leg as the "agent leg": the
        // transfer_source then attributed the transfer to the customer's
        // caller stamp and the release targeted the wrong leg (tier3
        // transfer_events_via_webhook: agent_id=1001/customer instead of
        // 1002/served agent).
        //
        // When the callee side carries NO separate attribution, the caller
        // is the only agent on the call — the dialing agent — and the hint
        // must resolve it. This shape includes an inbound-signaled session
        // whose DIRECTION CLASSIFICATION RACED: the agent-dialed internal
        // call classified Inbound when the callee's realm/locator lookup
        // missed under load (tier3 api_blind_transfer_to_ivr_outbound solo
        // vs full-load runs of the same session shape: direction internal
        // x14 vs inbound x15; owns_originating_seat then stamps no purpose
        // on the caller, and the dialing agent's stamp lands on BOTH legs —
        // so direction/purpose are NOT reliable discriminators here, the
        // callee's separate attribution is).
        let queue_served = self.meta.queue_name.is_some();
        let caller_is_customer_side = queue_served
            || {
                let callee_agent = self
                    .legs
                    .get(&LegId::from("callee"))
                    .and_then(|c| c.agent_id.as_deref());
                let caller_agent = self
                    .legs
                    .get(&LegId::from("caller"))
                    .and_then(|l| l.agent_id.as_deref());
                match callee_agent {
                    // No served attribution on the callee: the caller is the
                    // only/owning agent (agent-dialed shape).
                    None => false,
                    // Callee attributed: customer side unless it is the very
                    // same dialing agent's stamp reaching both legs.
                    Some(a) => caller_agent != Some(a),
                }
            };
        // Priority 0 — the operation NAMES its leg: the CTI request's
        // `call_id` is the operator's own dialog Call-ID (the agent's leg is
        // the one the client is on). Exact match only; the `-r{n}` sibling
        // scheme keeps every leg's dialog id unique.
        if let Some(hint) = operator_leg_hint
            && !hint.is_empty()
        {
            // Collect EVERY match: on sessions whose dialogs share the call
            // id (the PBX's outbound dialog reuses the session id), the hint
            // matches BOTH the caller and the callee dialogs — HashMap order
            // then decides 50/50 which leg "the operator named", which is no
            // decision at all (tier3 api_blind_transfer_to_ivr_outbound was
            // exactly this coin flip: solo runs drew the caller, full-load
            // runs drew the callee and inverted the parties). An ambiguous
            // hint is not identifying — the identity-based priorities below
            // decide; a single match is.
            let matched: Vec<LegId> = self
                .legs
                .iter()
                .filter(|(id, _)| {
                    id.as_str() == hint
                        || self
                            .legs
                            .get_dialog(id)
                            .is_some_and(|dialog| dialog.id().call_id == hint)
                })
                .map(|(id, _)| id.clone())
                .collect();
            if let [id] = matched.as_slice() {
                if !(caller_is_customer_side && id.as_str() == "caller") {
                    return Some(id.clone());
                }
                // Customer-side caller: fall through to the identity-based
                // priorities below (the operator-identity match and the
                // served agent resolve the transferor for the served shape).
            }
        }
        let callee_live = self
            .legs
            .get(&callee)
            .is_some_and(|leg| matches!(leg.state, LegState::Connected | LegState::Hold));
        // Priority 0 — the OPERATOR of the current request: the transferor is
        // the leg that agent's own client operates on. Identity match (leg
        // stamp, original party, dial endpoint), never positional roles: an
        // A2A session's CC attribution may name the callee, and the agent on
        // an agent-dialed call IS the caller.
        if let Some(operator) = operator_agent
            && let Some((id, _)) = self
                .legs
                .iter()
                .find(|(id, leg)| {
                    leg.agent_id.as_deref() == Some(operator)
                        || leg
                            .endpoint
                            .as_deref()
                            .and_then(Self::uri_user_part)
                            .is_some_and(|user| user == operator)
                        || (id.as_str() == "caller"
                            && Self::uri_user_part(&self.context.original_caller)
                                .is_some_and(|user| user == operator))
                        || (id.as_str() == "callee"
                            && Self::uri_user_part(&self.context.original_callee)
                                .is_some_and(|user| user == operator))
                })
        {
            return Some(id.clone());
        }
        let served = self
            .pinned_agent_id()
            .or_else(|| self.session_ext_get("agent_id"));
        // The same customer-side invariant as the hint branch above (production
        // 2026-11-15 SELF-DISPATCH: 1003 dialed *81support and ACD handed the
        // call BACK to 1003, whose device is a support agent — the LegConnected
        // endpoint stamp pins agent_id on that customer leg, which used to make
        // the served-agent match release THE CUSTOMER on single-step transfer,
        // dropping the whole call). Internal A2A calls are covered too: the
        // attribution contract leaves them to the callee/served side.
        if let Some(agent_id) = served {
            if let Some((id, _)) = self.legs.iter().find(|(id, leg)| {
                !(caller_is_customer_side && id.as_str() == "caller")
                    && leg.agent_id.as_deref() == Some(agent_id.as_str())
            }) {
                return Some(id.clone());
            }
            // The served agent's OWN dialog (agent-DIALED call): the caller
            // leg carries the agent's AOR as its endpoint and usually has no
            // `agent_id` stamp (the stamp happens on the callee answer path,
            // which belongs to the customer here). Resolve by endpoint
            // identity BEFORE the callee fallback — otherwise the customer's
            // leg is mistaken for the agent leg and a blind transfer releases
            // the customer instead of the transferor (production 2026-11-14
            // outbound-direction single-step transfer: customer torn down, the
            // agent stayed bridged to the target).
            if let Some((id, _)) = self.legs.iter().find(|(id, leg)| {
                !(caller_is_customer_side && id.as_str() == "caller")
                    && leg
                        .endpoint
                        .as_deref()
                        .and_then(Self::uri_user_part)
                        .is_some_and(|user| user == agent_id.as_str())
            }) {
                return Some(id.clone());
            }
            // The served agent IS the active callee (classic inbound / queue).
            if callee_live {
                return Some(callee);
            }
        }
        // A single leg stamped with an agent identity (agent-DIALED call).
        let mut agent_legs = self
            .legs
            .iter()
            .filter(|(id, leg)| {
                !(caller_is_customer_side && id.as_str() == "caller")
                    && leg.agent_id.is_some()
            })
            .map(|(id, _)| id.clone());
        let first = agent_legs.next();
        if first.is_some() && agent_legs.next().is_none() {
            return first;
        }
        // Ambiguous or unstamped — fall back to the active callee.
        callee_live.then_some(callee)
    }

    /// The CUSTOMER leg (the party that keeps talking) for a customer-anchored
    /// transfer: **the transferor's CURRENT bridge peer** — the operation acts
    /// on the live bridge pair, never on positional slots. Positional
    /// caller/callee roles invert the parties on agent-dialed calls (the agent
    /// IS the caller there), so they are only a last-resort fallback when no
    /// bridge is armed.
    ///
    /// The peer must be a LIVE party (Connected/Hold): a slot-only or
    /// not-yet-established entry is nobody to hand off. The consult-into-queue
    /// shape (prd 1105) used to slip through here — an agent dials a feature
    /// code with a dead `callee` slot present, the resolver returned it, and
    /// the role-aware intercept retired the agent, leaving the queue app
    /// running with no live party (playback died on "answered caller has no
    /// media peer").
    pub(super) fn resolve_cc_customer_leg(&self, agent_leg: &LegId) -> Option<LegId> {
        let live = |id: &LegId| {
            self.legs.get(id).is_some_and(|leg| {
                matches!(leg.state, LegState::Connected | LegState::Hold)
            })
        };
        // 1) The transferor's bridge peer — the party it is actually talking
        // to right now (both directions resolve the same way: caller-slot
        // agent on agent-dialed calls, callee-slot / dynamic agent on
        // queue-dispatched ones).
        if self.bridge.legs.len() == 2 && self.bridge.contains_leg(agent_leg) {
            if let Some(peer) = self
                .bridge
                .legs
                .iter()
                .find(|id| id.as_str() != agent_leg.as_str() && live(id))
            {
                return Some(peer.clone());
            }
        }
        // 2) Virtual transferor (single-leg originate): an RWI originate is a
        // ONE-leg outbound call — the originator (agent) has no dialog of its
        // own; the only live leg IS the customer dialog occupying the caller
        // slot. The customer-anchored transfer dials the target anchored on
        // that leg; the transferor releases presence only (no BYE — see the
        // `agent_leg == customer_leg` guards at the release sites). The
        // endpoint-based callee gate keeps every shape that actually dialed a
        // callee (device-dialed calls, even pre-answer) on the old
        // resolution — there the caller slot is the agent's dialog, not the
        // customer's.
        let caller = LegId::from("caller");
        let callee = LegId::from("callee");
        if agent_leg == &caller && self.virtual_transferor_session(agent_leg) && live(&caller) {
            return Some(caller);
        }
        // 3) Positional fallback only when no bridge is armed (the transfer
        // arrived between bridge re-configurations). Classic inbound keeps
        // working (customer == caller); agent-dialed calls reach here only in
        // the degenerate no-bridge window.
        if agent_leg == &caller || agent_leg == &callee {
            let customer = if agent_leg == &caller { callee } else { caller };
            return live(&customer).then_some(customer);
        }
        None
    }

    /// Role-aware blind-transfer intercept for CC-attributed sessions.
    ///
    /// Invariant (standard REFER semantics): the TRANSFEROR exits, and the
    /// transferor's bridge PEER is handed to the target. "Customer" is not a
    /// concept of its own here — it is exactly the transferor's peer: the
    /// agent's peer on agent-DIALED (outbound) calls, the queue customer on
    /// inbound ones. The legacy B2BUA path below instead anchors on the
    /// `caller` SLOT (replaces the caller's peer, re-INVITEs the caller),
    /// which only coincides with that invariant when the caller happens to
    /// be the transferor's peer — and inverts the parties on agent-dialed
    /// calls.
    ///
    /// When the session carries CC attribution, every blind
    /// `CallCommand::Transfer` means "the agent transferor exits, its peer
    /// is handed to the target", whatever positional `leg_id` the emitter
    /// passed (RWI hard-codes `"caller"`, the console adapter `"callee"` —
    /// after the `resolve_transfer_leg` remap the original intent is
    /// unrecoverable, so the decision must be role-based). The transferor is
    /// resolved by role (`resolve_cc_agent_leg`), never by slot name.
    ///
    /// `None` = the session shape does not call for it (no CC attribution,
    /// or unresolvable legs): the caller falls through to the legacy path
    /// untouched, so non-CC sessions keep their existing behavior.
    async fn peer_handoff_transfer_if_attributed(
        &mut self,
        target: &str,
        headers: &HashMap<String, String>,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
    ) -> Option<Result<()>> {
        let attributed = self.pinned_agent_id().is_some()
            || self.session_ext_get("agent_id").is_some()
            || self.legs.iter().any(|(_, leg)| leg.agent_id.is_some());
        if !attributed {
            return None;
        }
        // The transferor: the CC-attributed AGENT leg, regardless of which
        // slot it occupies (caller on agent-dialed calls, callee/dynamic on
        // queue-dispatched ones).
        let agent_leg = self.resolve_cc_agent_leg(None, None)?;
        if !self
            .legs
            .get(&agent_leg)
            .is_some_and(|leg| matches!(leg.state, LegState::Connected | LegState::Hold))
        {
            return None;
        }
        // The peer-handoff invariant is a hand-off to a DIALOG destination:
        // the agent exits, its live peer is re-anchored on the SIP target.
        // Application-scheme targets (`queue:` / `voicemail:` / `toivr:` /
        // `ivr:` / conference / realtime presets) have their own machinery —
        // the call itself continues INTO the app. Intercepting those
        // hijacked app-driven hand-offs into the transfer machinery: an IVR
        // caller that merely carries an agent stamp (the device username is
        // a registered agent) was "released" as a virtual transferor when
        // the IVR handed the call to a queue, the dispatch inherited
        // `ctx.transferred=true`, and the CSAT survey gate then treated the
        // served agent's later exit as a transfer-initiator exit — the
        // survey never started (tier3 test_csat_survey_score_persisted:
        // csat_score=None).
        if !matches!(
            crate::call::TransferEndpoint::parse(target),
            Some(crate::call::TransferEndpoint::Uri(_))
        ) {
            return None;
        }
        // The transferee: the transferor's bridge peer (`resolve_cc_customer_leg`
        // is that computation — the CC API's historical name for it).
        if self.resolve_cc_customer_leg(&agent_leg).is_none() {
            return None;
        }
        info!(session_id = %self.id, %agent_leg,
            "blind transfer: role-aware intercept — transferor (agent) exits, its peer is handed to the target");
        let result = self
            .run_customer_blind_transfer(
                agent_leg,
                target.to_string(),
                headers.clone(),
                false,
                callee_state_rx,
            )
            .await;
        Some(if result.success {
            Ok(())
        } else {
            Err(anyhow!(
                result
                    .message
                    .unwrap_or_else(|| "peer-handoff transfer failed".to_string())
            ))
        })
    }

    /// Blind transfer with the transferor's PEER kept on the call, shared by
    /// the CC API (`CallCommand::BlindTransferCustomer`) and the role-aware
    /// intercept ([`Self::peer_handoff_transfer_if_attributed`]). The
    /// transferor (`agent_leg`) is released; the target is handed the peer's
    /// dialog in-session (app targets) or dialed as an independent leg
    /// anchored on the peer (SIP targets). Body moved verbatim from the
    /// `BlindTransferCustomer` command arm.
    pub(super) async fn run_customer_blind_transfer(
        &mut self,
        agent_leg: LegId,
        target: String,
        headers: HashMap<String, String>,
        application_only: bool,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
    ) -> crate::call::runtime::CommandResult {
        // Feature-code targets (`*82<ivr>` / `*81<sg>` / `*83<room>`)
        // resolve through the quick-route resolver exactly like the
        // SIP REFER path (`resolve_refer_app_target`), so the API and
        // the softphone share one target vocabulary.
        let target = {
            let raw = target.trim();
            let user = raw
                .split('@')
                .next()
                .unwrap_or(raw)
                .trim_start_matches("sip:")
                .trim_start_matches("tel:")
                .trim()
                .to_string();
            if user.is_empty() {
                target
            } else if let Some(resolver) = self.server.quick_route_resolver.as_ref() {
                resolver.resolve_quick_target(&user).await.unwrap_or(target)
            } else {
                target
            }
        };
        info!(session_id = %self.id, target = %target, application_only,
            "Customer blind transfer requested");
        let mut target = target;
        let mut prepared_route = None;
        let route_enabled = self.route_originated_enabled();
        // An application-only transfer (CC API "hand the customer to
        // an application") resolves Application routes even when
        // `route_originated_calls` is off — that flag governs routing
        // of originated calls and plain transfer dialing, not the
        // explicit application handoff (e2e: http transfer to a
        // survey IVR must match its route rule with routing off).
        let route_lookup_enabled = route_enabled || application_only;
        if route_lookup_enabled
            && let TransferTarget::Sip { uri, .. } = parse_transfer_target(&target)
        {
            let target_uri = match rsipstack::sip::Uri::try_from(
                crate::call::build_sip_uri(
                    &uri,
                    &self.server.proxy_config.load().select_realm(""),
                )
                .as_str(),
            ) {
                Ok(uri) => uri,
                Err(error) => {
                    return crate::call::runtime::CommandResult::failure(error.to_string())
                }
            };
            let user = target_uri
                .user()
                .map(|user| user.to_string())
                .unwrap_or_default();
            let caller = match self.context.dialplan.caller.as_ref() {
                Some(caller) => caller,
                None => {
                    return crate::call::runtime::CommandResult::failure(
                        "Transfer has no caller identity".to_string(),
                    )
                }
            };
            let context = self
                .transfer_app_route_context(&user, HashMap::new(), &headers)
                .await;
            let carried = context
                .sip_headers
                .iter()
                .map(|(name, value)| {
                    rsipstack::sip::Header::Other(name.clone(), value.clone())
                })
                .collect::<Vec<_>>();
            let routed = match self
                .resolve_route_point(&target_uri.to_string(), caller, Some(carried))
                .await
            {
                Ok(route) => route,
                Err(error) => {
                    return crate::call::runtime::CommandResult::failure(error.to_string())
                }
            };
            match routed {
                Some(route @ crate::config::RouteResult::Application { .. }) => {
                    if let Some(agent) = Self::refer_target_cc_agent(&self.server, &user).await
                    {
                        target = format!(
                            "queue:agent:{agent}?refer_to={}",
                            urlencoding::encode(&user)
                        );
                        if let crate::config::RouteResult::Application {
                            app_params, ..
                        } = &route
                        {
                            if let Some(ivr) = app_params
                                .as_ref()
                                .and_then(|params| params.get("file"))
                                .and_then(|file| file.as_str())
                                .and_then(Self::ivr_display_name)
                            {
                                target.push_str(&format!(
                                    "&return_app=ivr&return_target={}",
                                    urlencoding::encode(&ivr)
                                ));
                            }
                        }
                    } else {
                        target =
                            format!("toivr:{user}?refer_to={}", urlencoding::encode(&user));
                        prepared_route = Some(route);
                    }
                }
                Some(crate::config::RouteResult::Queue { queue, .. }) => {
                    target = format!(
                        "queue:{}?refer_to={}",
                        queue.queue_name,
                        urlencoding::encode(&user)
                    );
                }
                Some(crate::config::RouteResult::Abort(code, reason)) => {
                    return crate::call::runtime::CommandResult::failure_with_kind(
                        format!(
                            "Transfer route rejected: {} {}",
                            code.code(),
                            reason.unwrap_or_default()
                        ),
                        crate::call::runtime::CommandFailureKind::InvalidTarget,
                    );
                }
                Some(route @ crate::config::RouteResult::Forward(..)) => {
                    prepared_route = Some(route);
                }
                _ if application_only => {
                    return crate::call::runtime::CommandResult::failure_with_kind(
                        "Unresolvable or external transfer target",
                        crate::call::runtime::CommandFailureKind::InvalidTarget,
                    );
                }
                _ => {}
            }
        }
        if application_only
            && !route_enabled
            && matches!(
                parse_transfer_target(&target),
                TransferTarget::Sip { .. }
            )
        {
            // This route will not run; release only its policy reservation,
            // leaving the original call's concurrency holds intact.
            if let Some(crate::config::RouteResult::Forward(targets)) = prepared_route.take()
                && let Some(hints) = targets.first().and_then(|t| t.hints.as_ref())
                && let Some(limiter) = self.server.frequency_limiter.as_ref()
            {
                crate::call::policy::PolicyGuard::release_concurrency_holds(
                    &hints.concurrency_holds,
                    limiter.as_ref(),
                )
                .await;
            }
            return crate::call::runtime::CommandResult::failure_with_kind(
                "Unresolvable or external transfer target",
                crate::call::runtime::CommandFailureKind::InvalidTarget,
            );
        }
        // Application successor (IVR / queue / route point / …): hand
        // the call over IN-SESSION. The transferor is the agent leg, so
        // `handle_blind_transfer` redirects the successor to the
        // customer (`app_media_leg`).
        if !matches!(
            parse_transfer_target(&target),
            TransferTarget::Sip { .. }
        ) {
            let result = self
                .handle_blind_transfer_with_route(
                    agent_leg.clone(),
                    target,
                    TransferDisposition::PreserveOnFailure,
                    callee_state_rx,
                    headers,
                    prepared_route,
                )
                .await;
            return match result {
                Ok(()) => {
                    // A routed IVR jump releases the transferor only after the
                    // jump actually answers (complete_routed_jump owns it) —
                    // a dial failure must leave the agent in place.
                    if !self
                        .pending_customer_transfer_release
                        .as_ref()
                        .is_some_and(|pending| pending.routed_jump.is_some())
                    {
                        self.release_api_transfer_agent_leg(&agent_leg).await;
                    }
                    crate::call::runtime::CommandResult::success()
                }
                Err(e) => crate::call::runtime::CommandResult::failure(e.to_string()),
            };
        }

        // SIP target: dial an INDEPENDENT leg anchored on the customer —
        // the B2BUA re-dial path (`handle_blind_transfer`) swaps the
        // `callee` slot and re-INVITEs the caller, which inverts the
        // customer/agent roles on agent-dialed calls and rejects the
        // plain-sipbot caller. The dedicated path also routes the
        // target through `route_transfer_target_leg`, so route-table
        // queue/application results hand off in-session exactly like
        // the SIP REFER path instead of dumb-dialling.
        let Some(customer_leg) = self.resolve_cc_customer_leg(&agent_leg) else {
            return crate::call::runtime::CommandResult::failure(
                "No customer leg for a customer-anchored transfer".to_string(),
            );
        };
        match self
            .handle_customer_blind_transfer_sip(
                &agent_leg,
                &customer_leg,
                &target,
                &headers,
                prepared_route,
            )
            .await
        {
            Ok(()) => crate::call::runtime::CommandResult::success(),
            Err(error) => crate::call::runtime::CommandResult::failure(error.to_string()),
        }
    }

    /// Main call direction for the transfer event family. The CCF maps the
    /// transfer release (65) callType from this field, so it must carry the
    /// main call's business flow rather than the realm-based dispatch
    /// classification: a call that entered through a queue route
    /// (`DialplanFlow::Queue`) is an inbound business call even when the
    /// dialplan recorded `outbound` (registered caller dialing a DID whose
    /// Request-URI host is outside the realm — app customers dialing a
    /// merchant number). Agent-initiated consult dials into a queue are
    /// separate sessions and never emit transfer events through here.
    pub(super) fn transfer_event_direction(&self) -> Option<String> {
        queue_routed_transfer_direction(
            Some(self.context.dialplan.direction.to_string()).as_deref(),
            matches!(self.context.dialplan.flow, crate::call::DialplanFlow::Queue { .. }),
        )
    }

    async fn handle_transfer_inner(
        &mut self,
        leg_id: LegId,
        target: String,
        attended: bool,
        disposition: TransferDisposition,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
        headers: HashMap<String, String>,
    ) -> Result<()> {
        // Role-aware intercept (standard REFER semantics): the transferor
        // (the CC-attributed agent leg, whatever slot it occupies) exits,
        // and the transferor's bridge PEER is handed to the target. The
        // legacy path below anchors on the `caller` slot instead and
        // inverts the parties on agent-dialed calls — see
        // [`Self::peer_handoff_transfer_if_attributed`]. Non-CC sessions
        // and unresolvable shapes fall through untouched. SIP REFER already
        // carries the actual dialog source; only API hints need inference.
        // `AwaitResult` keeps the legacy outcome-channel semantics.
        if !attended
            && !matches!(disposition, TransferDisposition::AwaitResult | TransferDisposition::Refer)
            && let Some(result) = self
                .peer_handoff_transfer_if_attributed(&target, &headers, callee_state_rx)
                .await
        {
            return result;
        }
        let leg_id = if disposition != TransferDisposition::Refer && leg_id.as_str() == "callee" {
            self.resolve_transfer_leg()
        } else {
            leg_id
        };
        let leg = self.require_leg(&leg_id)?;
        if !matches!(leg.state, LegState::Connected | LegState::Hold) {
            return Err(anyhow!(
                "Cannot transfer leg {}: invalid state {:?}",
                leg_id,
                leg.state
            ));
        }

        if attended {
            if !target.is_empty() {
                self.handle_replace_transfer(leg_id, target, callee_state_rx)
                    .await?;
            } else {
                self.update_leg_state(&leg_id, LegState::Hold);
                info!(session_id = %self.id,
                    "Attended transfer initiated - consultation call should be created externally"
                );
            }
        } else {
            self.handle_blind_transfer(leg_id, target, disposition, callee_state_rx, headers)
                .await?;
        }

        Ok(())
    }

    /// Blind transfer: suppress the RTP-inactivity watchdog for the transfer
    /// window, then delegate to [`Self::handle_blind_transfer_inner`]. The
    /// watchdog is re-armed when the new leg answers (see
    /// `prepare_caller_answer_from_callee_sdp` / `accept_call`) or, on failure,
    /// restored immediately here.
    ///
    /// On success with an in-session application target (queue / IVR /
    /// route-point / voicemail / conference / bridge) this is also where the
    /// `call_transferred` RWI event is emitted — the SIP target branches emit
    /// their own on dial/REFER success — annotated with the flow origin
    /// captured by [`Self::transfer_source_snapshot`].
    pub(super) async fn handle_blind_transfer(
        &mut self,
        leg_id: LegId,
        target: String,
        disposition: TransferDisposition,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
        headers: HashMap<String, String>,
    ) -> Result<()> {
        self.handle_blind_transfer_with_route(
            leg_id,
            target,
            disposition,
            callee_state_rx,
            headers,
            None,
        )
        .await
    }

    pub(super) async fn handle_blind_transfer_with_route(
        &mut self,
        leg_id: LegId,
        target: String,
        disposition: TransferDisposition,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
        headers: HashMap<String, String>,
        prepared_route: Option<crate::config::RouteResult>,
    ) -> Result<()> {
        let previous_media_leg = self.app_media_leg.read().clone();
        self.meta.transfer_in_progress = true;
        self.sync_rtp_timeout_pause();

        // Capture the flow origin BEFORE the transfer mutates the session
        // (app swap / queue exit), stash it on the RWI call meta so
        // transfer-outcome emitters that live outside the session (REFER
        // NOTIFY listener, attended completion) can enrich their events, and
        // keep a copy for the in-session emission below.
        let transfer_source = self.transfer_source_snapshot(&leg_id).await;
        self.stash_transfer_source(transfer_source.clone());

        let parsed_target = parse_transfer_target(&target);
        // SIP targets emit their own events on dial / REFER success, and
        // bridge targets report through the REFER-NOTIFY channel
        // (`emit_refer_event` → TransferController).
        let emits_own_event = matches!(
            &parsed_target,
            TransferTarget::Sip { .. } | TransferTarget::Bridge { .. }
        );
        let target_type = transfer_target_type_str(&parsed_target).map(String::from);
        let target_for_event = match &parsed_target {
            TransferTarget::RoutePoint { name, .. } => format!("toivr:{name}"),
            _ => {
                // Canonical event form: a bare extension target (`"1003"`) is
                // reported as `sip:1003` — URI-shaped like the B2BUA dial path.
                let t = target.trim();
                if target_type.as_deref() == Some("sip")
                    && !t.contains('@')
                    && !t.starts_with("sip:")
                    && !t.starts_with("sips:")
                {
                    format!("sip:{t}")
                } else {
                    target.clone()
                }
            }
        };

        let result = self
            .handle_blind_transfer_inner(
                leg_id.clone(),
                target,
                disposition,
                callee_state_rx,
                headers,
                prepared_route,
            )
            .await;

        if result.is_err() {
            *self.app_media_leg.write() = previous_media_leg.clone();
            // Transfer failed — the existing bridge stays up, so normal
            // (non-suppressed) monitoring resumes.
            self.meta.transfer_in_progress = false;
            // The customer stays with the original agent, so CSAT is not
            // suppressed either.
            self.meta.transferred = false;
            self.sync_rtp_timeout_pause();
        } else if !emits_own_event {
            // Application-side targets swap the flow in-session and never hit
            // the SIP dial paths that emit their own events — emit here so
            // consumers see the hand-off in the event stream. A missing
            // transfer_source is synthesized centrally by the RWI gateway
            // enrichment (agent attribution from CallMeta).
            let transfer = crate::rwi::CallTransferred {
                call_id: self.context.session_id.to_string(),
                transfer_target: Some(target_for_event),
                transfer_target_type: target_type,
                transfer_source,
                direction: self.transfer_event_direction(),
            };
            if let Some(seat_transfer_release) = self.commit_seat_transfer(&leg_id, &transfer) {
                self.emit_typed_rwi_event(&crate::rwi::event::SeatTransferDispatched {
                    transfer,
                    seat_transfer_release,
                });
            } else {
                self.emit_typed_rwi_event(&transfer);
            }
        }
        if result.is_ok() {
            let customer_leg = self.app_media_leg.read().clone();
            if customer_leg != previous_media_leg {
                if let Some(leg) = customer_leg {
                    if let Some(task) = self.spawn_leg_dtmf_forwarder(&leg) {
                        self.legs.push_task(leg.clone(), task);
                    }
                    if let Some(task) = self.spawn_leg_ingress_stall_forwarder(&leg) {
                        self.legs.push_task(leg, task);
                    }
                }
            }
        }
        result
    }

    /// Snapshot where the call is flowing from at transfer time: the IVR (and
    /// node) currently driving the session, the queue the call was served by,
    /// or the transferring agent. `None` when nothing meaningful can be
    /// attributed (bare session without app/queue/agent context).
    pub(super) async fn transfer_source_snapshot(
        &self,
        transferor_leg: &LegId,
    ) -> Option<crate::rwi::TransferSource> {
        // SIP legs carry their own identity. Keep the existing fallback for
        // API-created calls whose originating leg predates agent attribution.
        let agent_id = self.legs.get(transferor_leg).and_then(|leg| leg.agent_id.clone())
            .or_else(|| self.pinned_agent_id())
            .or_else(|| self.legs.get(transferor_leg).and_then(|leg| leg.endpoint.as_deref())
                .and_then(crate::models::call_record::extract_sip_username))
            .or_else(|| self.meta.connected_callee.as_deref()
                .and_then(crate::models::call_record::extract_sip_username));
        let agent_name = if agent_id.is_some() && agent_id == self.pinned_agent_id() {
            self.session_ext_get("agent_name")
        } else { None };

        // An actively running IVR is authoritative. A remembered IVR short
        // code is only historical metadata after the call has moved on.
        let ivr_name = self.session_ext_get("ivr");
        if self.app_runtime.current_app().as_deref() == Some("ivr") {
            return Some(crate::rwi::TransferSource {
                source_type: "ivr".to_string(),
                name: ivr_name.clone(),
                ivr_node_id: self.session_ext_get("ivr_node"),
                agent_id,
                agent_name,
            });
        }

        // Queue-served call: the customer was talking to a queue agent.
        if let Some(queue_name) = self.meta.queue_name.clone() {
            return Some(crate::rwi::TransferSource {
                source_type: "queue".to_string(),
                name: Some(queue_name),
                ivr_node_id: None,
                agent_id,
                agent_name,
            });
        }

        // No flow context — attribute to the transferring party when known.
        if let Some(agent) = agent_id {
            return Some(crate::rwi::TransferSource {
                source_type: "agent".to_string(),
                name: None,
                ivr_node_id: None,
                agent_id: Some(agent),
                agent_name,
            });
        }
        if ivr_name.is_some() {
            return Some(crate::rwi::TransferSource {
                source_type: "ivr".to_string(),
                name: ivr_name,
                ivr_node_id: self.session_ext_get("ivr_node"),
                agent_id: None,
                agent_name: None,
            });
        }
        None
    }

    /// Merge `source` into the RWI `CallMetaStore` entry for this session so
    /// emitters outside the session (TransferController REFER outcomes,
    /// attended completion, Replaces takeover) can enrich their
    /// `call_transferred` events. Read-modify-write keeps the other fields.
    pub(super) fn stash_transfer_source(&self, source: Option<crate::rwi::TransferSource>) {
        let Some(source) = source else { return };
        let Some(ref gw) = self.server.rwi_gateway else {
            return;
        };
        let g = gw.read();
        let call_id = self.context.session_id.to_string();
        let mut meta = g.meta_store.get_sync(&call_id).unwrap_or_default();
        // Pair the origin agent and identity before any target hooks or disconnect cleanup run.
        meta.transfer_recording_id = source.agent_id.as_deref()
            .and_then(|agent_id| g.recording_identity_for_agent(&call_id, agent_id, "call_transferred"));
        meta.transfer_source = Some(source);
        g.meta_store.insert(call_id, meta);
    }

    /// Keep-first variant of [`Self::stash_transfer_source`]: fills the
    /// CallMetaStore entry only when no transfer source has been captured
    /// yet. Late entrants (CTI consult `LegAdd`, conference REFER join)
    /// snapshot AFTER the session has started mutating (customer held,
    /// transfer-in-progress flags), which can degrade the origin the
    /// blind-transfer path deliberately captured BEFORE those mutations —
    /// so they must never overwrite an existing stash.
    pub(super) fn stash_transfer_source_if_unset(&self, source: Option<crate::rwi::TransferSource>) {
        let Some(source) = source else { return };
        let Some(ref gw) = self.server.rwi_gateway else {
            return;
        };
        let already_set = {
            let g = gw.read();
            let call_id = self.context.session_id.to_string();
            g.meta_store
                .get_sync(&call_id)
                .is_some_and(|m| m.transfer_source.is_some())
        };
        if !already_set {
            self.stash_transfer_source(Some(source));
        }
    }

    async fn handle_blind_transfer_inner(
        &mut self,
        leg_id: LegId,
        target: String,
        disposition: TransferDisposition,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
        headers: HashMap<String, String>,
        prepared_route: Option<crate::config::RouteResult>,
    ) -> Result<()> {
        let target = parse_transfer_target(&target);
        // The customer's media leg snapshot, taken before any successor
        // starts — the routed IVR jump anchors its dial on it.
        let previous_media_leg = self.app_media_leg.read().clone();
        if disposition == TransferDisposition::AwaitResult
            && !matches!(target, TransferTarget::Sip { .. })
        {
            return Err(anyhow!("wait_for_result requires a SIP transfer target"));
        }

        // Outbound agent hand-off: when the transferor is the **caller** leg
        // (the agent on an agent-dialed call) and the successor is an
        // in-session application, the app must serve the OTHER party — the
        // customer, which is the "callee" leg. Record the redirect so the
        // app's caller-scoped media/leg commands reach the customer and the
        // transferor's own BYE releases only its leg (see `execute_command`
        // remap + `handle_dialog_state` transferor-exit branch). The classic
        // inbound shape (customer == caller) needs no redirect.
        if leg_id == LegId::from("caller")
            && !matches!(target, TransferTarget::Sip { .. })
            && self
                .legs
                .get(&LegId::from("callee"))
                .is_some_and(|leg| matches!(leg.state, LegState::Connected | LegState::Hold))
        {
            info!(
                session_id = %self.id,
                "outbound agent hand-off: redirecting app target to the customer (callee) leg"
            );
            let customer_leg = LegId::from("callee");
            *self.app_media_leg.write() = Some(customer_leg);
        }

        // Lifecycle: arm "flow suspended" when the step-IVR executor marked
        // this hand-off as resumable (`return_ivr_resume=1` on bridge/queue
        // targets, `_ivr_resume=1` on JumpIvr route points). While suspended,
        // the executor suppresses its own session_end trace; if the flow dies
        // before the successor starts, the session emits the compensating
        // session_end (handle_hangup / handle_start_return_app).
        self.meta.ivr_flow_suspended = match &target {
            TransferTarget::Queue { return_app, .. }
            | TransferTarget::Bridge { return_app, .. } => return_app
                .as_ref()
                .and_then(|s| s.params.get("return_ivr_resume"))
                .map(|v| v == "1")
                .unwrap_or(false),
            TransferTarget::RoutePoint { params, .. } => {
                params.get("_ivr_resume").map(|v| v == "1").unwrap_or(false)
            }
            _ => false,
        };
        if self.meta.ivr_flow_suspended {
            crate::proxy::proxy_call::ivr_exec_hook::suspend_ivr_exec(&self.extensions);
        }

        // Recording lifecycle: an app-scoped IVR segment ends with its owning
        // app. Close it here — before any successor (queue / IVR / route point /
        // SIP peer) starts — so the agent or successor stage records as its own
        // segment. Full-call policy recordings and external segments keep
        // rolling.
        self.close_app_scoped_recording().await;

        // No unconditional caller unhold: held callers recover at the exact
        // bridge point; an extra re-INVITE would perturb the hand-off.
        match target {
            TransferTarget::Queue {
                name,
                return_app,
                target_overrides,
                overflow_overrides,
            } => {
                info!(session_id = %self.id, %leg_id, queue = %name, ?return_app, overrides = %target_overrides.len(), overflow = ?overflow_overrides, "Handling queue transfer");
                let result = self
                    .handle_queue_transfer(
                        &name,
                        return_app,
                        target_overrides,
                        overflow_overrides,
                    )
                    .await;
                if let Err(error) = &result {
                    self.fail_suspended_ivr_handoff(
                        "handoff_start_failed",
                        format!("Queue '{name}' handoff failed: {error}"),
                    )
                    .await;
                }
                result
            }
            TransferTarget::Ivr { name, params } => {
                info!(session_id = %self.id, %leg_id, ivr = %name, "Handling IVR transfer by starting IvrApp");
                // Normalize the JumpIvr lifecycle marker into the ivr_params
                // key the step-IVR executor consumes, then start: a successful
                // start means the flow resumed in the successor.
                let mut params = params;
                if params.remove("_ivr_resume").as_deref() == Some("1") {
                    params.insert("ivr_resumed".to_string(), "1".to_string());
                }
                self.inject_transfer_origin_params(&leg_id, &mut params)
                    .await;
                let resumed = params.get("ivr_resumed").map(|v| v == "1").unwrap_or(false);
                let context = self
                    .transfer_app_route_context(&name, params.clone(), &headers)
                    .await;
                let result = self
                    .start_ivr_app_with_context(&name, params, Some(context))
                    .await;
                if result.is_ok() && resumed {
                    self.meta.ivr_flow_suspended = false;
                } else if let Err(error) = &result {
                    self.fail_suspended_ivr_handoff(
                        "handoff_start_failed",
                        format!("JumpIvr target '{name}' failed to start: {error}"),
                    )
                    .await;
                }
                result
            }
            TransferTarget::RoutePoint { name, params } => {
                info!(session_id = %self.id, %leg_id, route_point = %name, "Handling IVR route-point transfer");
                // The params reach the successor via the route context (the
                // executor consumes `_ivr_resume` from its variables); a
                // successful start hands the lifecycle over.
                let mut params = params;
                self.inject_transfer_origin_params(&leg_id, &mut params)
                    .await;
                let routed = self
                    .route_point_handoff(
                        &name,
                        &params,
                        &headers,
                        prepared_route,
                        disposition == TransferDisposition::PreserveOnFailure,
                    )
                    .await;
                let result = match routed {
                    Ok(RoutePointHandoff::Forward(option, hints)) => {
                        // Routed IVR jump (`_ivr_resume`): anchor the customer
                        // leg and dial the route target on a dedicated
                        // `transfer-*` leg. The answer edge completes the
                        // handoff (`complete_routed_jump`); a dial failure
                        // falls back to the IVR app (`fail_routed_jump`).
                        let customer_leg = previous_media_leg.unwrap_or_else(|| {
                            if self.context.dialplan.direction
                                == crate::call::DialDirection::Outbound
                                && self.legs.get(&LegId::from("callee")).is_some_and(|leg| {
                                    matches!(leg.state, LegState::Connected | LegState::Hold)
                                })
                            {
                                LegId::from("callee")
                            } else {
                                LegId::from("caller")
                            }
                        });
                        let agent_leg = if leg_id != customer_leg {
                            leg_id.clone()
                        } else if customer_leg == LegId::from("caller") {
                            self.resolve_transfer_leg()
                        } else {
                            LegId::from("caller")
                        };
                        let realm = self.server.proxy_config.load().select_realm("");
                        let target = crate::call::build_sip_uri(&name, &realm);
                        let base = crate::call::Location {
                            aor: option.callee.clone(),
                            ..Default::default()
                        };
                        let location =
                            Self::forward_transfer_location(&base, option, hints.as_ref());
                        let target_leg = LegId::new(format!("transfer-{}", uuid::Uuid::new_v4()));
                        let jump_headers = headers
                            .iter()
                            .map(|(name, value)| {
                                rsipstack::sip::headers::make_header(name, value.clone())
                            })
                            .collect();
                        let jump = RoutedJump {
                            route_point: name.clone(),
                            params: params.clone(),
                            preserve_on_failure: disposition
                                == TransferDisposition::PreserveOnFailure,
                            hints,
                        };
                        let dial = self
                            .handle_add_leg_routed(
                                target.clone(),
                                Some(target_leg.clone()),
                                jump_headers,
                                Some(customer_leg.clone()),
                                None,
                                location,
                                None,
                            )
                            .await;
                        match dial {
                            Ok(_) => {
                                self.pending_customer_transfer_release =
                                    Some(PendingCustomerTransferRelease {
                                        agent_leg,
                                        customer_leg,
                                        target_leg,
                                        target_display: target,
                                        transfer_source: self.stashed_transfer_source(),
                                        attribution_handed_over: false,
                                        routed_jump: Some(jump),
                                    });
                                // The jump owns the lifecycle from here: no
                                // `toivr:` app event, no Detach leg removal —
                                // the answer edge completes the handoff (or
                                // falls back to `toivr:`).
                                return Ok(());
                            }
                            Err(error) => self.fail_routed_jump(jump, error).await,
                        }
                    }
                    Ok(RoutePointHandoff::Application) => Ok(()),
                    Err(error) => Err(error),
                };
                if result.is_ok() {
                    self.bind_suspended_ivr_exec_to_current_app().await;
                    self.meta.ivr_flow_suspended = false;
                    if disposition == TransferDisposition::Detach && leg_id != LegId::from("caller")
                    {
                        self.mark_transferred_with(Some(
                            serde_json::json!({ "target": name, "kind": "route_point" }),
                        ));
                        self.handle_remove_leg(leg_id.clone(), None).await?;
                    }
                } else if let Err(error) = &result {
                    self.fail_suspended_ivr_handoff(
                        "handoff_start_failed",
                        format!("RoutePoint '{name}' failed to start: {error}"),
                    )
                    .await;
                }
                result
            }
            TransferTarget::Voicemail { extension } => {
                info!(session_id = %self.id, %leg_id, %extension, "Handling voicemail transfer by starting VoicemailApp");
                self.start_voicemail_app(&extension).await
            }
            TransferTarget::Conference { id } => {
                info!(session_id = %self.id, %leg_id, conf_id = %id, "Handling conference transfer by starting ConferenceApp");
                self.start_conference_app(&id).await
            }
            TransferTarget::Realtime { preset } => {
                info!(session_id = %self.id, %leg_id, %preset, "Handling realtime transfer by starting RealtimeApp");
                self.start_realtime_app(&preset).await
            }
            TransferTarget::Bridge {
                endpoint,
                headers,
                sample_rate,
                codec,
                timeout_ms,
                return_app,
                trace_context,
            } => {
                info!(session_id = %self.id, %leg_id, endpoint = %endpoint, sample_rate, codec = %codec, ?return_app, ?trace_context, "Handling Bridge transfer");
                // An IVR Bridge hop swaps the caller's media to an external
                // app endpoint and returns to the IVR flow — nobody leaves
                // the call, so this is NOT a transfer and the sticky
                // `transferred` flag must stay false. Stamping it here made
                // the first queue answer look like a post-transfer re-entry
                // (root cc_calls row truncated to 0 talk secs + a phantom
                // receiver row; vendor repro 2026-12-22). The leg timeline
                // still records the hop (`kind: "bridge"`) for observability.
                self.record_leg_event(
                    "caller",
                    crate::callrecord::LegTimelineEventType::Transferred,
                    None,
                    Some(serde_json::json!({ "target": endpoint, "kind": "bridge" })),
                );
                let result = self
                    .connect_bridge(
                        leg_id,
                        endpoint.clone(),
                        headers.clone(),
                        sample_rate,
                        codec.clone(),
                        timeout_ms,
                        return_app.clone(),
                        trace_context.clone(),
                    )
                    .await;
                // Setup is finished here; media forwarding keeps running on
                // the session. Use the existing asynchronous result channel.
                self.emit_refer_event(
                    if result.is_ok() { 200 } else { 500 },
                    result.as_ref().err().map(ToString::to_string),
                    crate::call::domain::ReferNotifyEventType::Notify,
                )
                .await;
                if let Err(error) = &result {
                    self.fail_suspended_ivr_handoff(
                        "handoff_start_failed",
                        format!("Bridge handoff failed: {error}"),
                    )
                    .await;
                }
                result
            }
            TransferTarget::Sip {
                uri,
                return_app,
                from_user,
            } => {
                let return_app = self.resolve_return_app(return_app).await;
                if disposition != TransferDisposition::Refer || return_app.is_some() {
                    self.meta.transfer_return_app = return_app;
                }
                // An app handing off its caller leaves nobody to fall back
                // to: follow the SIP REFER path, so a failed target is settled
                // (return app, else hangup) instead of stranding the caller on
                // a silent line. A `from_user` caller override still dials
                // in-line below.
                if disposition == TransferDisposition::Detach
                    && leg_id.as_str() == "caller"
                    && from_user.is_none()
                    && self.caller_has_no_other_party()
                {
                    let realm = self.server.proxy_config.load().select_realm("");
                    let target_uri = crate::call::build_sip_uri(&uri, &realm);
                    return self
                        .hand_off_caller(&target_uri, callee_state_rx, headers)
                        .await;
                }
                self.mark_transferred_with(Some(
                    serde_json::json!({ "target": uri, "kind": "sip" }),
                ));

                let realm = self.server.proxy_config.load().select_realm("");
                let normalized = crate::call::build_sip_uri(&uri, &realm);
                let refer_to_uri = rsipstack::sip::Uri::try_from(normalized.as_str())
                    .map_err(|e| anyhow!("Invalid transfer target URI: {}", e))?;

                if use_b2bua(
                    self.server.proxy_config.load().blind_transfer_use_refer,
                    disposition,
                ) {
                    return self
                        .dial_blind_transfer_b2bua(
                            leg_id,
                            &uri,
                            &refer_to_uri,
                            from_user,
                            callee_state_rx,
                            disposition,
                            &headers,
                        )
                        .await;
                }

                // transfer_return_app is intentionally kept here even though
                // SIP REFER cannot carry it: if the peer rejects the REFER we
                // fall back to the B2BUA path below, which CAN honor it. It is
                // cleared once the REFER is accepted (2xx) or definitively
                // fails without fallback.

                let Some(server_dialog) = self.caller_dialog.as_ref() else {
                    warn!(session_id = %self.id, "Cannot send REFER: no inbound caller dialog (UAC mode)");
                    return Err(anyhow!(
                        "REFER not supported without an inbound caller dialog; use B2BUA"
                    ));
                };
                let referred_by = server_dialog
                    .snapshot()
                    .local_contact
                    .map(|uri| uri.to_string())
                    .unwrap_or_else(|| format!("sip:{}@localhost", self.server.contact_username));
                let refer_headers = vec![rsipstack::sip::Header::Other(
                    "Referred-By".to_string(),
                    format!("<{}>", referred_by),
                )];

                info!(session_id = %self.id, %leg_id, target = %uri, "Sending REFER for blind transfer");

                match self
                    .send_dialog_refer_bounded(server_dialog, refer_to_uri.clone(), refer_headers)
                    .await
                {
                    Ok(Some(response)) => {
                        let status = response.status_code.code();
                        info!(session_id = %self.id, status = %status, "REFER response received");

                        let reason = Self::refer_reason_for_status(status).map(String::from);
                        self.emit_refer_event(
                            status,
                            reason,
                            crate::call::domain::ReferNotifyEventType::ReferResponse,
                        )
                        .await;

                        match status {
                            // RFC 7647 deprecates 202: peers may answer 200.
                            200..=299 => {
                                info!(session_id = %self.id, status = %status, "REFER accepted, transfer in progress");
                                self.meta.transfer_return_app = None;
                                self.update_leg_state(&leg_id, LegState::Ending);
                            }
                            100..=199 => {
                                info!(session_id = %self.id, status = %status, "REFER received provisional response");
                            }
                            405 | 420 | 501 => {
                                warn!(session_id = %self.id, status = %status, "REFER not supported by peer; falling back to B2BUA transfer");
                                return self
                                    .dial_blind_transfer_b2bua(
                                        leg_id,
                                        &uri,
                                        &refer_to_uri,
                                        from_user,
                                        callee_state_rx,
                                        disposition,
                                        &headers,
                                    )
                                    .await;
                            }
                            _ if status >= 400 => {
                                warn!(session_id = %self.id, status = %status, "REFER rejected");
                                self.meta.transfer_return_app = None;
                                if disposition == TransferDisposition::AwaitResult {
                                    self.meta.pending_transfer_outcome = Some(
                                        crate::call::domain::TransferOutcome::from_sip_status(
                                            status,
                                        ),
                                    );
                                }
                                return Err(anyhow!("REFER rejected with status {}", status));
                            }
                            _ => {
                                warn!(session_id = %self.id, status = %status, "Unexpected REFER response");
                                self.meta.transfer_return_app = None;
                                return Err(anyhow!("Unexpected REFER response: {}", status));
                            }
                        }
                    }
                    Ok(None) => {
                        warn!(session_id = %self.id, "REFER timed out, no response received");
                        self.emit_refer_event(
                            408,
                            Some("timeout".to_string()),
                            crate::call::domain::ReferNotifyEventType::ReferResponse,
                        )
                        .await;
                        self.meta.transfer_return_app = None;
                        if disposition == TransferDisposition::AwaitResult {
                            self.meta.pending_transfer_outcome =
                                Some(crate::call::domain::TransferOutcome::NoAnswer);
                        }
                        return Err(anyhow!("REFER timed out"));
                    }
                    Err(e) => {
                        warn!(session_id = %self.id, error = %e, "Failed to send REFER");
                        self.emit_refer_event(
                            500,
                            Some(e.to_string()),
                            crate::call::domain::ReferNotifyEventType::ReferResponse,
                        )
                        .await;
                        self.meta.transfer_return_app = None;
                        return Err(anyhow!("Failed to send REFER: {}", e));
                    }
                }

                info!(session_id = %self.id,
                    "Blind transfer initiated — call will be transferred to {}",
                    uri
                );
                Ok(())
            }
        }
    }

    /// Dial the blind-transfer target as a new B leg in-session (B2BUA style).
    ///
    /// Used directly when `blind_transfer_use_refer` is disabled (or the
    /// disposition requires an anchored result), and as the 3PCC fallback
    /// when the peer rejects an outbound REFER with 405/420/501.
    ///
    /// Dispositions other than `AwaitResult` enable application hand-off: a bare
    /// number that is not a registered contact but whose route resolves to a
    /// queue or application (IVR, ...) starts that flow in-session instead of
    /// dialing the number. Disabled for `AwaitResult` dispositions, which
    /// require SIP dial semantics for their outcome reporting.
    /// Dispositions other than `AwaitResult` enable application hand-off: a bare
    /// number that is not a registered contact but whose route resolves to a
    /// queue or application (IVR, ...) starts that flow in-session instead of
    /// dialing the number. Disabled for `AwaitResult` dispositions, which
    /// require SIP dial semantics for their outcome reporting.
    /// Hand the caller to `target_uri` the way an inbound SIP REFER resolves
    /// its target, with no transferor: a registered target dials directly,
    /// feature codes and application routes hand off in-session, anything
    /// else dials as the REFER stage.
    async fn hand_off_caller(
        &mut self,
        target_uri: &str,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
        headers: HashMap<String, String>,
    ) -> Result<()> {
        if !Self::refer_target_locally_registered(&self.server, target_uri).await {
            match Self::resolve_refer_app_target(
                &self.server,
                &self.context.session_id,
                target_uri,
                self.context.dialplan.caller.clone(),
                &crate::call::cookie::TransactionCookie::default(),
            )
            .await
            {
                Ok(Some(app_target))
                    if !matches!(parse_transfer_target(&app_target), TransferTarget::Sip { .. }) =>
                {
                    info!(session_id = %self.id, target = %target_uri, %app_target, "Caller hand-off resolved to an application");
                    return Box::pin(self.handle_blind_transfer(
                        LegId::from("caller"),
                        app_target,
                        TransferDisposition::Detach,
                        callee_state_rx,
                        headers,
                    ))
                    .await;
                }
                Ok(Some(sip_target)) => {
                    return self.hand_off_caller_to_sip_target(&sip_target).await;
                }
                Ok(None) => {}
                Err((code, reason)) => {
                    warn!(session_id = %self.id, target = %target_uri, code, %reason, "Caller hand-off target lookup failed");
                    self.handle_start_return_app().await;
                    return Err(anyhow!("Transfer target lookup failed: {} {}", code, reason));
                }
            }
        }
        self.hand_off_caller_to_sip_target(target_uri).await
    }

    /// Stamp the in-session transfer target's record: the receiving agent
    /// answered inside THIS session (the callee slot was reused / the target
    /// leg is anchored on the customer — no successor session), so her own
    /// statistics row is written at end-of-call from this stamp. The single
    /// session row stays the transferor's (served-agent semantics); without
    /// the stamp the receiving agent's desk counters stay at zero (vendor
    /// review 2026-12-18 #2). No-op for an empty agent id (non-agent
    /// targets write no statistics row).
    pub(super) fn stamp_transfer_target_answered(&mut self, target_leg: &LegId, agent_id: String) {
        if agent_id.is_empty() {
            return;
        }
        let Some(dialog) = self.legs.get_dialog(target_leg) else {
            return;
        };
        // Never key the row by the leg dialog's Call-ID alone: on a cluster
        // hop the dialed leg's Call-ID can BE the session id, and the upsert
        // would overwrite the transferor's own row (observed cross-node).
        let call_id = format!(
            "{}-{}",
            self.context.session_id,
            dialog.id().local_tag
        );
        // Accumulate: each chained same-session transfer stamps its target.
        let mut answers = self
            .extensions
            .write()
            .remove::<crate::proxy::proxy_call::session_hooks::TransferTargetAnswers>()
            .unwrap_or_default();
        answers.0.push(
            crate::proxy::proxy_call::session_hooks::TransferTargetAnswered {
                call_id,
                agent_id,
                answered_instant: std::time::Instant::now(),
                answered_at: chrono::Utc::now(),
            },
        );
        self.extensions.write().insert(answers);
    }

    pub(super) async fn dial_blind_transfer_b2bua(
        &mut self,
        leg_id: LegId,
        uri: &str,
        refer_to_uri: &rsipstack::sip::Uri,
        from_user: Option<String>,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
        disposition: TransferDisposition,
        headers: &HashMap<String, String>,
    ) -> Result<()> {
        info!(session_id = %self.id, %leg_id, target = %uri, return_app = ?self.meta.transfer_return_app, "Blind transfer via B-leg INVITE (B2BUA)");
        // `callee` is a reusable slot: finalizing the target replaces its
        // dialog. Save the current B-leg identity before dialing so cleanup
        // cannot accidentally hang up the transfer target (or the caller).
        let replaced_leg = self.resolve_transfer_leg();
        let replaced_dialog_id = self
            .legs
            .get_dialog(&replaced_leg)
            .map(|dialog| dialog.id())
            .or_else(|| self.meta.connected_callee_dialog_id.clone());
        let caller = from_user
            .map(|user| format!("sip:{}@{}", user, refer_to_uri.host_with_port).parse())
            .transpose()
            .map_err(|e| anyhow!("Invalid transfer caller URI: {}", e))?;
        let mut location = crate::call::Location {
            aor: refer_to_uri.clone(),
            ..Default::default()
        };
        let mut registered = false;
        match self.server.locator.lookup(refer_to_uri).await {
            Ok(registered_locations) => {
                if let Some(registered_location) = registered_locations.into_iter().next() {
                    info!(
                        target = %refer_to_uri,
                        registered_contact = %registered_location.aor,
                        webrtc = registered_location.supports_webrtc,
                        transport = registered_location.transport.map(|t| t.to_string()).unwrap_or_default(),
                        "Resolved B-leg transfer target through locator"
                    );
                    location = registered_location;
                    registered = true;
                }
            }
            Err(error) => {
                warn!(
                    target = %refer_to_uri,
                    %error,
                    "Failed to resolve B-leg transfer target through locator; using bare SIP target"
                );
            }
        }
        // Not a registered internal contact — run the transfer target
        // through the route table (match/rewrite/trunk) when enabled. Queue /
        // application route results hand the call to that flow in-session.
        if !registered && disposition != TransferDisposition::AwaitResult {
            match self.route_transfer_target_leg(&location).await {
                Ok(BlindTransferRoute::Dial(routed, hints)) => {
                    location = routed;
                    self.track_routed_leg_hints(hints);
                }
                Ok(BlindTransferRoute::Queue { queue, hints }) => {
                    info!(session_id = %self.id, %leg_id, queue = %queue.queue_name, "Blind transfer target routed to queue; starting QueueApp in-session");
                    self.track_routed_leg_hints(hints);
                    if disposition != TransferDisposition::Refer {
                        self.retire_replaced_blind_transfer_leg(replaced_leg, replaced_dialog_id);
                    }
                    let result = self.start_queue_app(queue, None).await;
                    if result.is_ok() {
                        // The call's next stage is the queue flow — the
                        // departing agent's attribution stops here (it lives
                        // on in the stashed transfer source).
                        self.clear_agent_attribution();
                        self.emit_blind_transfer_app_event(&leg_id, uri, "queue");
                    }
                    return result;
                }
                Ok(BlindTransferRoute::Application {
                    option,
                    app_name,
                    app_params,
                    auto_answer,
                    hints,
                }) => {
                    info!(session_id = %self.id, %leg_id, app = %app_name, "Blind transfer target routed to application; starting app in-session");
                    self.track_routed_leg_hints(hints);
                    if disposition != TransferDisposition::Refer {
                        self.retire_replaced_blind_transfer_leg(replaced_leg, replaced_dialog_id);
                    }
                    let target_type = if app_name == "ivr" {
                        "ivr"
                    } else {
                        app_name.as_str()
                    };
                    let result = self
                        .start_routed_blind_transfer_app(
                            &app_name,
                            app_params,
                            auto_answer,
                            option,
                            uri,
                        )
                        .await;
                    if result.is_ok() {
                        // Same as the queue exit: the app owns the call's
                        // next stage — stop carrying the departing agent.
                        self.clear_agent_attribution();
                        self.emit_blind_transfer_app_event(&leg_id, uri, target_type);
                    }
                    return result;
                }
                Err(e) => {
                    warn!(session_id = %self.id, %leg_id, target = %uri, error = %e, "Route lookup failed for transfer target; dialing directly");
                }
            }
        } else if !registered {
            match self.route_originated_leg(&location).await {
                Ok((routed, hints)) => {
                    location = routed;
                    self.track_routed_leg_hints(hints);
                }
                Err(e) => {
                    warn!(session_id = %self.id, %leg_id, target = %uri, error = %e, "Route lookup failed for transfer target; dialing directly");
                }
            }
        }
        // Park the current B-leg's dialplan, cached offer, media peer, and
        // transport before dialing the replacement target so a rejected
        // transfer (e.g. 486 Busy Here) restores the original B-leg intact
        // instead of stopping its RTP socket or leaving failed network config.
        let parked_dialplan = self.context.dialplan.clone();
        let parked_callee_offer = self.media.callee_offer.take();
        let parked_callee_offer_webrtc = self.media.callee_offer_cached_webrtc.take();
        let parked_callee_media = self.legs.take_media_leg(&LegId::from("callee"));
        let parked_callee_transport = self.legs.get_transport(&LegId::from("callee"));

        // Resolve B-leg NetworkProfile for this transfer target while leaving
        // A-leg (`caller_media_network`) untouched: trunk profile -> else
        // default profile.
        let profile = location
            .outbound_trunk
            .as_ref()
            .map(|ctx| self.server.network_profile_for_trunk(&ctx.name))
            .unwrap_or_else(|| self.server.default_network_profile());
        let mut updated_plan = self.context.dialplan.fork_for_target();
        self.server
            .apply_network_profile_to_media(&profile, &mut updated_plan.media);
        self.context.dialplan = std::sync::Arc::new(updated_plan);

        // Park the replaced slot's agent identity while the replacement dials:
        // the NEW party's ring / answer events must not carry the previous
        // occupant's attribution (a blind/REFER to an IVR or extension used to
        // keep `leg_role: "agent"` alive on every later event). Restored
        // verbatim when the dial FAILS — the replaced dialog stays alive and
        // keeps its attribution. Registration ownership belongs to that
        // original dialog too and must survive a rejected replacement.
        let parked_callee_identity = self
            .legs
            .get(&LegId::from("callee"))
            .map(|leg| (leg.agent_id.clone(), leg.purpose, leg.remote_registered));
        if let Some(leg) = self.legs.get_mut(&LegId::from("callee")) {
            leg.agent_id = None;
            leg.purpose = None;
        }
        // Pre-stamp the NEW target's agent identity BEFORE the dial when the
        // target resolves to a registered agent: the INVITE builder declares
        // the dial intent on the wire (RFC 7433 UUI `leg=agent`) so the
        // registration's home node — in a cluster the INVITE's terminator —
        // treats the dialog as a child leg of THIS call and stamps
        // `leg_role: "agent"` + `client_ip` on its events instead of starting
        // a fresh root call. Non-agent targets (IVR / extension / trunk) keep
        // the parked (empty) identity.
        let target_agent = self
            .resolve_registered_agent_user(&[
                location
                    .registered_aor
                    .as_ref()
                    .map(|uri| uri.to_string())
                    .as_deref()
                    .unwrap_or(""),
                &location.aor.to_string(),
            ])
            .await;
        if let Some(user) = target_agent
            && let Some(leg) = self.legs.get_mut(&LegId::from("callee"))
        {
            leg.agent_id = Some(user);
            leg.purpose = Some(crate::call::domain::LegPurpose::Agent);
        }
        let result = self
            .try_single_target(
                &location,
                callee_state_rx,
                None,
                None,
                caller,
                Some(headers),
            )
            .await;
        if result.is_ok() {
            if let Some(old_peer) = parked_callee_media {
                old_peer.stop();
            }
            if disposition != TransferDisposition::Refer {
                self.retire_replaced_blind_transfer_leg(replaced_leg, replaced_dialog_id);
            }
            // The replacement attached into the reusable `callee` slot:
            // re-resolve the NEW target — a registered agent target keeps
            // `leg_role: "agent"`, an IVR / extension carries none.
            self.reset_callee_slot_identity(&location.aor).await;
            let callee = LegId::from("callee");
            if let Some(agent) = self.legs.get(&callee).and_then(|leg| leg.agent_id.clone()) {
                self.stamp_transfer_target_answered(&callee, agent);
            }
            // The departing agent's identity lives on in the stashed
            // `transfer_source`; the live attribution surface must stop
            // riding this call's next-stage events.
            self.clear_agent_attribution();
            // The B2BUA blind-transfer path swaps the B leg
            // in-session (no REFER), so the REFER-based emitters
            // never fire. Emit the transfer notification here,
            // aligned with the inbound-REFER path's payload.
            self.emit_typed_rwi_event(&crate::rwi::CallTransferred {
                call_id: self.context.session_id.to_string(),
                transfer_target: Some(uri.to_string()),
                transfer_target_type: Some("sip".to_string()),
                transfer_source: self.stashed_transfer_source(),
                direction: self.transfer_event_direction(),
            });
            return Ok(());
        }
        // Transfer failed (e.g. 486 Busy Here): roll back the dialplan, cached
        // offer, media peer (stopping only the failed temporary peer), and
        // transport so the original B-leg continues undisturbed.
        self.context.dialplan = parked_dialplan;
        self.media.callee_offer = parked_callee_offer;
        self.media.callee_offer_cached_webrtc = parked_callee_offer_webrtc;
        if let Some(old_peer) = parked_callee_media {
            self.legs.set_media_leg(&LegId::from("callee"), old_peer);
        } else if let Some(failed_peer) = self.legs.take_media_leg(&LegId::from("callee")) {
            failed_peer.stop();
        }
        if let Some(transport) = parked_callee_transport {
            self.legs.set_transport(LegId::from("callee"), transport);
        }
        if let Some((agent_id, purpose, remote_registered)) = parked_callee_identity {
            if let Some(leg) = self.legs.get_mut(&LegId::from("callee")) {
                leg.agent_id = agent_id;
                leg.purpose = purpose;
                leg.remote_registered = remote_registered;
            }
        }
        result.map_err(|(code, text, reason)| {
            if self.meta.pending_transfer_outcome.is_some() {
                self.meta.pending_transfer_outcome =
                    Some(crate::call::domain::TransferOutcome::from_sip_status(code));
            }
            BlindTransferDialError {
                code,
                message: format!("{} - {}", text, reason.unwrap_or_default()),
            }.into()
        })
    }

    /// Customer-anchored blind transfer to a plain SIP target (the CC API
    /// `POST /cc/calls/{id}/transfer` after quick-route / app-target
    /// dispatch). Deliberately NOT routed through
    /// [`Self::handle_blind_transfer`] / [`Self::dial_blind_transfer_b2bua`]:
    /// that path swaps the `callee` slot and re-INVITEs the caller, which
    /// inverts the customer/agent roles on agent-DIALED calls and rejects
    /// plain-sipbot callers. Here the target dials as an INDEPENDENT leg
    /// anchored on the customer (`source_leg`), the customer's dialog is
    /// never re-INVITEd, and the agent leg is released once the hand-off is
    /// dispatched.
    ///
    /// Routing matches the SIP REFER path one-for-one: a locator hit dials
    /// the registered contact; a miss runs the route table exactly once
    /// through [`Self::route_transfer_target_leg`] — queue/application
    /// results start that app in-session (this API previously dumb-dialled
    /// them and failed), a `Dial` result dials the pre-rewritten location,
    /// and the routing hints are consumed exactly once in every branch.
    pub(super) async fn handle_customer_blind_transfer_sip(
        &mut self,
        agent_leg: &LegId,
        customer_leg: &LegId,
        target: &str,
        headers: &HashMap<String, String>,
        prepared_route: Option<crate::config::RouteResult>,
    ) -> Result<()> {
        let realm = self.server.proxy_config.load().select_realm("");
        let normalized = crate::call::build_sip_uri(target, &realm);
        let uri = rsipstack::sip::Uri::try_from(normalized.as_str())
            .map_err(|e| anyhow!("Invalid transfer target URI: {}", e))?;
        let base_location = crate::call::Location {
            aor: uri.clone(),
            ..Default::default()
        };
        if prepared_route.is_none() {
            match self.server.locator.lookup(&uri).await {
                Ok(registered_locations) => {
                    if let Some(registered_location) = registered_locations.into_iter().next() {
                        info!(
                            session_id = %self.id,
                            target = %uri,
                            registered_contact = %registered_location.aor,
                            "Resolved customer transfer target through locator"
                        );
                        return self
                            .dial_customer_transfer_leg(
                                agent_leg,
                                customer_leg,
                                target,
                                headers,
                                registered_location,
                                None,
                            )
                            .await;
                    }
                }
                Err(error) => {
                    return Err(anyhow!(
                        "Customer transfer target locator lookup failed for {}: {}",
                        uri,
                        error
                    ));
                }
            }
        }

        let routed = match prepared_route {
            Some(route) => Self::transfer_route_from_result(&base_location, Some(route)),
            None => self.route_transfer_target_leg(&base_location).await,
        };
        match routed {
            Ok(BlindTransferRoute::Dial(routed, hints)) => {
                // The matched route's caller rewrite (from.user / from.host)
                // is the identity the transfer leg must present.
                let caller = hints
                    .as_ref()
                    .and_then(|hints| hints.rewritten_caller.clone());
                self.track_routed_leg_hints(hints);
                self.dial_customer_transfer_leg(
                    agent_leg, customer_leg, target, headers, routed, caller,
                )
                .await
            }
            Ok(BlindTransferRoute::Queue { queue, hints }) => {
                self.track_routed_leg_hints(hints);
                let result = self.start_queue_app(queue, None).await;
                if result.is_ok() {
                    // The queue flow owns the call's next stage — the
                    // departing agent's attribution stops here (it lives on
                    // in the stashed transfer source).
                    self.clear_agent_attribution();
                    let seat_release =
                        self.emit_blind_transfer_app_event(&agent_leg, target, "queue");
                    // Cluster deployment: the release rides the cluster BYE
                    // that clears the agent leg, so the leg-home node reports
                    // the SAME object on its hangup (one seat release, either
                    // callback order).
                    self.register_seat_release_bye(&agent_leg, seat_release);
                    self.release_api_transfer_agent_leg(agent_leg).await;
                }
                result
            }
            Ok(BlindTransferRoute::Application {
                option,
                app_name,
                app_params,
                auto_answer,
                hints,
            }) => {
                self.track_routed_leg_hints(hints);
                let result = self
                    .start_routed_blind_transfer_app(
                        &app_name,
                        app_params,
                        auto_answer,
                        option,
                        target,
                    )
                    .await;
                if result.is_ok() {
                    let target_type = if app_name == "ivr" {
                        "ivr"
                    } else {
                        app_name.as_str()
                    };
                    // Same as the queue exit: stop carrying the departing
                    // agent on the app-owned next stage.
                    self.clear_agent_attribution();
                    let seat_release =
                        self.emit_blind_transfer_app_event(&agent_leg, target, target_type);
                    self.register_seat_release_bye(&agent_leg, seat_release);
                    self.release_api_transfer_agent_leg(agent_leg).await;
                }
                result
            }
            Err(error) => {
                warn!(session_id = %self.id, target = %uri, %error,
                    "Route lookup failed for customer transfer target; call preserved");
                Err(error)
            }
        }
    }

    /// Dial the transfer target as an independent leg anchored on the
    /// customer and bridge customer ↔ target; the transferring agent is
    /// released when the target ANSWERS (see
    /// `PendingCustomerTransferRelease`), not at dial time — a dispatch-time
    /// BYE races the target leg's setup on its home node (cluster child
    /// teardown cancels a sibling dial still in setup) and a failed dial
    /// must keep the call alive. Shared by every
    /// [`Self::handle_customer_blind_transfer_sip`] dial outcome.
    async fn dial_customer_transfer_leg(
        &mut self,
        agent_leg: &LegId,
        customer_leg: &LegId,
        target: &str,
        headers: &HashMap<String, String>,
        location: crate::call::Location,
        caller_override: Option<rsipstack::sip::Uri>,
    ) -> Result<()> {
        let target_leg = LegId::new(format!("transfer-{}", uuid::Uuid::new_v4()));
        if let Err(error) = self.handle_unhold(customer_leg.clone()).await {
            warn!(session_id = %self.id, %error, "API transfer: customer unhold failed");
        }
        let source = self.transfer_source_snapshot(agent_leg).await;
        self.stash_transfer_source(source.clone());
        // The transferor leaves at DIAL time (below), long before the target
        // answers — freeze the served agent while her leg still names her.
        // Otherwise the session row lands on the receiver when the target's
        // attribution takes over, and the transferor's desk stays at zero
        // (vendor review 2026-12-18 #2). First writer wins for chained
        // transfers.
        if let Some(served) = source.as_ref().and_then(|source| source.agent_id.clone()) {
            self.extensions.set_served_agent_attribution(&served);
        }
        let sip_headers: Vec<rsipstack::sip::Header> = headers
            .iter()
            .map(|(name, value)| rsipstack::sip::headers::make_header(name.as_str(), value.clone()))
            .collect();
        // Agent-facing dial intent ONLY for registered agent targets: the
        // INVITE then declares the RFC 7433 `leg=agent` marker so the
        // registration's home node (cluster) treats the dialog as a child
        // leg and stamps `leg_role: "agent"` + `client_ip` on its events.
        // A plain extension / trunk target keeps `purpose = None` — the
        // agent-leg Call-ID scheme and marker must not leak onto it (and it
        // must not inherit the departing agent's attribution).
        let registered_aor = location.registered_aor.as_ref().map(ToString::to_string);
        let target_agent = self
            .resolve_registered_agent_user(&[
                location.registered_username.as_deref().unwrap_or(""),
                registered_aor.as_deref().unwrap_or(""),
                target,
            ])
            .await;
        // dial-time exclusion: the transfer target agent in break (Away) or after-call work
        // (Wrapup) must not be rung — refuse BEFORE the dial and BEFORE the
        // transferor release, so the original customer↔agent call is fully
        // preserved and the CTI API reports the failure to the transferor
        // (production 2026-11-16: consulted agents must not be dialed). Non-agent targets and
        // dispatchable (Idle) targets pass.
        if let Some(target_agent_id) = &target_agent
            && let Some(registry) = self.server.agent_registry.as_ref()
            && let Some(refused_agent) = registry.unavailable_transfer_target(target_agent_id).await
        {
            warn!(
                session_id = %self.id,
                target_agent = %refused_agent,
                "transfer target is on break/after-call work — transfer refused (consulted agents must not be dialed)"
            );
            return Err(anyhow::anyhow!(
                "transfer target {refused_agent} is on break or after-call work"
            ));
        }
        // Canonical event form: a bare extension target ("1003") is reported
        // as `sip:1003` — URI-shaped like the B2BUA dial path.
        let target_display = {
            let t = target.trim();
            if !t.contains('@') && !t.starts_with("sip:") && !t.starts_with("sips:") {
                format!("sip:{t}")
            } else {
                t.to_string()
            }
        };
        self.handle_add_leg_routed(
            target.to_string(),
            Some(target_leg.clone()),
            sip_headers,
            Some(customer_leg.clone()),
            target_agent,
            location,
            caller_override,
        )
        .await?;
        // The transferring agent is released when the target ANSWERS
        // (`complete_pending_customer_transfer` from the leg's LegConnected),
        // not at dial time: an immediate BYE races the target leg's setup on
        // its home node — the cluster child teardown triggered by that BYE
        // cancels a sibling dial still in setup (production 2026-11-14,
        // cross-node single-step transfer died with 487 before the target
        // rang). A failed dial restores the customer↔agent bridge instead
        // (`abort_pending_customer_transfer`), so a failed transfer keeps
        // the call alive.
        self.pending_customer_transfer_release = Some(PendingCustomerTransferRelease {
            agent_leg: agent_leg.clone(),
            customer_leg: customer_leg.clone(),
            target_leg: target_leg.clone(),
            target_display: target_display.clone(),
            transfer_source: source.clone(),
            attribution_handed_over: false,
            routed_jump: None,
        });
        // The bridge defers until the target leg negotiates; LegConnected
        // re-runs it for the answered pair (the media pair is REGISTERED
        // here, before the transferor leaves — a removal re-running the
        // media path must see the pair or it clears the route).
        self.setup_bridge(customer_leg.clone(), target_leg.clone()).await;
        // 发起即释放 — standard blind-transfer semantics, RESTORED (accepted
        // 2026-10-13): the transferor exits at DIAL time; the target rings
        // with no take-back. The races that forced the 11-14 deferral are
        // guarded at their actual sites now:
        //   - the pending_hangup alias fallback skips while this pending is
        //     set, so a drain round cannot CANCEL the in-flight target dial;
        //   - the release's termination echo no longer tears the session
        //     down (the caller-leg + callee-dialog transferred guards);
        //   - the CC hook admits the stamped TARGET leg's instant-answer
        //     connect (the wrapup late-answer rebind), so the ACW agent
        //     goes Busy on the transferred answer.
        // The ATTRIBUTION hand-over stays on the target's answer edge (the
        // CC hook reads the session pin when the leg connects — the target
        // leg has no agent stamp at dial time).
        let transfer = crate::rwi::CallTransferred {
            call_id: self.context.session_id.to_string(),
            transfer_target: Some(target_display),
            transfer_target_type: Some("sip".to_string()),
            transfer_source: source,
            direction: self.transfer_event_direction(),
        };
        let virtual_shape = self.virtual_transferor_session(&agent_leg);
        let blind_release = if !virtual_shape
            && self.legs.get(agent_leg).is_some_and(|leg| leg.remote_registered)
            && let Some(dialog) = self.legs.get_dialog(agent_leg)
            && let Some(gateway) = &self.server.rwi_gateway
            && let Some(release) = gateway.read().blind_transfer_release(&transfer)
        {
            self.blind_release_byes.insert(dialog.id(), release.clone());
            Some(release)
        } else {
            None
        };
        if virtual_shape {
            // Virtual transferor (single-leg originate): presence-only — the
            // "agent leg" IS the customer dialog that must keep talking.
            self.release_virtual_transfer_agent(agent_leg).await;
        } else {
            self.release_api_transfer_agent_leg(agent_leg).await;
        }
        if let Some(blind_transfer_release) = blind_release {
            self.emit_typed_rwi_event(&crate::rwi::event::BlindTransferDispatched {
                transfer,
                blind_transfer_release,
            });
        } else {
            self.emit_typed_rwi_event(&transfer);
        }
        Ok(())
    }


    /// Presence-only transferor release for the virtual-transferor originate
    /// shape: the CC state must observe the agent's departure (transferred,
    /// disconnect hooks) but there is no dialog to BYE — the "agent leg" is
    /// the customer dialog that keeps talking.
    async fn release_virtual_transfer_agent(&mut self, agent_leg: &LegId) {
        self.mark_transferred_with(None);
        let mut ctx = self.session_hook_ctx_for_leg(agent_leg);
        ctx.transferred = true;
        for hook in self.server.session_hooks.iter() {
            hook.on_agent_disconnected(&ctx, &*self.app_runtime).await;
        }
    }

    /// The single-leg originate shape: the transferring agent has no dialog
    /// of its own — the resolved agent leg IS the customer dialog (the only
    /// live leg, occupying the caller slot of an outbound originate). The
    /// callee-slot check must match the constructor-seeded shell EXACTLY
    /// (no endpoint, never left Initializing, never given a dialog): any real
    /// dial stamps an endpoint onto it (device-dialed calls dial the customer
    /// there — even pre-answer — so they never look single-leg here), and a
    /// queue/app flow connects a live customer party through it.
    fn virtual_transferor_session(&self, agent_leg: &LegId) -> bool {
        agent_leg.as_str() == "caller"
            && self.context.dialplan.direction == crate::call::DialDirection::Outbound
            && self.legs.get(&LegId::from("callee")).is_none_or(|leg| {
                leg.endpoint.is_none()
                    && leg.state == LegState::Initializing
                    && self.legs.get_dialog(&LegId::from("callee")).is_none()

            })
    }

    /// Consume the pending customer-transfer release if `leg_id` is its
    /// target leg.
    pub(super) fn take_pending_customer_transfer_for(
        &mut self,
        leg_id: &LegId,
    ) -> Option<PendingCustomerTransferRelease> {
        if self
            .pending_customer_transfer_release
            .as_ref()
            .is_some_and(|pending| &pending.target_leg == leg_id)
        {
            self.pending_customer_transfer_release.take()
        } else {
            None
        }
    }

    /// Hand-over HALF of the deferred customer-transfer completion: move the
    /// session attribution to the target agent BEFORE the leg's answer events
    /// fire (the per-leg `call_answered` enrichment reads the session
    /// attribution at emit time — the old dial-time release had already
    /// re-pinned by that point). Leg/media state is untouched; the releasing
    /// half (`finish_pending_customer_transfer`) runs once the answer edge
    /// and the bridge are settled.
    pub(super) fn begin_pending_customer_transfer(
        &mut self,
        mut pending: PendingCustomerTransferRelease,
    ) -> PendingCustomerTransferRelease {
        if pending.attribution_handed_over {
            return pending;
        }
        info!(
            session_id = %self.id,
            target = %pending.target_display,
            "customer blind transfer target answered; handing attribution to the target"
        );
        // The transfer target (independent leg anchored on the customer) owns
        // the call's next stage — the departing agent's attribution stops
        // here; its identity lives on in the stashed `transfer_source`. A
        // REGISTERED-AGENT target keeps its OWN attribution live instead: the
        // new leg's resolved identity becomes the pinned agent, so every
        // later call_* event of the transferred dialog carries its agent_id
        // (→ client_ip) — the blanket clear used to strip the new agent too.
        let target_agent = self
            .legs
            .get(&pending.target_leg)
            .and_then(|leg| leg.agent_id.clone());
        if let Some(agent) = target_agent.clone() {
            self.stamp_transfer_target_answered(&pending.target_leg, agent);
        }
        self.clear_agent_attribution();
        if let Some(agent) = target_agent {
            // Publish on BOTH attribution surfaces (pin + the ext keys the
            // meta sync reads — the CC hook's contract), so the transferred
            // dialog's later call_* events carry agent_id (→ client_ip).
            Self::set_pinned_agent_id(&self.extensions, &agent);
            self.session_ext_set("agent_id", agent);
            self.refresh_rwi_meta();
        }
        pending.attribution_handed_over = true;
        pending
    }

    /// Releasing HALF of the deferred customer-transfer completion: BYE the
    /// transferor and emit the canonical `call_transferred` event. Runs AFTER
    /// the target leg is Connected and the customer↔target bridge is set up —
    /// removing the transferor re-runs the media-path selection, which must
    /// see the target leg already established (a Ringing-state target would
    /// be dropped as the unpaired leg).
    pub(super) async fn finish_pending_customer_transfer(
        &mut self,
        pending: PendingCustomerTransferRelease,
    ) {
        info!(
            session_id = %self.id,
            target = %pending.target_display,
            agent_leg = %pending.agent_leg,
            "customer blind transfer complete; releasing the transferor"
        );
        // One committed release shared by both producers: the dispatcher's
        // `call_transferred` and the transferor node's leg `call_hangup`.
        // When the transferor's leg lives on another node, the release BYE
        // carries the facts (RFC 3326 Reason) so that node publishes the same
        // release instead of re-deriving it.
        let transfer = crate::rwi::CallTransferred {
            call_id: self.context.session_id.to_string(),
            transfer_target: Some(pending.target_display),
            transfer_target_type: Some("sip".to_string()),
            transfer_source: pending.transfer_source,
            direction: self.transfer_event_direction(),
        };
        // Virtual transferor (single-leg originate): the "agent leg" IS the
        // customer dialog that must KEEP talking — no release BYE (and no
        // blind-release Reason header, which rides the same dialog).
        let virtual_transferor = pending.agent_leg == pending.customer_leg;
        let mut blind_release = None;
        if !virtual_transferor
            && self
                .legs
                .get(&pending.agent_leg)
                .is_some_and(|leg| leg.remote_registered)
            && let Some(dialog) = self.legs.get_dialog(&pending.agent_leg)
            && let Some(gateway) = &self.server.rwi_gateway
            && let Some(release) = gateway.read().blind_transfer_release(&transfer)
        {
            self.blind_release_byes.insert(dialog.id(), release.clone());
            blind_release = Some(release);
        }
        if virtual_transferor {
            self.release_virtual_transfer_agent(&pending.agent_leg).await;
        } else {
            self.release_api_transfer_agent_leg(&pending.agent_leg).await;
        }
        if let Some(blind_transfer_release) = blind_release {
            self.emit_typed_rwi_event(&crate::rwi::event::BlindTransferDispatched {
                transfer,
                blind_transfer_release,
            });
        } else {
            self.emit_typed_rwi_event(&transfer);
        }
    }

    /// A routed IVR jump (`_ivr_resume` route-point jump) answered: bridge the
    /// customer onto the jump target, hand the lifecycle over, and release the
    /// transferor. Any gate that fails tears the target leg down and falls
    /// back to the IVR app (`fail_routed_jump`).
    pub(super) async fn complete_routed_jump(
        &mut self,
        mut pending: PendingCustomerTransferRelease,
        answer_sdp: Option<String>,
    ) -> Result<()> {
        let jump = pending
            .routed_jump
            .take()
            .expect("routed IVR jump");
        let customer = &pending.customer_leg;
        let target = &pending.target_leg;

        // A 200 alone cannot complete the handoff. Both parties must still
        // be available and the media bridge must use the negotiated target.
        let ready = answer_sdp.is_some()
            && self
                .legs
                .get_dialog(target)
                .is_some_and(|dialog| !dialog.state().is_terminated())
            && self
                .legs
                .get_dialog(customer)
                .is_none_or(|dialog| !dialog.state().is_terminated())
            && self
                .legs
                .media_leg(target)
                .is_some_and(|peer| peer.negotiated().is_some())
            && self
                .legs
                .media_leg(customer)
                .is_some_and(|peer| peer.negotiated().is_some())
            && self.legs.get(customer).is_some_and(|leg| {
                matches!(leg.state, LegState::Connected | LegState::Hold)
            });
        if !ready {
            let _ = self
                .handle_remove_leg(target.clone(), Some("missing_transfer_media".into()))
                .await;
            return self
                .fail_routed_jump(jump, anyhow!("Routed IVR jump has no usable SIP answer"))
                .await;
        }

        if self
            .legs
            .get(customer)
            .is_some_and(|leg| leg.state == LegState::Hold)
        {
            self.handle_unhold(customer.clone()).await.ok();
        }
        if let Some(sdp) = answer_sdp {
            self.legs.set_answer(target.clone(), sdp);
        }
        self.mark_leg_connected_if_not_held(target);
        if !self.setup_bridge(customer.clone(), target.clone()).await
            || !(self.bridge.active && self.bridge.legs.len() == 2)
        {
            let _ = self
                .handle_remove_leg(target.clone(), Some("transfer_bridge_failed".into()))
                .await;
            return self
                .fail_routed_jump(jump, anyhow!("Could not bridge the routed IVR jump"))
                .await;
        }

        self.track_routed_leg_hints(jump.hints);
        self.meta.transfer_return_app = None;
        self.meta.transfer_in_progress = false;
        self.meta.ivr_flow_suspended = false;
        self.meta.ever_connected_callee = true;
        self.mark_transferred_with(Some(
            serde_json::json!({ "target": pending.target_display, "kind": "sip" }),
        ));
        self.sync_rtp_timeout_pause();

        let transition_id = jump
            .params
            .get("handoff_id")
            .filter(|id| !id.is_empty());
        let source_node = pending
            .transfer_source
            .as_ref()
            .and_then(|source| source.ivr_node_id.as_ref());
        if let Some(id) = transition_id {
            self.extensions.write().insert(crate::rwi::event::IvrJumpResult {
                id: id.clone(),
                target: pending.target_display.clone(),
                node: source_node.cloned().unwrap_or_default(),
                answered_at: chrono::Utc::now().to_rfc3339(),
            });
        }
        let transfer = crate::rwi::CallTransferred {
            call_id: self.context.session_id.to_string(),
            transfer_target: Some(pending.target_display.clone()),
            transfer_target_type: Some("sip".to_string()),
            transfer_source: pending.transfer_source,
            direction: self.transfer_event_direction(),
        };
        if let Some(id) = transition_id {
            self.emit_typed_rwi_event(&crate::rwi::event::IvrJumpTransferred {
                transfer,
                handoff_id: id,
            });
        } else if let Some(seat_transfer_release) = self
            .commit_seat_transfer(&pending.agent_leg, &transfer)
        {
            self.register_seat_release_bye(&pending.agent_leg, Some(seat_transfer_release.clone()));
            self.emit_typed_rwi_event(&crate::rwi::event::SeatTransferDispatched {
                transfer,
                seat_transfer_release,
            });
        } else {
            self.emit_typed_rwi_event(&transfer);
        }
        self.emit_suspended_flow_session_end(crate::call::app::ivr::provider::SessionEndReason {
            reason: crate::call::app::ivr::provider::SessionEndTag::Transfer,
            detail: Some(pending.target_display.clone()),
        })
        .await;

        // Send the result to the requester before releasing the old leg.
        self.complete_suspended_ivr_exec_transferred(pending.target_display.clone())
            .await;
        if pending.agent_leg != *customer
            && self.legs.get(&pending.agent_leg).is_some_and(|leg| {
                matches!(leg.state, LegState::Connected | LegState::Hold)
            })
        {
            self.release_api_transfer_agent_leg(&pending.agent_leg).await;
        }
        self.clear_agent_attribution();
        Ok(())
    }

    pub(super) async fn release_routed_jump_hints(&self, jump: RoutedJump) {
        self.release_unused_route_hints(jump.hints).await;
    }

    async fn release_unused_route_hints(&self, hints: Option<crate::config::DialplanHints>) {
        if let Some(hints) = hints
            && !hints.concurrency_holds.is_empty()
            && let Some(limiter) = self.server.frequency_limiter.as_ref()
        {
            crate::call::policy::PolicyGuard::release_concurrency_holds(
                &hints.concurrency_holds,
                limiter.as_ref(),
            )
            .await;
        }
    }

    async fn fail_routed_jump(&mut self, jump: RoutedJump, error: anyhow::Error) -> Result<()> {
        self.release_unused_route_hints(jump.hints).await;
        self.meta.transfer_in_progress = false;
        self.sync_rtp_timeout_pause();
        let result = self
            .try_route_point_fallback_or_terminate(
                error,
                &format!("toivr:{}", jump.route_point),
                &jump.params,
                jump.preserve_on_failure,
            )
            .await;
        if let Err(error) = &result {
            self.fail_suspended_ivr_handoff("handoff_start_failed", error.to_string())
                .await;
        } else {
            self.bind_suspended_ivr_exec_to_current_app().await;
            self.meta.ivr_flow_suspended = false;
        }
        result
    }

    /// Re-aim a pre-resolved location at the routed target: the jump INVITE
    /// must present the route table's destination/credentials/headers (and
    /// outbound trunk), not the bare route-point AOR.
    fn forward_transfer_location(
        location: &crate::call::Location,
        option: rsipstack::dialog::invitation::InviteOption,
        hints: Option<&crate::config::DialplanHints>,
    ) -> crate::call::Location {
        let mut routed = location.clone();
        routed.contact_raw = Some(option.callee.to_string());
        routed.aor = option.callee;
        routed.destination = option.destination;
        routed.credential = option.credential;
        routed.headers = option.headers;
        routed.outbound_trunk = hints
            .and_then(|hints| hints.extensions.get::<crate::call::OutboundTrunkContext>())
            .cloned();
        routed
    }

    /// Target leg failed/ended before answering: restore the original
    /// customer↔agent bridge so the call survives the failed transfer (the
    /// transferor was never released). Mirrors the restoration the command's
    /// error arm used to do for dial-issued failures.
    pub(super) async fn abort_pending_customer_transfer(
        &mut self,
        pending: PendingCustomerTransferRelease,
        reason: &str,
    ) {
        // A routed IVR jump that lost its target leg before answering is not
        // a restore — it falls back to the IVR app (or terminates per policy).
        if let Some(jump) = pending.routed_jump {
            let _ = self.fail_routed_jump(jump, anyhow!("{reason}")).await;
            return;
        }
        warn!(
            session_id = %self.id,
            target = %pending.target_display,
            %reason,
            "customer blind transfer target failed before answer; preserving the call"
        );
        self.meta.transfer_in_progress = false;
        self.sync_rtp_timeout_pause();
        // Virtual transferor (single-leg originate): the transferor never
        // left, so a failed target leaves the original single-leg call as it
        // was — clear the deferred customer↔target bridge instead of
        // re-arming (customer == agent would bridge a leg with itself).
        if self.virtual_transferor_session(&pending.agent_leg) {
            self.clear_bridge().await;
            self.update_media_path().await;
            return;
        }
        let agent_alive = self.legs.get(&pending.agent_leg).is_some_and(|leg| {
            matches!(leg.state, LegState::Connected | LegState::Hold)
        });
        let customer_alive = self.legs.get(&pending.customer_leg).is_some_and(|leg| {
            matches!(leg.state, LegState::Connected | LegState::Hold)
        });
        if agent_alive && customer_alive {
            self.setup_bridge(pending.customer_leg.clone(), pending.agent_leg.clone())
                .await;
            self.update_media_path().await;
            return;
        }
        if !agent_alive {
            // 发起即释放: the transferor already left at dial time — after a
            // failed target there is nobody left to serve the customer. End
            // the call cleanly instead of stranding them in an unbridged
            // session (blind-transfer semantics: no take-back).
            self.handle_hangup(&crate::call::domain::HangupCommand::all(
                Some(crate::callrecord::CallRecordHangupReason::Canceled),
                None,
            ))
            .await;
        }
    }

    /// Consult the route table for a blind-transfer B-leg target, mapping every
    /// result kind (unlike [`SipSession::route_originated_leg`], which drops
    /// queue/application results for ordinary dialed legs). Gated by the same
    /// `route_originated_calls` switch (global config or session dialplan
    /// override); when disabled the target is dialed as-is.
    async fn route_transfer_target_leg(
        &self,
        location: &crate::call::Location,
    ) -> Result<BlindTransferRoute> {
        if !self.route_originated_enabled() {
            return Ok(BlindTransferRoute::Dial(location.clone(), None));
        }
        let caller = match self.context.dialplan.caller.clone() {
            Some(c) => c,
            None => return Ok(BlindTransferRoute::Dial(location.clone(), None)),
        };
        let contact = self
            .server
            .contact_uri_for_location_with_network(
                location,
                self.context.dialplan.media.sip_contact.as_ref(),
                self.context.dialplan.media.external_ip.as_deref(),
            )
            .unwrap_or_else(|| caller.clone());
        // Carry original caller headers (X-CRM-*, X-CC-*, etc.) so header-based
        // match/rewrite rules behave like the inbound path.
        let carry_headers: Vec<rsipstack::sip::Header> = self
            .caller_dialog
            .as_ref()
            .map(|d| d.initial_request().headers.iter().cloned().collect())
            .unwrap_or_default();
        let routed_target = super::util::route_outbound_leg(
            &self.server,
            &location.aor,
            &caller,
            &contact,
            if carry_headers.is_empty() {
                None
            } else {
                Some(carry_headers)
            },
            self.context.cookie.clone(),
        )
        .await?;
        Self::transfer_route_from_result(location, routed_target)
    }

    fn transfer_route_from_result(
        location: &crate::call::Location,
        routed_target: Option<crate::config::RouteResult>,
    ) -> Result<BlindTransferRoute> {
        match routed_target {
            Some(crate::config::RouteResult::Forward(targets)) => {
                // Single-leg APIs use the first routed target.
                let crate::config::RouteTarget { option, hints, .. } = targets.into_iter().next()
                    .ok_or_else(|| anyhow!("routing returned no destinations"))?;
                let mut routed = location.clone();
                routed.aor = option.callee.clone();
                routed.destination = option.destination.clone();
                routed.credential = option.credential.clone();
                routed.headers = option.headers.clone();
                routed.contact_raw = Some(option.callee.to_string());
                routed.outbound_trunk = hints
                    .as_ref()
                    .and_then(|hints| {
                        hints
                            .extensions
                            .get::<crate::call::OutboundTrunkContext>()
                    })
                    .cloned();
                Ok(BlindTransferRoute::Dial(routed, hints))
            }
            Some(crate::config::RouteResult::NotHandled(_, hints)) => {
                let mut routed = location.clone();
                routed.outbound_trunk = hints
                    .as_ref()
                    .and_then(|hints| {
                        hints
                            .extensions
                            .get::<crate::call::OutboundTrunkContext>()
                    })
                    .cloned();
                Ok(BlindTransferRoute::Dial(routed, hints))
            }
            Some(crate::config::RouteResult::Queue { queue, hints, .. }) => {
                Ok(BlindTransferRoute::Queue { queue, hints })
            }
            Some(crate::config::RouteResult::Application {
                option,
                app_name,
                app_params,
                auto_answer,
                hints,
            }) => Ok(BlindTransferRoute::Application {
                option,
                app_name,
                app_params,
                auto_answer,
                hints,
            }),
            None => Ok(BlindTransferRoute::Dial(location.clone(), None)),
            Some(crate::config::RouteResult::Abort(code, reason)) => Err(anyhow!(
                "route aborted for transfer target: {} {}",
                code.code(),
                reason.unwrap_or_default()
            )),
        }
    }

    /// Hang up the B leg replaced by a blind transfer (the party the caller
    /// was talking to before the hand-off). Shared by the SIP-dial and
    /// routed-application paths.
    fn retire_replaced_blind_transfer_leg(
        &mut self,
        replaced_leg: LegId,
        replaced_dialog_id: Option<rsipstack::dialog::DialogId>,
    ) {
        if let Some(dialog_id) = replaced_dialog_id {
            if self.meta.connected_callee_dialog_id.as_ref() != Some(&dialog_id) {
                info!(session_id = %self.id, %dialog_id, "Hanging up replaced B-leg after blind transfer");
                self.pending_hangup.insert(dialog_id);
                // Queue agents can have dynamic leg IDs. Retire that
                // state too, without marking the new `callee` Ended.
                if replaced_leg != LegId::from("callee") {
                    self.update_leg_state(&replaced_leg, LegState::Ended);
                }
                self.record_leg_event(
                    &replaced_leg.0,
                    crate::callrecord::LegTimelineEventType::Removed,
                    None,
                    Some(serde_json::json!({ "reason": "replaced_by_blind_transfer" })),
                );
            }
        }
    }

    /// Start the application a blind-transfer target routed to, carrying the
    /// route option headers plus the current invocation headers (X-CRM-*,
    /// X-CC-*, ...) into the app's route context.
    async fn start_routed_blind_transfer_app(
        &self,
        app_name: &str,
        app_params: Option<serde_json::Value>,
        auto_answer: bool,
        option: rsipstack::dialog::invitation::InviteOption,
        target_uri: &str,
    ) -> Result<()> {
        let current_headers = self.current_invocation_sip_headers().await;
        let sip_headers = crate::call::app::merge_sip_headers(
            &current_headers,
            option.headers.as_deref().unwrap_or_default(),
        );
        let route_context = crate::call::app::AppRouteContext {
            callee: target_uri.to_string(),
            sip_headers,
            variables: HashMap::new(),
        };
        self.ensure_app_running_with_route_context(
            app_name,
            app_params,
            auto_answer,
            &format!("blind-transfer application '{app_name}'"),
            route_context,
        )
        .await
    }

    /// SIP headers of the currently running (or last) app invocation — used to
    /// carry caller context into routed application starts.
    async fn current_invocation_sip_headers(&self) -> HashMap<String, String> {
        self.app_runtime
            .current_app_invocation()
            .await
            .map(|context| context.sip_headers)
            .unwrap_or_else(|| {
                self.app_runtime
                    .app_context()
                    .map(|context| context.call_info.sip_headers.clone())
                    .unwrap_or_default()
            })
    }

    /// Emit `call_transferred` for a blind transfer completed via an
    /// in-session routed application hand-off, enriched with the flow origin
    /// stashed at transfer start. An agent-attributed transferor leg commits
    /// the seat-transfer release: the callback carries it and the leg's own
    /// hangup will repeat it (one seat release per transfer, order-free).
    pub(super) fn emit_blind_transfer_app_event(
        &self,
        transferor_leg: &LegId,
        target_uri: &str,
        target_type: &str,
    ) -> Option<crate::rwi::event::SeatTransferRelease> {
        let transfer = crate::rwi::CallTransferred {
            call_id: self.context.session_id.to_string(),
            transfer_target: Some(target_uri.to_string()),
            transfer_target_type: Some(target_type.to_string()),
            transfer_source: self.stashed_transfer_source(),
            direction: self.transfer_event_direction(),
        };
        if let Some(seat_transfer_release) = self.commit_seat_transfer(transferor_leg, &transfer) {
            self.emit_typed_rwi_event(&crate::rwi::event::SeatTransferDispatched {
                transfer,
                seat_transfer_release: seat_transfer_release.clone(),
            });
            Some(seat_transfer_release)
        } else {
            self.emit_typed_rwi_event(&transfer);
            None
        }
    }

    /// Register the committed seat release on the agent leg's cluster BYE so
    /// the leg-home node reports the identical object on its hangup. Same
    /// -node or already-terminated dialogs skip silently.
    pub(super) fn register_seat_release_bye(
        &mut self,
        agent_leg: &LegId,
        release: Option<crate::rwi::event::SeatTransferRelease>,
    ) {
        let Some(release) = release else { return };
        let Some(dialog) = self.legs.get_dialog(agent_leg) else {
            return;
        };
        if dialog.state().is_terminated() {
            return;
        }
        self.seat_release_byes.insert(dialog.id(), release);
    }


/// Read back the flow-origin snapshot stashed on the RWI call meta at
    /// transfer start ([`Self::stash_transfer_source`]).
    pub(super) fn stashed_transfer_source(&self) -> Option<crate::rwi::TransferSource> {
        let gw = self.server.rwi_gateway.as_ref()?;
        let g = gw.read();
        let stashed = g
            .meta_store
            .get_sync(&self.context.session_id.to_string())
            .and_then(|m| m.transfer_source);
        drop(g);
        // Agent-initiated transfers (agent phone REFERs during a plain
        // agent call) have no app context to snapshot. Fall back to the
        // call's own agent attribution — the transferring agent — so the
        // event still carries `source_type: "agent"` for consumers.
        stashed.or_else(|| {
            let agent_id = self.session_ext_get("agent_id")?;
            Some(crate::rwi::TransferSource {
                source_type: "agent".to_string(),
                name: None,
                ivr_node_id: None,
                agent_id: Some(agent_id),
                agent_name: self.session_ext_get("agent_name"),
            })
        })
    }

    /// Surface who handed the call to an IVR target so the successor's step
    /// provider can see it: `transferred_from` (feeds the existing
    /// `ProviderContext.transferred_from` field — `"ivr"` / `"queue"` /
    /// `"agent"`) plus `source_ivr` / `source_node` as plain passthrough
    /// variables. Without injection the successor is indistinguishable from
    /// a fresh call entry at the provider boundary.
    async fn inject_transfer_origin_params(
        &self,
        leg_id: &LegId,
        params: &mut HashMap<String, String>,
    ) {
        let source = match self.stashed_transfer_source() {
            Some(s) => Some(s),
            None => self.transfer_source_snapshot(leg_id).await,
        };
        if let Some(src) = source {
            params.insert("transferred_from".to_string(), src.source_type.clone());
            if let Some(ivr) = src.name {
                params.insert("source_ivr".to_string(), ivr);
            }
            if let Some(node) = src.ivr_node_id {
                params.insert("source_node".to_string(), node);
            }
        }
    }

    pub(crate) async fn handle_queue_transfer(
        &mut self,
        queue_name: &str,
        return_app: Option<ReturnTargetSpec>,
        target_overrides: Vec<String>,
        overflow_overrides: Option<crate::call::app::QueueOverflowOverrides>,
    ) -> Result<()> {
        // `queue:agent:<ext>` (P1b): direct dispatch to ONE call-center
        // agent; return_app degrades to the routed app when unavailable.
        if let Some(ext) = queue_name.strip_prefix("agent:").map(str::trim).filter(|s| !s.is_empty())
        {
            use crate::call::{DialStrategy, Location, QueuePlan};
            tracing::info!(
                extension = %ext,
                "handle_queue_transfer: synthesising queue plan for a specific agent"
            );
            let target = format!("agent:{ext}");
            let aor: rsipstack::sip::Uri = match target.parse() {
                Ok(aor) => aor,
                Err(e) => {
                    warn!(session_id = %self.id, %target, error = %e, "Invalid agent: queue target");
                    return self
                        .handle_queue_failure_fallback(
                            queue_name,
                            &format!("invalid target ({})", e),
                            "queue.start_failed",
                            return_app.as_ref(),
                        )
                        .await;
                }
            };
            let mut queue_plan = QueuePlan {
                dial_strategy: Some(DialStrategy::Sequential(vec![Location {
                    aor,
                    contact_raw: Some(target),
                    ..Default::default()
                }
                .into()])),
                queue_name: format!("agent:{ext}"),
                ..Default::default()
            }
            .with_default_hold_music(self.server.proxy_config.load().queue_wait_music());
            if let Some(spec) = &return_app {
                apply_return_app_fallback(&mut queue_plan, spec);
            }
            if let Err(e) = self.start_queue_app(queue_plan, overflow_overrides).await {
                warn!(session_id = %self.id, extension = %ext, error = %e, "Agent queue app failed to start; applying graceful fallback");
                return self
                    .handle_queue_failure_fallback(
                        queue_name,
                        &format!("start failed ({})", e),
                        "queue.start_failed",
                        return_app.as_ref(),
                    )
                    .await;
            }
            self.meta.transfer_return_app = self.resolve_return_app(return_app).await;
            Self::annotate_queue_return_origin(&mut self.meta.transfer_return_app, queue_name);
            return Ok(());
        }
        // `queue:skill-group:<id>` — direct ACD hand-off without a queue
        // definition: synthesise the plan from the skill group (mirrors
        // `QueuePlan::from_app_params`), so blind transfers can reach a
        // skill group with zero route/queue configuration.
        if let Some(sg_id) = queue_name
            .strip_prefix("skill-group:")
            .filter(|id| !id.trim().is_empty())
        {
            tracing::info!(
                skill_group = %sg_id,
                "handle_queue_transfer: synthesising queue plan from skill group"
            );
            let (mut queue_plan, _priority) =
                crate::call::QueuePlan::from_app_params(&serde_json::json!({
                    "queue": format!("skill-group:{sg_id}")
                }))?;
            queue_plan = queue_plan.with_default_hold_music(
                self.server.proxy_config.load().queue_wait_music(),
            );
            if let Some(spec) = &return_app {
                apply_return_app_fallback(&mut queue_plan, spec);
            }
            if let Err(e) = self.start_queue_app(queue_plan, overflow_overrides).await {
                warn!(session_id = %self.id, skill_group = %sg_id, error = %e, "Skill-group queue app failed to start; applying graceful fallback");
                return self
                    .handle_queue_failure_fallback(
                        queue_name,
                        &format!("start failed ({})", e),
                        "queue.start_failed",
                        return_app.as_ref(),
                    )
                    .await;
            }
            self.meta.transfer_return_app = self.resolve_return_app(return_app).await;
            Self::annotate_queue_return_origin(&mut self.meta.transfer_return_app, queue_name);
            return Ok(());
        }

        let queue_config = self
            .server
            .data_context
            .resolve_queue_config(queue_name)
            .await
            .map_err(|e| anyhow!("Failed to resolve queue config: {}", e))?;

        let queue_config = match queue_config {
            Some(config) => config,
            None => {
                // Queue configuration could not be resolved (e.g. a DB-backed
                // queue id that is not loaded). Returning a bare error here
                // leaves the caller in dead air — the session loop only logs it
                // as a WARN and the IVR app has already exited. Apply a graceful
                // fallback instead: record a trace event, then either return to
                // the app named by `return_app`, or play the service-unavailable
                // announcement and hang up (mirroring the queue app's own
                // fallback).
                return self
                    .handle_queue_failure_fallback(
                        queue_name,
                        "not found",
                        "queue.not_found",
                        return_app.as_ref(),
                    )
                    .await;
            }
        };

        let mut queue_plan = queue_config
            .to_queue_plan()
            .map_err(|e| anyhow!("Invalid queue config: {}", e))?;

        // The resolved config may not carry an internal `name` (e.g. a
        // skill-group queue synthesized on the fly). The reference IS the
        // queue identity in that case — backfill it so QueueApp writes
        // `meta.queue_name`, CDR `queue_id` and post-call hooks (CSAT) all
        // see the real queue instead of an empty string.
        if queue_plan.queue_name.is_empty() {
            queue_plan.queue_name = queue_name.to_string();
        }

        if !target_overrides.is_empty() {
            use crate::call::{DialStrategy, Location};
            let mut locations = Vec::new();
            for target in &target_overrides {
                let trimmed = target.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let location = if trimmed.starts_with("skillgroup:") {
                    let id = trimmed
                        .strip_prefix("skillgroup:")
                        .unwrap_or(trimmed)
                        .trim();
                    Location {
                        aor: rsipstack::sip::Uri::try_from(format!("skill-group:{}", id))
                            .map_err(|e| anyhow!("invalid target '{}': {}", trimmed, e))?,
                        contact_raw: Some(trimmed.to_string()),
                        ..Default::default()
                    }
                } else {
                    let uri = rsipstack::sip::Uri::try_from(trimmed)
                        .map_err(|e| anyhow!("invalid target '{}': {}", trimmed, e))?;
                    Location {
                        aor: uri.clone(),
                        contact_raw: Some(uri.to_string()),
                        ..Default::default()
                    }
                };
                locations.push(location);
            }
            if !locations.is_empty() {
                info!(session_id = %self.id,
                    overrides = %locations.len(),
                    "Queue transfer: overriding targets from query params"
                );
                queue_plan.dial_strategy = Some(DialStrategy::Sequential(locations.into_iter().map(Into::into).collect()));
            }
        }

        // If return_app is set, override the fallback so that on queue
        // failure the caller is transferred back to the return app.
        if let Some(spec) = &return_app {
            let fallback_endpoint = match spec.app_name.as_str() {
                "ivr" => {
                    let ivr_name = spec.target.as_deref().unwrap_or("");
                    info!(session_id = %self.id,
                        queue = %queue_name,
                        ivr = %ivr_name,
                        "Queue transfer: will return to IVR on fallback"
                    );
                    crate::call::TransferEndpoint::Ivr(ivr_name.to_string())
                }
                "voicemail" => {
                    let ext = spec.target.as_deref().unwrap_or("");
                    crate::call::TransferEndpoint::Voicemail(ext.to_string())
                }
                "queue" => {
                    let name = spec.target.as_deref().unwrap_or("");
                    crate::call::TransferEndpoint::Queue(name.to_string())
                }
                "conference" => {
                    let id = spec.target.as_deref().unwrap_or("");
                    crate::call::TransferEndpoint::Conference(id.to_string())
                }
                _ => {
                    // See the endpoint mapping above: IVR re-enters routing.
                    let target = spec.target.as_deref().unwrap_or(&spec.app_name);
                    crate::call::TransferEndpoint::Ivr(target.to_string())
                }
            };
            queue_plan.fallback = Some(crate::call::QueueFallbackAction::Failure(
                crate::call::FailureAction::Transfer(fallback_endpoint),
            ));
        }

        if let Err(e) = self.start_queue_app(queue_plan, overflow_overrides).await {
            warn!(session_id = %self.id, queue = %queue_name, error = %e, "Queue app failed to start; applying graceful fallback");
            return self
                .handle_queue_failure_fallback(
                    queue_name,
                    &format!("start failed ({})", e),
                    "queue.start_failed",
                    return_app.as_ref(),
                )
                .await;
        }

        // Store the resolved return app on meta so that when the connected
        // agent (B‑leg) hangs up, the session returns the caller to the app
        // instead of tearing down the call.
        self.meta.transfer_return_app = self.resolve_return_app(return_app).await;
        Self::annotate_queue_return_origin(&mut self.meta.transfer_return_app, queue_name);
        info!(session_id = %self.id, queue = %queue_name, return_app = ?self.meta.transfer_return_app, "Queue transfer completed: queue app started");
        Ok(())
    }

    /// Graceful fallback when a queue cannot be serviced: record an error
    /// trace, then either return to the app named by `return_app` (if set) or
    /// play the service-unavailable announcement and hang up. Shared by the
    /// queue-not-found and queue-app-start-failure paths so the caller is never
    /// left in dead air after the IVR has already handed the call over.
    async fn handle_queue_failure_fallback(
        &mut self,
        queue_name: &str,
        reason: &str,
        code: &str,
        return_app: Option<&ReturnTargetSpec>,
    ) -> Result<()> {
        let info = crate::call_errors::registry()
            .find(code)
            .unwrap_or(&crate::proxy::proxy_call::error_catalog::QUEUE_NOT_FOUND);
        self.meta.error_code = Some(info);
        let detail = serde_json::json!({
            "queue": queue_name,
            "reason": reason,
        });
        self.record_trace(
            crate::call_errors::TraceEvent::new(
                crate::call_errors::TraceKind::Queue,
                format!("Queue '{}' {} — using fallback", queue_name, reason),
            )
            .severity(info.severity)
            .code(info.code)
            .detail(detail.clone()),
        );
        self.emit_typed_rwi_event(&crate::rwi::CallError {
            call_id: self.context.session_id.clone(),
            session_id: Some(self.context.session_id.clone()),
            stage: "queue".to_string(),
            app: info.app.to_string(),
            code: info.code.to_string(),
            severity: info.severity.as_str().to_string(),
            message: format!("Queue '{}' {}", queue_name, reason),
            sip_status: info.sip_status,
            detail: Some(detail),
        });

        if let Some(spec) = return_app {
            info!(
                session_id = %self.id,
                queue = %queue_name,
                app = %spec.app_name,
                target = ?spec.target,
                "Queue failed; returning to app"
            );
            let mut resolved = self.resolve_return_app(Some(spec.clone())).await;
            Self::annotate_queue_return_origin(&mut resolved, queue_name);
            if let Some(rspec) = resolved {
                let result = self
                    .ensure_app_running(
                        &rspec.app_name,
                        Some(rspec.params),
                        &format!("Return app '{}' (queue failed)", rspec.app_name),
                    )
                    .await;
                if result.is_ok() {
                    // Flow resumed — the return app owns the lifecycle now.
                    self.bind_suspended_ivr_exec_to_current_app().await;
                    self.meta.ivr_flow_suspended = false;
                }
                return result;
            }
        }

        warn!(
            session_id = %self.id,
            queue = %queue_name,
            "Queue failed; playing service-unavailable announcement and hanging up"
        );
        let fallback_plan = crate::call::QueuePlan {
            queue_name: queue_name.to_string(),
            voice_prompts: Some(crate::call::VoicePrompts {
                busy_prompt: Some(crate::call::DEFAULT_QUEUE_FAILURE_AUDIO.to_string()),
                ..crate::call::VoicePrompts::default()
            }),
            ..crate::call::QueuePlan::default()
        };
        self.start_queue_app(fallback_plan, None).await
    }

    pub(super) async fn transfer_app_route_context(
        &self,
        target: &str,
        variables: HashMap<String, String>,
        headers: &HashMap<String, String>,
    ) -> crate::call::app::AppRouteContext {
        let invocation = self.app_runtime.current_app_invocation().await;
        let current_headers = invocation
            .map(|context| context.sip_headers)
            .unwrap_or_else(|| {
                self.app_runtime
                    .app_context()
                    .map(|context| context.call_info.sip_headers.clone())
                    .unwrap_or_default()
            });
        let headers = headers
            .iter()
            .map(|(name, value)| rsipstack::sip::Header::Other(name.clone(), value.clone()))
            .collect::<Vec<_>>();
        crate::call::app::AppRouteContext {
            callee: target.to_string(),
            sip_headers: crate::call::app::merge_sip_headers(&current_headers, &headers),
            variables,
        }
    }

    async fn route_point_handoff(
        &mut self,
        route_point: &str,
        variables: &HashMap<String, String>,
        transfer_headers: &HashMap<String, String>,
        prepared_route: Option<crate::config::RouteResult>,
        preserve_on_failure: bool,
    ) -> Result<RoutePointHandoff> {
        let caller = self
            .context
            .dialplan
            .caller
            .clone()
            .ok_or_else(|| anyhow!("route-point transfer has no caller identity"))?;
        let mut route_context = self
            .transfer_app_route_context(route_point, variables.clone(), transfer_headers)
            .await;
        let routed = if let Some(route) = prepared_route {
            Some(route)
        } else {
            let carry_headers = route_context
                .sip_headers
                .iter()
                .map(|(name, value)| rsipstack::sip::Header::Other(name.clone(), value.clone()))
                .collect::<Vec<_>>();
            self.resolve_route_point(route_point, &caller, Some(carry_headers))
                .await?
        };

        match routed {
            Some(crate::config::RouteResult::Application {
                option,
                app_name,
                app_params,
                auto_answer,
                hints,
            }) => {
                self.track_routed_leg_hints(hints);
                let routed_headers = crate::call::app::merge_sip_headers(
                    &route_context.sip_headers,
                    option.headers.as_deref().unwrap_or_default(),
                );
                let transfer_headers = transfer_headers
                    .iter()
                    .map(|(name, value)| rsipstack::sip::Header::Other(name.clone(), value.clone()))
                    .collect::<Vec<_>>();
                route_context.sip_headers =
                    crate::call::app::merge_sip_headers(&routed_headers, &transfer_headers);
                if let Err(error) = self
                    .ensure_app_running_with_route_context(
                        &app_name,
                        app_params,
                        auto_answer,
                        &format!("route-point application '{app_name}'"),
                        route_context,
                    )
                    .await
                {
                    return self
                        .try_route_point_fallback_or_terminate(
                            error,
                            &format!("toivr:{route_point}"),
                            variables,
                            preserve_on_failure,
                        )
                        .await
                        .map(|()| RoutePointHandoff::Application);
                }
                Ok(RoutePointHandoff::Application)
            }
            Some(crate::config::RouteResult::Abort(code, reason)) => {
                let status = code.code();
                if preserve_on_failure {
                    return Err(anyhow!("route aborted for IVR route point: {status}"));
                }
                self.terminate_route_point_handoff(
                    anyhow!(
                        "route aborted for IVR route point: {} {}",
                        status,
                        reason.unwrap_or_default()
                    ),
                    super::util::sip_status_to_hangup_reason(status),
                    Some(status),
                )
                .await
                .map(|()| RoutePointHandoff::Application)
            }
            Some(crate::config::RouteResult::Forward(targets)) => {
                // `_ivr_resume` + a dialable destination = routed IVR jump:
                // the customer leg anchors onto the route target and the tree
                // hands its lifecycle over (no toivr re-start). The hints ride
                // the jump (tracked on completion, released on failure) —
                // NOT tracked here.
                if variables.get("_ivr_resume").is_some_and(|value| value == "1")
                    && let Some(position) =
                        targets.iter().position(|target| target.option.destination.is_some())
                {
                    let mut targets = targets;
                    let target = targets.swap_remove(position);
                    return Ok(RoutePointHandoff::Forward(target.option, target.hints));
                }
                // A transfer uses a single routed target.
                self.track_routed_leg_hints(
                    targets.into_iter().next().and_then(|target| target.hints),
                );
                self.try_route_point_fallback_or_terminate(
                    anyhow!("route point did not resolve to an application"),
                    &format!("toivr:{route_point}"),
                    variables,
                    preserve_on_failure,
                )
                .await
                .map(|()| RoutePointHandoff::Application)
            }
            Some(crate::config::RouteResult::NotHandled(_, hints)) => {
                self.track_routed_leg_hints(hints);
                self.try_route_point_fallback_or_terminate(
                    anyhow!("route point did not resolve to an application"),
                    &format!("toivr:{route_point}"),
                    variables,
                    preserve_on_failure,
                )
                .await
                .map(|()| RoutePointHandoff::Application)
            }
            Some(crate::config::RouteResult::Queue { hints, .. }) => {
                self.track_routed_leg_hints(hints);
                self.try_route_point_fallback_or_terminate(
                    anyhow!("route point resolved to an unsupported queue"),
                    &format!("toivr:{route_point}"),
                    variables,
                    preserve_on_failure,
                )
                .await
                .map(|()| RoutePointHandoff::Application)
            }
            None => {
                self.try_route_point_fallback_or_terminate(
                    anyhow!("route point was not handled"),
                    &format!("toivr:{route_point}"),
                    variables,
                    preserve_on_failure,
                )
                .await
                .map(|()| RoutePointHandoff::Application)
            }
        }
    }

    async fn try_route_point_fallback_or_terminate(
        &mut self,
        error: anyhow::Error,
        route_point: &str,
        variables: &HashMap<String, String>,
        preserve_on_failure: bool,
    ) -> Result<()> {
        match self
            .try_ivr_fallback_after_start_failure(error, route_point, variables)
            .await
        {
            Ok(()) => Ok(()),
            Err(error) => {
                // A failed API handoff leaves the original conversation intact.
                // Terminal IVR-internal transfers retain their existing policy.
                if preserve_on_failure {
                    return Err(error);
                }
                let failure = crate::call::app::error_catalog::IVR_START_FAILED;
                self.terminate_route_point_handoff(
                    error,
                    failure.hangup_reason.clone(),
                    failure.sip_status,
                )
                .await
            }
        }
    }

    async fn terminate_route_point_handoff(
        &mut self,
        error: anyhow::Error,
        reason: crate::callrecord::CallRecordHangupReason,
        code: Option<u16>,
    ) -> Result<()> {
        let hangup = self
            .handle_hangup(&crate::call::domain::HangupCommand::all(Some(reason), code))
            .await;
        if !hangup.success {
            return Err(anyhow!(
                "{}; terminal hangup failed: {}",
                error,
                hangup.message.unwrap_or_default()
            ));
        }
        Err(error)
    }

    /// Resolve a raw [`ReturnTargetSpec`] (extracted from query params) into a
    /// concrete [`ReturnAppSpec`] ready to be stored on `CallMeta`.
    ///
    /// For `"ivr"` apps the `target` field is resolved through
    /// `data_context.resolve_ivr_file`.  For all other apps the params
    /// HashMap is serialised to JSON as-is.
    async fn resolve_return_app(&self, raw: Option<ReturnTargetSpec>) -> Option<ReturnAppSpec> {
        let spec = raw?;
        match spec.app_name.as_str() {
            "ivr" => {
                let ivr_name = spec.target.as_deref().unwrap_or("default");
                let ivr_file = self.server.data_context.resolve_ivr_file(ivr_name).await;
                let mut extra = spec.params;
                // Lifecycle marker: `return_ivr_resume=1` (appended by the
                // step-IVR executor's return-app query helpers) means the
                // return IVR resumes the SAME logical flow — translate it to
                // the `ivr_params.ivr_resumed` key the executor consumes.
                if extra.remove("return_ivr_resume").as_deref() == Some("1") {
                    extra.insert("ivr_resumed".to_string(), "1".to_string());
                }
                Some(ReturnAppSpec::ivr(ivr_file, extra))
            }
            _ => {
                let mut params = serde_json::Map::new();
                if let Some(t) = spec.target {
                    params.insert("target".into(), serde_json::Value::String(t));
                }
                for (k, v) in spec.params {
                    params.insert(k, serde_json::Value::String(v));
                }
                Some(ReturnAppSpec {
                    app_name: spec.app_name,
                    params: serde_json::Value::Object(params),
                })
            }
        }
    }

    /// Annotate a resolved IVR return spec with the queue origin: the return
    /// IVR re-enters FROM this queue, so its step provider sees
    /// `transferred_from="queue"` (feeds the `ProviderContext.transferred_from`
    /// field) plus `source_queue` as a passthrough variable. Bridge returns
    /// carry no queue context and stay distinguished by `ivr_resumed` alone.
    fn annotate_queue_return_origin(spec: &mut Option<ReturnAppSpec>, queue_name: &str) {
        if let Some(spec) = spec
            && spec.app_name == "ivr"
            && let Some(obj) = spec.params.as_object_mut()
        {
            let ivp = obj
                .entry("ivr_params")
                .or_insert_with(|| serde_json::json!({}));
            if let Some(ivp) = ivp.as_object_mut() {
                ivp.insert("transferred_from".to_string(), serde_json::json!("queue"));
                ivp.insert("source_queue".to_string(), serde_json::json!(queue_name));
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn start_ivr_app(
        &self,
        ivr_name: &str,
        query_params: HashMap<String, String>,
    ) -> Result<()> {
        self.start_ivr_app_with_context(ivr_name, query_params, None)
            .await
    }

    async fn start_ivr_app_with_context(
        &self,
        ivr_name: &str,
        query_params: HashMap<String, String>,
        route_context: Option<crate::call::app::AppRouteContext>,
    ) -> Result<()> {
        let ivr_file = self.server.data_context.resolve_ivr_file(ivr_name).await;
        info!(session_id = %self.id, ivr = %ivr_name, file = %ivr_file, "Starting IVR application");
        // Remember the IVR short code so a later queue dispatch can inject
        // `User-to-User` `ivr=`.
        self.session_ext_set("ivr", ivr_name);
        let mut app_params = serde_json::json!({"file": ivr_file});
        if !query_params.is_empty() {
            app_params["ivr_params"] = serde_json::json!(query_params);
        }
        let started = if let Some(context) = route_context {
            self.ensure_app_running_with_route_context(
                "ivr",
                Some(app_params),
                true,
                &format!("IVR '{}'", ivr_name),
                context,
            )
            .await
        } else {
            self.ensure_app_running("ivr", Some(app_params), &format!("IVR '{}'", ivr_name))
                .await
        };
        let result = match started {
            Ok(()) => Ok(()),
            Err(e) => {
                self.try_ivr_fallback_after_start_failure(e, ivr_name, &query_params)
                    .await
            }
        };
        if result.is_ok() {
            self.bind_suspended_ivr_exec_to_current_app().await;
        }
        result
    }

    /// When starting a named IVR fails, try once more with `[proxy.ivr_fallback]`.
    pub(crate) async fn try_ivr_fallback_after_start_failure(
        &self,
        original: anyhow::Error,
        failed_ivr: &str,
        query_params: &HashMap<String, String>,
    ) -> Result<()> {
        use crate::call::app::ivr::fallback::{self, IVR_FALLBACK_USED_KEY};

        let already_used = query_params
            .get(IVR_FALLBACK_USED_KEY)
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
            || self
                .app_runtime
                .app_context()
                .and_then(|ctx| {
                    ctx.session_vars
                        .get(IVR_FALLBACK_USED_KEY)
                        .map(|e| e.value().clone())
                })
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
        if already_used {
            return Err(original);
        }

        let proxy_cfg = self.server.proxy_config.load();
        let Some(fb) = proxy_cfg
            .ivr_fallback
            .as_ref()
            .filter(|c| c.is_configured())
        else {
            return Err(original);
        };

        let invocation = self.app_runtime.current_app_invocation().await;
        let call_info = self
            .app_runtime
            .app_context()
            .map(|context| context.call_info.clone());
        let caller = call_info
            .as_ref()
            .map(|info| info.caller.clone())
            .unwrap_or_default();
        let callee = invocation
            .as_ref()
            .map(|context| context.callee.clone())
            .or_else(|| call_info.as_ref().map(|info| info.callee.clone()))
            .unwrap_or_default();
        let headers = invocation
            .map(|context| context.sip_headers)
            .or_else(|| call_info.map(|info| info.sip_headers));

        let Some(target) =
            fallback::resolve_fallback_target(fb, &caller, &callee, headers.as_ref())
        else {
            return Err(original);
        };

        if target == failed_ivr {
            return Err(original);
        }

        warn!(
            session_id = %self.id,
            error = %original,
            target = %target,
            "IVR start failed, retrying with ivr_fallback target"
        );

        if let Some(ctx) = self.app_runtime.app_context() {
            ctx.session_vars
                .insert(IVR_FALLBACK_USED_KEY.into(), "1".into());
        }

        let mut qp = query_params.clone();
        qp.insert(IVR_FALLBACK_USED_KEY.into(), "1".into());
        let ivr_file = self.server.data_context.resolve_ivr_file(&target).await;
        let mut app_params = serde_json::json!({"file": ivr_file});
        app_params["ivr_params"] = serde_json::json!(qp);
        self.ensure_app_running(
            "ivr",
            Some(app_params),
            &format!("IVR fallback '{}'", target),
        )
        .await
    }

    pub(crate) async fn start_voicemail_app(&mut self, extension: &str) -> Result<()> {
        info!(session_id = %self.id, extension = %extension, "Starting voicemail application");
        self.record_trace(
            crate::call_errors::TraceEvent::new(
                crate::call_errors::TraceKind::Voicemail,
                format!("Voicemail: caller routed to mailbox '{}'", extension),
            )
            .severity(crate::call_errors::ErrSeverity::Info),
        );
        let params = Some(serde_json::json!({"extension": extension}));
        self.ensure_app_running(
            "voicemail",
            params,
            &format!("voicemail for '{}'", extension),
        )
        .await
    }

    /// Start a conference app that joins the session into the given conference room.
    pub(crate) async fn start_conference_app(&self, conf_id: &str) -> Result<()> {
        info!(session_id = %self.id, conf_id = %conf_id, "Starting conference application");
        let params = Some(serde_json::json!({"id": conf_id}));
        let result = self
            .ensure_app_running("conference", params, &format!("conference '{}'", conf_id))
            .await;
        // The conference app's `on_enter` only QUEUES `Answer`; the room join
        // must be queued BEHIND it so the leg is Connected and its media tracks
        // exist when the join runs (same ordering the dialplan `app=conference`
        // path uses). Without this the transfer path started the app but never
        // joined the room (no `conference_joined`).
        if result.is_ok() {
            Self::send_or_log_cmd(
                &self.cmd_tx,
                crate::call::domain::CallCommand::JoinConference {
                    conf_id: conf_id.to_string(),
                },
                "queue JoinConference",
                &self.context.session_id.to_string(),
            );
        }
        result
    }

    /// Start the realtime (AI voice) app with a configured `[[realtime]]`
    /// preset. Credentials are resolved from config — the preset name is the
    /// only thing that travels through the transfer target.
    pub(crate) async fn start_realtime_app(&self, preset: &str) -> Result<()> {
        info!(session_id = %self.id, preset = %preset, "Starting realtime application");
        let params = Some(serde_json::json!({"preset": preset}));
        self.ensure_app_running("realtime", params, &format!("realtime preset '{}'", preset))
            .await
    }

    /// Establish a WebSocket + PCM real‑time bridge to an external VoIP endpoint.
    ///
    /// Full‑duplex audio bridge between the SIP call leg and a WebSocket carrying
    /// raw PCM16 (i16 little‑endian, no framing header).
    ///
    /// ┌──────────────────────────────────────────────────────────────────┐
    /// │  SipSession                                                     │
    /// │  ┌──── forward_loop ─────────────────────────────────────────┐  │
    /// │  │ WS raw PCM16 → buffer → resample → encode → audio_sender  │  │
    /// │  └────────────────────────────────────────────────────────────┘  │
    /// │  ┌──── reverse_loop ─────────────────────────────────────────┐  │
    /// │  │ audio_receiver → resample → raw PCM16 → WS send           │  │
    /// │  └────────────────────────────────────────────────────────────┘  │
    /// └──────────────────────────────────────────────────────────────────┘
    pub(crate) async fn connect_bridge(
        &mut self,
        leg_id: LegId,
        endpoint: String,
        _headers: HashMap<String, String>,
        sample_rate: u32,
        codec: String,
        timeout_ms: Option<u64>,
        return_app: Option<ReturnTargetSpec>,
        trace_context: Option<BridgeTraceContext>,
    ) -> Result<()> {
        info!(session_id = %self.id, %leg_id, endpoint = %endpoint, sample_rate, codec = %codec, "Connecting Bridge");

        // Arm the DTMF trace context BEFORE the media loops start so digits
        // arriving during the bridge are reported against the originating
        // IVR node (and buffered for the return-app flow).
        *self.bridge_trace_context.lock() = trace_context;
        self.bridge_dtmf_digits.lock().clear();

        // Captured for the spawn'd forward/reverse loops (self is moved).
        let session_id = self.id.to_string();

        // ── 1. Establish WebSocket connection ──────────────────────────
        // A default bound is mandatory: this runs inside `execute_command` on
        // the session's command loop, so an unbounded wait here freezes the
        // whole session — Hangup/BYE commands queue behind it and the call
        // cannot be hung up while the endpoint stays silent. The URI
        // `timeout_ms` parameter still overrides the default.
        const DEFAULT_BRIDGE_CONNECT_TIMEOUT_MS: u64 = 10_000;
        let ws_connect = tokio_tungstenite::connect_async(&endpoint);
        let (ws_stream, _) = {
            let ms = timeout_ms.unwrap_or(DEFAULT_BRIDGE_CONNECT_TIMEOUT_MS);
            tokio::time::timeout(Duration::from_millis(ms), ws_connect)
                .await
                .map_err(|_| anyhow!("Bridge connection timed out after {}ms", ms))?
                .map_err(|e| anyhow!("Failed to connect Bridge WebSocket: {}", e))?
        };
        info!(session_id = %self.id, endpoint = %endpoint, "Bridge WebSocket connected");
        let (mut ws_write, ws_read) = ws_stream.split();

        // Read and write the requested leg's own connection, regardless of
        // whether that endpoint is currently selected in a two-party bridge.
        let leg = self.media_leg(&leg_id).ok_or_else(|| anyhow!("No media endpoint for {}", leg_id))?;
        let pc = leg.pc().clone();
        let ws_sample_rate = if sample_rate == 0 { 8000 } else { sample_rate };
        let (end_tx, end_rx) = tokio::sync::oneshot::channel();
        let end_tx = std::sync::Mutex::new(Some(end_tx));
        let on_end: crate::media::egress::EgressEndCallback = std::sync::Arc::new(move |_| {
            if let Some(tx) = end_tx.lock().unwrap().take() { let _ = tx.send(()); }
        });
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        leg.play(Box::new(crate::media::audio_source::ChannelAudioSource::new(rx, ws_sample_rate)),
            false, Some(on_end)).await?;
        let forward_sink = tx;
        let pcm_ended_rx = Some(end_rx);

        // MediaBridge legs are authoritative for app-anchored calls because
        // Answer negotiation stores the actual negotiated codec/PT/DTMF profile there.
        // Keep the session SDP caches as a fallback for legacy peer paths.
        let negotiated_profile = leg.negotiated()
            .or_else(|| {
                self.legs
                    .get_answer(&leg_id)
                    .or_else(|| {
                        if leg_id.as_str() == "caller" {
                            self.media.answer.as_deref()
                        } else if leg_id.as_str() == "callee" {
                            self.media.callee_answer_sdp.as_deref()
                        } else {
                            None
                        }
                    })
                    .map(MediaNegotiator::extract_leg_profile)
            });

        // ── 2. Reverse decoder (per-packet PT → decoder) ─────────────────
        let negotiated_audio = negotiated_profile
            .as_ref()
            .and_then(|profile| profile.audio.as_ref())
            .map(|audio| {
                info!(
                    %leg_id,
                    negotiated_codec = ?audio.codec,
                    negotiated_pt = audio.payload_type,
                    negotiated_clock_rate = audio.clock_rate,
                    bridge_codec = %codec,
                    "voip_bridge using leg-negotiated codec/PT"
                );
                (audio.payload_type, audio.codec)
            });
        let mut reverse_decoder = BridgeReverseDecoder::new(
            negotiated_audio,
            leg.offered_audio_pt_map(),
            ws_sample_rate,
        );

        // ── 3. Cancellation token (parent = session cancel) ──────────
        let cancel_token = self.cancel_token.child_token();

        // ── 4. DTMF JSON text-frame channel ─────────────────────────
        let (dtmf_json_tx, mut dtmf_json_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        *self.bridge_dtmf_tx.write() = Some(dtmf_json_tx.clone());
        let bridge_dtmf_tx_state = self.bridge_dtmf_tx.clone();

        let cmd_tx_for_fwd = self.cmd_tx.clone();

        // ── 6. Forward loop: WS raw PCM16 → call ─────────────────────
        // The endpoint egress pipeline encodes PCM using its negotiated codec.
        let forward_cancel = cancel_token.child_token();
        let forward_handle = {
            let leg_id = leg_id.clone();
            let session_id = session_id.clone();
            crate::utils::spawn(async move {
                bridge_forward_loop(
                    ws_read,
                    forward_sink,
                    forward_cancel,
                    cmd_tx_for_fwd,
                    leg_id,
                    session_id,
                    ws_sample_rate,
                )
                .await
            })
        };

        // ── 7. Reverse loop: call audio → raw PCM16 → WS + DTMF JSON ─
        //     DTMF JSON comes from the session-level deduplicated event channel.
        let reverse_cancel = cancel_token.child_token();
        let reverse_handle = {
            let leg_id = leg_id.clone();
            let session_id = session_id.clone();
            crate::utils::spawn(async move {
                use rustrtc::media::MediaSample;

                // Capture audio track from PeerConnection
                let track = loop {
                    if let Some(t) = SipSession::find_audio_receiver_track(&pc).await {
                        break t;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    if reverse_cancel.is_cancelled() {
                        return;
                    }
                };

                let (drained, mut in_dtx) = drain_audio_track(track.as_ref(), &reverse_decoder);
                if drained > 0 {
                    tracing::debug!(
                        session_id = %session_id,
                        %leg_id,
                        drained_frames = drained,
                        "Bridge reverse loop drained stale buffered audio frames"
                    );
                }

                let frame_samples = ((ws_sample_rate as usize) * 20 / 1000).max(1);
                let silence_frame = bytes::Bytes::from(vec![0u8; frame_samples * 2]);
                let mut silence_interval = tokio::time::interval(Duration::from_millis(20));
                silence_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                loop {
                    let outbound = tokio::select! {
                        biased;
                        _ = reverse_cancel.cancelled() => {
                            info!(session_id = %session_id, %leg_id, "Bridge reverse loop cancelled");
                            break;
                        }
                        json = dtmf_json_rx.recv() => match json {
                            Some(json) => Some((Message::Text(json.into()), "Bridge WS DTMF json write failed")),
                            None => break,
                        },
                        sample = track.recv() => match sample {
                            Ok(MediaSample::Audio(frame)) => match frame
                                .payload_type
                                .and_then(|pt| reverse_decoder.decode(pt, &frame.data))
                            {
                                Some(ReverseAudio::Speech { samples, enter_silence }) => {
                                    let bytes = bytemuck::cast_slice::<i16, u8>(samples).to_vec();
                                    in_dtx = enter_silence;
                                    if in_dtx {
                                        silence_interval.reset();
                                    }
                                    Some((Message::Binary(bytes.into()), "Bridge reverse audio write failed"))
                                }
                                Some(ReverseAudio::Silence) => {
                                    if !in_dtx {
                                        in_dtx = true;
                                        silence_interval.reset_immediately();
                                    }
                                    None
                                }
                                None => None,
                            },
                            Ok(_) => None,
                            Err(e) => {
                                log_bridge_reverse_failure(&reverse_cancel, &session_id, &leg_id, &format!("Bridge reverse track error: {e}")).await;
                                break;
                            }
                        },
                        _ = silence_interval.tick(), if in_dtx => {
                            Some((Message::Binary(silence_frame.clone()), "Bridge reverse silence write failed"))
                        }
                    };

                    if let Some((msg, err_msg)) = outbound {
                        tokio::select! {
                            biased;
                            _ = reverse_cancel.cancelled() => break,
                            result = ws_write.send(msg) => {
                                if result.is_err() {
                                    log_bridge_reverse_failure(&reverse_cancel, &session_id, &leg_id, err_msg).await;
                                    break;
                                }
                            }
                        }
                    }
                }

                // Cleanup: clear bridge_dtmf_tx so SIP INFO no longer tries to forward
                *bridge_dtmf_tx_state.write() = None;
            })
        };

        // ── 8. Store bridge reference on session ─────────────────────
        // External voip bridge slot — see the field doc for why this must
        // never live in `conference_bridge`.
        self.external_bridge = Some(crate::proxy::proxy_call::media_state::ExternalBridgeHandle {
            cancel: cancel_token.clone(),
            kind: crate::proxy::proxy_call::media_state::ExternalBridgeKind::Voip,
            hangup_on_disconnect: false,
        });

        // ── 9. Write return app to CallMeta + spawn disconnect monitor ──
        //    The monitor always reports the disconnect (VoipBridgeClosed) so
        //    the session drops the handle and re-evaluates the media path;
        //    when a return app is configured it also starts it.
        let has_return_app = return_app.is_some();
        self.meta.transfer_return_app = self.resolve_return_app(return_app).await;
        let cancel = self.cancel_token.child_token();
        let tx = self.cmd_tx.clone();
        let mon_session_id = session_id.clone();
        let mon = crate::utils::spawn(async move {
            let bridge_disconnected = wait_for_bridge_disconnect(
                cancel.clone(),
                cancel_token,
                forward_handle,
                reverse_handle,
                pcm_ended_rx,
            )
            .await;
            if !bridge_disconnected {
                return;
            }
            let Some(tx) = tx else { return };
            if tx.send(CallCommand::VoipBridgeClosed).await.is_err() {
                return;
            }
            if has_return_app {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {}
                    result = tx.send(CallCommand::StartReturnApp) => {
                        if result.is_ok() {
                            info!(session_id = %mon_session_id, "Bridge disconnected; starting return app");
                        }
                    }
                }
            }
        });
        self.legs.push_task(leg_id.clone(), mon);

        info!(session_id = %self.id, %leg_id, endpoint = %endpoint, "Bridge established");
        // A real media bridge is now active between caller and endpoint — the
        // transfer window is over, restore normal RTP watchdog monitoring.
        self.meta.transfer_in_progress = false;
        self.sync_rtp_timeout_pause();
        Ok(())
    }

    pub(super) fn build_replaces_header(&self) -> Option<String> {
        let dialog_id = self.caller_dialog_id();

        let call_id = &dialog_id.call_id;
        let local_tag = &dialog_id.local_tag;
        let remote_tag = &dialog_id.remote_tag;

        if remote_tag.is_empty() {
            return None;
        }

        Some(format!(
            "{};to-tag={};from-tag={}",
            call_id, local_tag, remote_tag
        ))
    }

    pub(super) async fn handle_replace_transfer(
        &mut self,
        leg_id: LegId,
        target: String,
        callee_state_rx: &mut mpsc::UnboundedReceiver<DialogState>,
    ) -> Result<()> {
        let replaces = self
            .build_replaces_header()
            .ok_or_else(|| anyhow!("Cannot build Replaces header for current dialog"))?;
        let encoded_replaces = urlencoding::encode(&replaces).into_owned();

        let refer_target = if target.contains('?') {
            format!("{}&Replaces={}", target, encoded_replaces)
        } else {
            format!("{}?Replaces={}", target, encoded_replaces)
        };

        self.handle_blind_transfer(
            leg_id,
            refer_target,
            TransferDisposition::Detach,
            callee_state_rx,
            HashMap::new(),
        )
        .await
    }

    pub(super) async fn emit_refer_event(
        &self,
        sip_status: u16,
        reason: Option<String>,
        event_type: crate::call::domain::ReferNotifyEventType,
    ) {
        let event = crate::call::domain::ReferNotifyEvent {
            call_id: self.id.0.clone(),
            sip_status,
            reason,
            event_type,
        };
        let subscribers = self.server.transfer_notify_subscribers.lock().await;
        for tx in subscribers.iter() {
            let _ = tx.send(event.clone());
        }
    }

    pub(super) async fn handle_transfer_complete(&mut self, consult_leg: LegId) -> Result<()> {
        let caller = LegId::from("caller");
        if !matches!(self.require_leg(&consult_leg)?.state, LegState::Connected | LegState::Hold) {
            return Err(anyhow!("Consult leg has not answered"));
        }
        self.require_leg(&caller)?;
        let agent = self.resolve_transfer_leg();
        self.require_leg(&agent)?;
        // Validate peers before changing any routing or releasing the agent.
        for id in [&caller, &consult_leg] {
            if self.media_leg(id).and_then(|peer| peer.negotiated()).is_none() {
                return Err(anyhow!("Leg {} has no negotiated media", id));
            }
        }
        self.handle_leave_mixer().await?;
        // Reserve A-C before unhold, so automatic routing cannot resume A-B.
        self.bridge = crate::call::runtime::BridgeConfig::bridge(caller.clone(), consult_leg.clone());
        self.handle_unhold(caller.clone()).await?;
        self.handle_unhold(consult_leg.clone()).await?;
        if !self.setup_bridge(caller, consult_leg).await {
            return Err(anyhow!("Failed to connect transfer target"));
        }
        if let Some(dialog) = self.legs.get_dialog(&agent) {
            self.pending_hangup.insert(dialog.id());
        }
        self.update_leg_state(&agent, LegState::Ended);
        self.handle_remove_leg(agent, None).await?;
        self.mark_transferred_with(None);
        Ok(())
    }

    pub(super) async fn handle_transfer_cancel(&mut self, consult_leg: LegId) -> Result<()> {
        info!(session_id = %self.id, %consult_leg, "Canceling attended transfer");

        self.require_leg(&consult_leg)?;
        let caller = LegId::from("caller");
        let agent = self.resolve_transfer_leg();
        self.require_leg(&caller)?;
        self.require_leg(&agent)?;
        if consult_leg == caller || consult_leg == agent {
            return Err(anyhow!("Consult leg must differ from the original caller and agent"));
        }

        self.handle_leave_mixer().await?;
        // Select the original conversation before removal/unhold refreshes media.
        self.bridge = crate::call::runtime::BridgeConfig::bridge(caller.clone(), agent.clone());
        self.handle_remove_leg(consult_leg, None).await?;
        self.handle_unhold(caller.clone()).await?;
        self.handle_unhold(agent.clone()).await?;
        if !self.setup_bridge(caller, agent).await {
            return Err(anyhow!("Failed to restore caller-agent media"));
        }
        info!(session_id = %self.id, "Attended transfer canceled, original call resumed");

        Ok(())
    }

    pub(super) async fn handle_transfer_complete_cross_session(
        &mut self,
        from_session: String,
        leg_id: LegId,
        into_conference: String,
    ) -> Result<()> {
        info!(session_id = %self.id,
            from_session = %from_session,
            leg_id = %leg_id,
            into_conference = %into_conference,
            "Handling cross-session transfer completion"
        );

        if self.id.to_string() != from_session {
            self.forward_command(
                &from_session,
                CallCommand::TransferCompleteCrossSession {
                    from_session: from_session.clone(),
                    leg_id,
                    into_conference,
                },
                "forward cross-session transfer",
            )?;
            return Ok(());
        }

        let leg = self
            .legs
            .get(&leg_id)
            .ok_or_else(|| anyhow!("Leg {} not found in session {}", leg_id, from_session))?;

        info!(session_id = %self.id,
            session_id = %self.id,
            leg_id = %leg_id,
            leg_state = ?leg.state,
            "Found leg for cross-session migration"
        );

        // The media bridge registers the participant; pre-registration
        // would make the subsequent bridge creation fail as a duplicate.
        let participant_leg = self.participant_leg(&leg_id);
        self.try_start_and_store_bridge(
            &into_conference,
            &participant_leg,
            "conference media bridge",
        )
        .await?;

        self.update_leg_state(&leg_id, LegState::Hold);

        Ok(())
    }

    pub(super) async fn handle_bridge_cross_session(
        &mut self,
        session_a: String,
        leg_a: LegId,
        session_b: String,
        leg_b: LegId,
    ) -> Result<()> {
        let current_session = self.id.to_string();

        info!(session_id = %self.id,
            current_session = %current_session,
            session_a = %session_a,
            session_b = %session_b,
            "Handling cross-session P2P bridge"
        );

        let conf_id = if session_a < session_b {
            format!("p2p-bridge-{}-{}", session_a, session_b)
        } else {
            format!("p2p-bridge-{}-{}", session_b, session_a)
        };

        let (my_session, my_leg, other_session, _other_leg) = if current_session == session_a {
            (
                session_a.clone(),
                leg_a.clone(),
                session_b.clone(),
                leg_b.clone(),
            )
        } else if current_session == session_b {
            (
                session_b.clone(),
                leg_b.clone(),
                session_a.clone(),
                leg_a.clone(),
            )
        } else {
            let registry = &self.server.active_call_registry;
            if let Some(handle) = registry.get_handle(&session_a) {
                let session_a_clone = session_a.clone();
                handle
                    .send_command(CallCommand::BridgeCrossSession {
                        session_a,
                        leg_a: leg_a.clone(),
                        session_b,
                        leg_b: leg_b.clone(),
                    })
                    .map_err(|e| anyhow!("Failed to forward BridgeCrossSession: {}", e))?;
                info!(session_id = %self.id,
                    "Forwarded BridgeCrossSession to session_a {}",
                    session_a_clone
                );
            }
            return Ok(());
        };

        self.ensure_conference(&conf_id, None).await?;

        let participant_leg = LegId::new(format!("{}-{}", my_session, my_leg));
        self.try_start_and_store_bridge(&conf_id, &participant_leg, "P2P conference media bridge")
            .await?;

        if current_session == session_a {
            let registry = &self.server.active_call_registry;
            if let Some(handle) = registry.get_handle(&other_session) {
                let _ = handle.send_command(CallCommand::BridgeCrossSession {
                    session_a: session_a.clone(),
                    leg_a: leg_a.clone(),
                    session_b: session_b.clone(),
                    leg_b: leg_b.clone(),
                });
                info!(session_id = %self.id,
                    session_a = %session_a,
                    session_b = %session_b,
                    "Notified session_b to join P2P conference"
                );
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bridge_disconnect_cancels_blocked_peer_task() {
        let session_cancel = tokio_util::sync::CancellationToken::new();
        let bridge_cancel = session_cancel.child_token();
        let forward = crate::utils::spawn(async {});
        let reverse_cancel = bridge_cancel.child_token();
        let reverse = crate::utils::spawn(async move {
            reverse_cancel.cancelled().await;
        });

        let disconnected = tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_bridge_disconnect(session_cancel, bridge_cancel, forward, reverse, None),
        )
        .await
        .expect("bridge monitor must cancel the blocked peer task");

        assert!(disconnected);
    }

    #[test]
    fn await_result_forces_b2bua() {
        assert!(use_b2bua(true, TransferDisposition::AwaitResult));
        assert!(!use_b2bua(true, TransferDisposition::Detach));
    }

    // -------------------------------------------------------------------------
    // parse_transfer_target — pure-function dispatch tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_parse_transfer_target_queue_with_return_to_ivr() {
        let t = parse_transfer_target("queue:support?return_app=ivr&return_target=main");
        assert_eq!(
            t,
            TransferTarget::Queue {
                name: "support".to_string(),
                return_app: Some(ReturnTargetSpec {
                    app_name: "ivr".to_string(),
                    target: Some("main".to_string()),
                    params: HashMap::new(),
                }),
                target_overrides: vec![],
                overflow_overrides: None,
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_queue_without_return_to_ivr() {
        let t = parse_transfer_target("queue:support");
        assert_eq!(
            t,
            TransferTarget::Queue {
                name: "support".to_string(),
                return_app: None,
                target_overrides: vec![],
                overflow_overrides: None,
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_queue_whitespace_trimmed() {
        let t = parse_transfer_target("queue: sales ");
        assert_eq!(
            t,
            TransferTarget::Queue {
                name: "sales".to_string(),
                return_app: None,
                target_overrides: vec![],
                overflow_overrides: None,
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_queue_with_target_skillgroup() {
        let t = parse_transfer_target("queue:support?target=skillgroup:sales");
        assert_eq!(
            t,
            TransferTarget::Queue {
                name: "support".to_string(),
                return_app: None,
                target_overrides: vec!["skillgroup:sales".to_string()],
                overflow_overrides: None,
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_queue_with_target_sip_uri() {
        let t = parse_transfer_target("queue:support?target=sip:agent@pbx.com");
        assert_eq!(
            t,
            TransferTarget::Queue {
                name: "support".to_string(),
                return_app: None,
                target_overrides: vec!["sip:agent@pbx.com".to_string()],
                overflow_overrides: None,
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_queue_with_multiple_targets() {
        let t = parse_transfer_target(
            "queue:support?target=skillgroup:sales&target=skillgroup:support",
        );
        assert_eq!(
            t,
            TransferTarget::Queue {
                name: "support".to_string(),
                return_app: None,
                target_overrides: vec![
                    "skillgroup:sales".to_string(),
                    "skillgroup:support".to_string(),
                ],
                overflow_overrides: None,
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_queue_with_target_and_return_to_ivr() {
        let t = parse_transfer_target(
            "queue:support?target=skillgroup:sales&return_app=ivr&return_target=main_menu",
        );
        assert_eq!(
            t,
            TransferTarget::Queue {
                name: "support".to_string(),
                return_app: Some(ReturnTargetSpec {
                    app_name: "ivr".to_string(),
                    target: Some("main_menu".to_string()),
                    params: HashMap::new(),
                }),
                target_overrides: vec!["skillgroup:sales".to_string()],
                overflow_overrides: None,
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_queue_with_multiple_targets_and_return_to_ivr() {
        let t = parse_transfer_target(
            "queue:support?target=sip:a@pbx&target=sip:b@pbx&return_app=ivr&return_target=ivr_main",
        );
        assert_eq!(
            t,
            TransferTarget::Queue {
                name: "support".to_string(),
                return_app: Some(ReturnTargetSpec {
                    app_name: "ivr".to_string(),
                    target: Some("ivr_main".to_string()),
                    params: HashMap::new(),
                }),
                target_overrides: vec!["sip:a@pbx".to_string(), "sip:b@pbx".to_string()],
                overflow_overrides: None,
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_queue_overflow_overrides() {
        let t = parse_transfer_target(
            "queue:support?target=skillgroup:vip&overflow_group=support_l2&overflow_group=support_l3&overflow_after=30&overflow_mode=cumulative&overflow_wait=120",
        );
        match t {
            TransferTarget::Queue {
                name,
                target_overrides,
                overflow_overrides,
                ..
            } => {
                assert_eq!(name, "support");
                assert_eq!(target_overrides, vec!["skillgroup:vip".to_string()]);
                let o = overflow_overrides.expect("overflow overrides expected");
                assert_eq!(
                    o.groups,
                    vec!["support_l2".to_string(), "support_l3".to_string()]
                );
                assert_eq!(o.threshold_secs, Some(30));
                assert_eq!(o.max_wait_secs, Some(120));
                assert_eq!(
                    o.mode,
                    Some(crate::call::app::queue::EscalationMode::Cumulative)
                );
            }
            other => panic!("expected queue target, got {:?}", other),
        }
    }

    /// Sequential overflow via the transfer URI: `overflow_mode=sequential`
    /// with per-stage dwell in `overflow_after` (60s per stage).
    #[test]
    fn test_parse_transfer_target_queue_overflow_overrides_sequential() {
        let t = parse_transfer_target(
            "queue:support?overflow_group=l2&overflow_group=l3&overflow_after=60&overflow_mode=sequential&overflow_wait=600",
        );
        match t {
            TransferTarget::Queue {
                overflow_overrides, ..
            } => {
                let o = overflow_overrides.expect("overflow overrides expected");
                assert_eq!(o.groups, vec!["l2".to_string(), "l3".to_string()]);
                assert_eq!(o.threshold_secs, Some(60));
                assert_eq!(o.max_wait_secs, Some(600));
                assert_eq!(
                    o.mode,
                    Some(crate::call::app::queue::EscalationMode::Sequential),
                    "URI overflow_mode=sequential must parse to EscalationMode::Sequential"
                );
            }
            other => panic!("expected queue target, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_transfer_target_queue_overflow_comma_groups() {
        let t = parse_transfer_target("queue:support?overflow_group=a%20b,c&overflow_after=45");
        match t {
            TransferTarget::Queue {
                overflow_overrides, ..
            } => {
                let o = overflow_overrides.expect("expected overrides");
                assert_eq!(o.groups, vec!["a b".to_string(), "c".to_string()]);
                assert_eq!(o.threshold_secs, Some(45));
                assert_eq!(o.mode, None);
                assert_eq!(o.max_wait_secs, None);
            }
            other => panic!("expected queue target, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_transfer_target_queue_overflow_invalid_values_ignored() {
        let t = parse_transfer_target(
            "queue:support?overflow_after=abc&overflow_wait=-5&overflow_mode=bogus",
        );
        match t {
            TransferTarget::Queue {
                overflow_overrides, ..
            } => {
                // All values invalid → no overrides at all
                assert!(overflow_overrides.is_none());
            }
            other => panic!("expected queue target, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_transfer_target_queue_without_overflow() {
        let t = parse_transfer_target("queue:support?return_app=ivr&return_target=main");
        match t {
            TransferTarget::Queue {
                overflow_overrides, ..
            } => {
                assert!(overflow_overrides.is_none());
            }
            other => panic!("expected queue target, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_transfer_target_ivr() {
        let t = parse_transfer_target("ivr:main");
        assert_eq!(
            t,
            TransferTarget::Ivr {
                name: "main".to_string(),
                params: HashMap::new(),
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_route_point() {
        let t = parse_transfer_target("toivr:39230?order_id=order-001");
        assert_eq!(
            t,
            TransferTarget::RoutePoint {
                name: "39230".to_string(),
                params: HashMap::from([("order_id".to_string(), "order-001".to_string())]),
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_ivr_whitespace_trimmed() {
        let t = parse_transfer_target("ivr: welcome ");
        assert_eq!(
            t,
            TransferTarget::Ivr {
                name: "welcome".to_string(),
                params: HashMap::new(),
            }
        );
    }

    #[test]
    fn test_annotate_queue_return_origin_ivr_spec() {
        let mut spec = Some(ReturnAppSpec::ivr(
            "main-menu.toml",
            HashMap::from([("ivr_resumed".to_string(), "1".to_string())]),
        ));
        SipSession::annotate_queue_return_origin(&mut spec, "support");
        let s = spec.expect("spec stays present");
        assert_eq!(s.params["ivr_params"]["transferred_from"], "queue");
        assert_eq!(s.params["ivr_params"]["source_queue"], "support");
        assert_eq!(s.params["ivr_params"]["ivr_resumed"], "1");
    }

    #[test]
    fn test_annotate_queue_return_origin_skips_non_ivr_and_missing_ivr_params() {
        // Non-IVR return apps are untouched.
        let mut other = Some(ReturnAppSpec {
            app_name: "voicemail".to_string(),
            params: serde_json::json!({}),
        });
        SipSession::annotate_queue_return_origin(&mut other, "support");
        assert_eq!(other.unwrap().params, serde_json::json!({}));

        // IVR spec without ivr_params gets the object created.
        let mut bare = Some(ReturnAppSpec::ivr("bare.toml", HashMap::new()));
        SipSession::annotate_queue_return_origin(&mut bare, "sales");
        let s = bare.unwrap();
        assert_eq!(s.params["ivr_params"]["transferred_from"], "queue");
        assert_eq!(s.params["ivr_params"]["source_queue"], "sales");

        // `None` stays `None`.
        let mut none: Option<ReturnAppSpec> = None;
        SipSession::annotate_queue_return_origin(&mut none, "support");
        assert!(none.is_none());
    }

    #[test]
    fn test_parse_transfer_target_voicemail() {
        let t = parse_transfer_target("voicemail:1001");
        assert_eq!(
            t,
            TransferTarget::Voicemail {
                extension: "1001".to_string()
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_voicemail_whitespace_trimmed() {
        let t = parse_transfer_target("voicemail: 2001 ");
        assert_eq!(
            t,
            TransferTarget::Voicemail {
                extension: "2001".to_string()
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_empty_voicemail_suffix_falls_through_to_sip() {
        let t = parse_transfer_target("voicemail:");
        assert!(matches!(t, TransferTarget::Sip { .. }));
    }

    #[test]
    fn test_parse_transfer_target_sip_uri_passthrough() {
        let t = parse_transfer_target("sip:1001@pbx.local");
        assert_eq!(
            t,
            TransferTarget::Sip {
                uri: "sip:1001@pbx.local".to_string(),
                return_app: None,
                from_user: None,
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_extracts_from_user() {
        let t = parse_transfer_target("sip:room-123@pbx.example?from_user=relay-caller");
        assert_eq!(
            t,
            TransferTarget::Sip {
                uri: "sip:room-123@pbx.example".to_string(),
                return_app: None,
                from_user: Some("relay-caller".to_string()),
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_tel_uri_passthrough() {
        let t = parse_transfer_target("tel:+15551234567");
        assert_eq!(
            t,
            TransferTarget::Sip {
                uri: "tel:+15551234567".to_string(),
                return_app: None,
                from_user: None,
            }
        );
    }

    #[test]
    fn test_parse_transfer_target_bare_extension_gets_sip_prefix() {
        let t = parse_transfer_target("1001");
        assert_eq!(
            t,
            TransferTarget::Sip {
                uri: "sip:1001".to_string(),
                return_app: None,
                from_user: None,
            }
        );
    }

    /// An empty `queue:` suffix must NOT produce a Queue — it falls through to
    /// Sip so the caller gets a meaningful error from URI parsing rather than a
    /// silent no-op queue lookup.
    #[test]
    fn test_parse_transfer_target_empty_queue_suffix_falls_through_to_sip() {
        let t = parse_transfer_target("queue:");
        // empty name → falls through to Sip
        assert!(matches!(t, TransferTarget::Sip { .. }));
    }

    /// Same guard for `ivr:`.
    #[test]
    fn test_parse_transfer_target_empty_ivr_suffix_falls_through_to_sip() {
        let t = parse_transfer_target("ivr:");
        assert!(matches!(t, TransferTarget::Sip { .. }));
    }

    // -------------------------------------------------------------------------
    // Disposable-channel spin-loop regression: a dropped sender makes
    // `rx.recv()` return None on every tick — the loop must break, not spin.
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn test_dropped_sender_channel_returns_none_immediately() {
        // Demonstrate the old bug: dropped sender → recv() always None.
        let (_tx, mut rx) = mpsc::unbounded_channel::<u32>();
        drop(_tx);
        // recv() on a channel with no senders returns None immediately.
        assert!(
            rx.recv().await.is_none(),
            "dropped sender should yield None"
        );
    }

    #[tokio::test]
    async fn test_live_sender_channel_can_deliver_state() {
        // Demonstrate the fix: a live sender → recv() delivers the message.
        let (tx, mut rx) = mpsc::unbounded_channel::<u32>();
        tx.send(42).unwrap();
        drop(tx);
        assert_eq!(rx.recv().await, Some(42));
    }

    // ── Bridge parsing ─────────────────────────────────────────────────

    #[test]
    fn test_parse_voip_bridge() {
        let target = "voip_bridge:wss://voip.example.com/rooms";
        let parsed = super::parse_transfer_target(target);
        match parsed {
            TransferTarget::Bridge {
                endpoint,
                sample_rate,
                codec,
                ..
            } => {
                assert_eq!(endpoint, "wss://voip.example.com/rooms");
                assert_eq!(sample_rate, 8000);
                assert_eq!(codec, "pcm");
            }
            _ => panic!("expected Bridge, got {:?}", parsed),
        }
    }

    #[test]
    fn test_parse_voip_bridge_with_query_params() {
        let target = "voip_bridge:wss://room.example.com/ws?token=abc&samplerate=16000&codec=opus&_hdr_Authorization=Bearer+xxx";
        let parsed = super::parse_transfer_target(target);
        match parsed {
            TransferTarget::Bridge {
                endpoint,
                headers,
                sample_rate,
                codec,
                ..
            } => {
                assert_eq!(endpoint, "wss://room.example.com/ws?token=abc");
                assert_eq!(sample_rate, 16000);
                assert_eq!(codec, "opus");
                assert_eq!(
                    headers.get("Authorization"),
                    Some(&"Bearer xxx".to_string())
                );
            }
            _ => panic!("expected Bridge, got {:?}", parsed),
        }
    }

    #[test]
    fn test_parse_voip_bridge_with_pct_encoded_headers() {
        let target = "voip_bridge:wss://room.example.com/ws?_hdr_Vendor-Custom=hello%20world%26more";
        let parsed = super::parse_transfer_target(target);
        match parsed {
            TransferTarget::Bridge {
                headers, endpoint, ..
            } => {
                assert_eq!(endpoint, "wss://room.example.com/ws");
                assert_eq!(
                    headers.get("Vendor-Custom"),
                    Some(&"hello world&more".to_string())
                );
            }
            _ => panic!("expected Bridge, got {:?}", parsed),
        }
    }

    #[test]
    fn test_parse_voip_bridge_with_timeout() {
        let target = "voip_bridge:wss://room.example.com/ws?timeout_ms=5000";
        let parsed = super::parse_transfer_target(target);
        match parsed {
            TransferTarget::Bridge {
                endpoint,
                timeout_ms,
                ..
            } => {
                assert_eq!(endpoint, "wss://room.example.com/ws");
                assert_eq!(timeout_ms, Some(5000));
            }
            _ => panic!("expected Bridge, got {:?}", parsed),
        }
    }

    /// `_rst_*` params carry the originating IVR node context: they must be
    /// captured into `trace_context` and NEVER leak into the endpoint URL
    /// forwarded to the bridge server.
    #[test]
    fn test_parse_voip_bridge_captures_trace_context() {
        use urlencoding::encode;
        let extra = serde_json::json!({
            "businessnodeid": "1000141102024500020001",
            "nodetype": "menu_tts",
            "nodename": "测试啊，按1转人工，按2挂机",
        });
        let target = format!(
            "bridge:wss://facade.example.com/ivr/tts/bridge/RI_x?samplerate=8000&timeout_ms=30000&return_app=ivr&return_target=lf-step-ivr&return_ivr_resume=1&_rst_step_id={}&_rst_step_name={}&_rst_extra={}&_rst_step_start_time={}&_rst_step_index={}&_rst_app_execution_id={}",
            encode("step-1"),
            encode("菜单"),
            encode(&extra.to_string()),
            encode("2026-01-01T00:00:00.123456789+00:00"),
            encode("2"),
            encode("7"),
        );
        let parsed = super::parse_transfer_target(&target);
        match parsed {
            TransferTarget::Bridge {
                endpoint,
                trace_context,
                ..
            } => {
                assert_eq!(
                    endpoint, "wss://facade.example.com/ivr/tts/bridge/RI_x",
                    "_rst_* params must not be forwarded to the bridge endpoint"
                );
                let ctx = trace_context.expect("trace context must be captured");
                assert_eq!(ctx.step_id.as_deref(), Some("step-1"));
                assert_eq!(ctx.step_name.as_deref(), Some("菜单"));
                assert_eq!(ctx.extra, Some(extra));
                assert_eq!(
                    ctx.step_start_time.as_deref(),
                    Some("2026-01-01T00:00:00.123456789+00:00"),
                    "step start time must round-trip through the URI (RFC3339 with '+' and ':' encoded)"
                );
                assert_eq!(
                    ctx.step_index,
                    Some(2),
                    "step index must round-trip so proxy traces correlate with the executor hand-off trace"
                );
                assert_eq!(
                    ctx.app_execution_id,
                    Some(7),
                    "execution identity must round-trip so proxy traces key to the suspended execution"
                );
                assert!(
                    ctx.resumable,
                    "return_ivr_resume=1 marks a resumable hand-off — gates the eager DTMF trace"
                );
            }
            other => panic!("expected Bridge, got {other:?}"),
        }
    }

    /// A malformed `_rst_step_index` is dropped rather than failing the parse.
    #[test]
    fn test_parse_voip_bridge_ignores_malformed_step_index() {
        let target =
            "bridge:wss://room.example.com/ws?_rst_step_index=not-a-number&_rst_step_id=s1";
        match super::parse_transfer_target(target) {
            TransferTarget::Bridge { trace_context, .. } => {
                let ctx = trace_context.expect("step_id alone must create a context");
                assert_eq!(ctx.step_index, None);
                assert_eq!(ctx.step_id.as_deref(), Some("s1"));
            }
            other => panic!("expected Bridge, got {other:?}"),
        }
    }

    /// A malformed `_rst_app_execution_id` is dropped rather than failing the
    /// parse — the identity is additive observability, never load-bearing.
    #[test]
    fn test_parse_voip_bridge_ignores_malformed_app_execution_id() {
        let target = "bridge:wss://room.example.com/ws?_rst_app_execution_id=nope&_rst_step_id=s1";
        match super::parse_transfer_target(target) {
            TransferTarget::Bridge { trace_context, .. } => {
                let ctx = trace_context.expect("step_id alone must create a context");
                assert_eq!(ctx.app_execution_id, None);
                assert_eq!(ctx.step_id.as_deref(), Some("s1"));
            }
            other => panic!("expected Bridge, got {other:?}"),
        }
    }

    /// A bridge target without `_rst_*` params has no trace context.
    #[test]
    fn test_parse_voip_bridge_without_trace_context() {
        let parsed =
            super::parse_transfer_target("bridge:wss://room.example.com/ws?timeout_ms=1000");
        match parsed {
            TransferTarget::Bridge { trace_context, .. } => {
                assert!(trace_context.is_none());
            }
            other => panic!("expected Bridge, got {other:?}"),
        }
    }

    #[test]
    fn test_voip_bridge_precedence_over_sip() {
        let target = "voip_bridge:wss://room.example.com/ws";
        let parsed = super::parse_transfer_target(target);
        assert!(
            matches!(parsed, TransferTarget::Bridge { .. }),
            "expected Bridge, got {:?}",
            parsed
        );
    }

    #[test]
    fn test_voip_bridge_empty_endpoint_falls_through() {
        let target = "voip_bridge:";
        let parsed = super::parse_transfer_target(target);
        assert!(
            matches!(parsed, TransferTarget::Sip { .. }),
            "empty voip_bridge should fall through to Sip, got {:?}",
            parsed
        );
    }

    // ── E2E integration: WS echo server + raw PCM round-trip ───────────

    /// Spawn a WebSocket echo server on a random local port.
    /// Returns the bound address so the test can connect.
    async fn spawn_ws_echo_server() -> std::net::SocketAddr {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        crate::utils::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let ws_stream = tokio_tungstenite::accept_async(stream).await.unwrap();
                let (ws_write, ws_read) = ws_stream.split();
                // Echo every message back
                crate::utils::spawn(async move {
                    ws_read
                        .map(|msg| {
                            msg.map(|m| {
                                // Echo binary as-is, ignore non-binary
                                if m.is_binary() {
                                    m
                                } else {
                                    tokio_tungstenite::tungstenite::Message::Binary(vec![].into())
                                }
                            })
                        })
                        .forward(ws_write)
                        .await
                        .ok();
                });
            }
        });

        addr
    }

    #[tokio::test]
    async fn test_bridge_forward_flushes_pcm_tail_on_remote_close() {
        // 40 samples (5 ms at 8 kHz) — short of one 20 ms frame, so the tail
        // can only surface through the close→flush path of the forward loop.
        let samples: Vec<i16> = (0..40).map(|i| (i * 100) as i16).collect();
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_ne_bytes()).collect();

        let messages: Vec<Result<Message, tokio_tungstenite::tungstenite::Error>> =
            vec![Ok(Message::Binary(bytes.into())), Ok(Message::Close(None))];

        let (pcm_tx, mut pcm_rx) = mpsc::channel(4);
        tokio::time::timeout(
            Duration::from_secs(5),
            bridge_forward_loop(
                futures::stream::iter(messages),
                pcm_tx,
                tokio_util::sync::CancellationToken::new(),
                None,
                LegId::new("caller"),
                "test-session".to_string(),
                8000,
            ),
        )
        .await
        .expect("forward loop must terminate after remote close");

        let mut frames = Vec::new();
        while let Some(frame) = pcm_rx.recv().await {
            frames.push(frame);
        }
        assert_eq!(frames.len(), 1, "padded tail frame must be flushed once");
        assert_eq!(frames[0].len(), 160);
        assert_eq!(&frames[0][..40], &samples[..]);
        assert!(frames[0][40..].iter().all(|sample| *sample == 0));
    }

    #[tokio::test]
    async fn test_voip_bridge_flushes_partial_pcm_tail() {
        let addr = spawn_ws_echo_server().await;
        let ws_url = format!("ws://127.0.0.1:{}", addr.port());

        // 1. Verify the target URI parses correctly
        let target = format!("voip_bridge:{ws_url}?_hdr_X-Test=hello&samplerate=8000&codec=pcm");
        let parsed = super::parse_transfer_target(&target);
        let (endpoint, headers, sample_rate, codec) = match parsed {
            TransferTarget::Bridge {
                endpoint,
                headers,
                sample_rate,
                codec,
                ..
            } => (endpoint, headers, sample_rate, codec),
            other => panic!("expected Bridge, got {other:?}"),
        };
        // http::Uri::path() always returns at least "/", so the parsed
        // endpoint will have a trailing slash.
        assert_eq!(endpoint, format!("{ws_url}/"));
        assert_eq!(headers.get("X-Test"), Some(&"hello".to_string()));
        assert_eq!(sample_rate, 8000);
        assert_eq!(codec, "pcm");

        // 2. Connect to the echo server and exchange PCM data
        let (ws_stream, _) = tokio_tungstenite::connect_async(&ws_url)
            .await
            .expect("connect to echo server");
        let (mut ws_write, mut ws_read) = ws_stream.split();

        // Send 25 ms so the bridge has one full frame and a 5 ms tail at EOF.
        let tx_samples: Vec<i16> = (0..200).map(|i| (i * 100) as i16).collect();
        let mut tx_bytes = Vec::with_capacity(tx_samples.len() * 2);
        for s in &tx_samples {
            tx_bytes.extend_from_slice(&s.to_ne_bytes());
        }

        ws_write
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                tx_bytes.clone().into(),
            ))
            .await
            .expect("send PCM data");

        // Receive echoed data
        let echoed = tokio::time::timeout(Duration::from_secs(5), ws_read.next())
            .await
            .expect("timeout waiting for echo")
            .expect("ws stream ended")
            .expect("ws error");

        let rx_bytes = match echoed {
            tokio_tungstenite::tungstenite::Message::Binary(data) => data,
            other => panic!("expected Binary, got {other:?}"),
        };

        // 3. Close cleanly, then flush the bridge framer into the real PCM
        // source used by the MediaBridge egress path.
        ws_write
            .close()
            .await
            .expect("close WS connection gracefully");

        let mut buffered: Vec<i16> = rx_bytes
            .chunks_exact(2)
            .map(|bytes| i16::from_ne_bytes([bytes[0], bytes[1]]))
            .collect();
        let mut frames = Vec::new();
        while let Some(frame) = take_bridge_pcm_frame(&mut buffered, 160, true) {
            frames.push(frame);
        }
        let (pcm_tx, pcm_rx) = tokio::sync::mpsc::channel(4);
        for frame in frames {
            pcm_tx.send(frame).await.unwrap();
        }
        drop(pcm_tx);

        use crate::media::audio_source::{AudioSource, ChannelAudioSource};
        let mut source = ChannelAudioSource::new(pcm_rx, 8000);
        let mut first = vec![0i16; 160];
        let mut last = vec![0i16; 160];
        assert_eq!(source.read_samples(&mut first), 160);
        assert_eq!(source.read_samples(&mut last), 160);
        assert_eq!(first, tx_samples[..160]);
        assert_eq!(&last[..40], &tx_samples[160..]);
        assert!(last[40..].iter().all(|sample| *sample == 0));
        assert_eq!(source.read_samples(&mut last), 0);
    }

    #[tokio::test]
    async fn test_voip_bridge_resample_linear_8k_to_16k() {
        // Generate 160 samples of 8kHz PCM (= 20ms)
        let input: Vec<i16> = (0..160).map(|i| (i * 100) as i16).collect();
        let output =
            crate::call::runtime::conference_media_bridge::resample_linear(&input, 8000, 16000);
        // 160 samples at 8kHz → 320 samples at 16kHz (same duration)
        assert_eq!(output.len(), 320, "8k→16k should double sample count");
        // First and last samples should match
        assert_eq!(output[0], input[0]);
        assert_eq!(output[output.len() - 1], input[input.len() - 1]);
    }

    #[tokio::test]
    async fn test_voip_bridge_resample_linear_16k_to_8k() {
        let input: Vec<i16> = (0..320).map(|i| (i * 50) as i16).collect();
        let output =
            crate::call::runtime::conference_media_bridge::resample_linear(&input, 16000, 8000);
        assert_eq!(output.len(), 160, "16k→8k should halve sample count");
    }

    fn sine_pcm(sample_rate: u32, samples: usize, freq_hz: f32) -> Vec<i16> {
        (0..samples)
            .map(|i| {
                let t = i as f32 / sample_rate as f32;
                ((2.0 * std::f32::consts::PI * freq_hz * t).sin() * 12_000.0) as i16
            })
            .collect()
    }

    fn unwrap_speech(audio: Option<ReverseAudio<'_>>) -> (&[i16], bool) {
        match audio {
            Some(ReverseAudio::Speech {
                samples,
                enter_silence,
            }) => (samples, enter_silence),
            other => panic!("expected ReverseAudio::Speech, got {other:?}"),
        }
    }

    #[test]
    fn test_voip_bridge_reverse_decoder_switches_g729_to_pcmu_and_pcma() {
        let mut decoder = BridgeReverseDecoder::new(
            Some((18, audio_codec::CodecType::G729)),
            BTreeMap::new(),
            16_000,
        );

        let pcm_8k = sine_pcm(8000, 160, 440.0);

        // 1. Negotiated G.729 (PT 18, 20 bytes) → 320 samples (640 bytes) @ 16 kHz.
        let g729_payload = audio_codec::create_encoder(audio_codec::CodecType::G729).encode(&pcm_8k);
        assert_eq!(g729_payload.len(), 20);
        let (g729_16k, enter_silence) = unwrap_speech(decoder.decode(18, &g729_payload));
        assert_eq!(g729_16k.len(), 320);
        assert!(!enter_silence);

        // 2. Unsolicited switch to PCMU (PT 0, 160 bytes) → exact 8 kHz PCMU decode
        //    and 320 samples (640 bytes, NOT 5120 bytes) @ 16 kHz.
        let pcmu_payload = audio_codec::create_encoder(audio_codec::CodecType::PCMU).encode(&pcm_8k);
        assert_eq!(pcmu_payload.len(), 160);
        let (pcmu_16k, enter_silence) = unwrap_speech(decoder.decode(0, &pcmu_payload));
        assert_eq!(pcmu_16k.len(), 320);
        assert!(!enter_silence);
        let expected_pcmu_8k =
            audio_codec::create_decoder(audio_codec::CodecType::PCMU).decode(&pcmu_payload);
        assert_eq!(&decoder.decode_buf[..160], expected_pcmu_8k.as_slice());

        // 3. Unsolicited switch to PCMA (PT 8, 160 bytes) → exact 8 kHz PCMA decode
        //    and 320 samples @ 16 kHz.
        let pcma_payload = audio_codec::create_encoder(audio_codec::CodecType::PCMA).encode(&pcm_8k);
        assert_eq!(pcma_payload.len(), 160);
        let (pcma_16k, enter_silence) = unwrap_speech(decoder.decode(8, &pcma_payload));
        assert_eq!(pcma_16k.len(), 320);
        assert!(!enter_silence);
        let expected_pcma_8k =
            audio_codec::create_decoder(audio_codec::CodecType::PCMA).decode(&pcma_payload);
        assert_eq!(&decoder.decode_buf[..160], expected_pcma_8k.as_slice());

        // 4. Switching back to G.729 (PT 18) reuses the same buffers cleanly.
        let (g729_again, enter_silence) = unwrap_speech(decoder.decode(18, &g729_payload));
        assert_eq!(g729_again.len(), 320);
        assert!(!enter_silence);
    }

    #[test]
    fn test_voip_bridge_reverse_decoder_uses_active_codec_sample_rate() {
        // Negotiated G.729 (8 kHz) switching to G.722 (16 kHz) reports 16 kHz,
        // so targeting a 16 kHz WS consumer stays 320 samples (not 640).
        let mut decoder = BridgeReverseDecoder::new(
            Some((18, audio_codec::CodecType::G729)),
            BTreeMap::new(),
            16_000,
        );

        let pcm_16k = sine_pcm(16_000, 320, 440.0);
        let g722_payload =
            audio_codec::create_encoder(audio_codec::CodecType::G722).encode(&pcm_16k);
        assert_eq!(g722_payload.len(), 160);

        let (samples, enter_silence) = unwrap_speech(decoder.decode(9, &g722_payload));
        assert_eq!(samples.len(), 320);
        assert!(!enter_silence);
    }

    #[test]
    fn test_voip_bridge_reverse_decoder_skips_dtmf_and_unknown_pts() {
        let mut decoder = BridgeReverseDecoder::new(
            Some((18, audio_codec::CodecType::G729)),
            BTreeMap::new(),
            16_000,
        );

        assert!(decoder.decode(102, &[1, 0x0a, 0, 160]).is_none());
        assert_eq!(decoder.decode(13, &[40]), Some(ReverseAudio::Silence));
        assert!(decoder.decode(111, &[0u8; 40]).is_none());
        assert!(decoder.decode(120, &[0u8; 40]).is_none());
    }

    #[test]
    fn test_voip_bridge_reverse_decoder_handles_offered_dynamic_pt() {
        // Answer negotiated G.729 (18), offer also included Opus on dynamic PT 106.
        // Switching to PT 106 resolves via `audio_pt_map` from the offer.
        let audio_pt_map = BTreeMap::from([
            (18, audio_codec::CodecType::G729),
            (106, audio_codec::CodecType::Opus),
        ]);
        let mut decoder = BridgeReverseDecoder::new(
            Some((18, audio_codec::CodecType::G729)),
            audio_pt_map,
            16_000,
        );

        let pcm_48k = sine_pcm(48_000, 960, 440.0);
        let opus_payload =
            audio_codec::create_encoder(audio_codec::CodecType::Opus).encode(&pcm_48k);
        let (samples, enter_silence) = unwrap_speech(decoder.decode(106, &opus_payload));
        assert_eq!(samples.len(), 320);
        assert!(!enter_silence);
    }

    #[tokio::test]
    async fn test_drain_audio_track_discards_stale_frames_and_keeps_live_audio() {
        use rustrtc::media::MediaStreamTrack;
        use rustrtc::media::frame::{AudioFrame, MediaKind, MediaSample};
        use rustrtc::media::track::sample_track;

        let (source, track, _fb) = sample_track(MediaKind::Audio, 64);
        let decoder = BridgeReverseDecoder::new(None, BTreeMap::new(), 16_000);
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (0, false));

        for seq in 0u16..10 {
            source
                .send_audio(AudioFrame {
                    sequence_number: Some(seq),
                    payload_type: Some(0),
                    data: vec![0x7F; 160].into(),
                    ..Default::default()
                })
                .unwrap();
        }
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (10, false));
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (0, false));

        source
            .send_audio(AudioFrame {
                sequence_number: Some(10),
                payload_type: Some(0),
                data: vec![0x55; 160].into(),
                ..Default::default()
            })
            .unwrap();
        let MediaSample::Audio(frame) = track.recv().await.unwrap() else {
            panic!("expected live audio frame");
        };
        assert_eq!(frame.sequence_number, Some(10));

        drop(source);
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (0, false));
    }

    #[tokio::test]
    async fn test_voip_bridge_drain_retains_queued_dtx() {
        use rustrtc::media::frame::{AudioFrame, MediaKind};
        use rustrtc::media::track::sample_track;

        let (source, track, _fb) = sample_track(MediaKind::Audio, 64);
        let decoder = BridgeReverseDecoder::new(
            Some((96, audio_codec::CodecType::G729)),
            BTreeMap::from([(106, audio_codec::CodecType::Opus)]),
            16_000,
        );
        let queue_audio = |pt, data: &[u8]| {
            source
                .send_audio(AudioFrame {
                    payload_type: Some(pt),
                    data: bytes::Bytes::copy_from_slice(data),
                    ..Default::default()
                })
                .unwrap();
        };

        queue_audio(96, &[0; 20]);
        queue_audio(96, &[0x12, 0x34]);
        queue_audio(102, &[1, 0x0a, 0, 160]);
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (3, true));

        queue_audio(96, &[0x12, 0x34]);
        queue_audio(96, &[0; 20]);
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (2, false));

        queue_audio(96, &[0; 22]);
        queue_audio(0, &[0x7f; 160]);
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (2, false));

        queue_audio(96, &[0; 22]);
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (1, true));

        queue_audio(13, &[40]);
        queue_audio(102, &[1, 0x0a, 0, 160]);
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (2, true));

        queue_audio(13, &[40]);
        queue_audio(0, &[0x7f; 160]);
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (2, false));

        queue_audio(106, &[0xf8]);
        queue_audio(106, &[0xfa]); // Code 2 requires a frame-length byte.
        queue_audio(102, &[1, 0x0a, 0, 160]);
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (3, true));

        queue_audio(106, &[0xfa, 0]); // Two empty Opus frames.
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (1, true));

        queue_audio(106, &[0xfb, 2]); // Two empty CBR frames.
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (1, true));

        queue_audio(106, &[0xfb, 7]); // Seven 20 ms frames exceed 120 ms.
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (1, false));

        queue_audio(106, &[0xf8, 0]); // One coded byte follows the TOC.
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (1, false));

        let pcm = sine_pcm(48_000, 960, 440.0);
        let speech = audio_codec::create_encoder(audio_codec::CodecType::Opus).encode(&pcm);
        assert!(speech.len() > 2);
        queue_audio(106, &[0xf8]);
        queue_audio(106, &speech);
        assert_eq!(drain_audio_track(track.as_ref(), &decoder), (2, false));
    }

    #[test]
    fn test_voip_bridge_reverse_decoder_classifies_g729_sid_cn_and_opus_dtx() {
        let audio_pt_map = BTreeMap::from([
            (18, audio_codec::CodecType::G729),
            (106, audio_codec::CodecType::Opus),
        ]);
        let mut decoder = BridgeReverseDecoder::new(
            Some((18, audio_codec::CodecType::G729)),
            audio_pt_map,
            16_000,
        );

        let pcm_20ms = sine_pcm(8000, 160, 440.0);
        let g729_20ms = audio_codec::create_encoder(audio_codec::CodecType::G729).encode(&pcm_20ms);
        assert_eq!(g729_20ms.len(), 20);
        let (samples, enter_silence) = unwrap_speech(decoder.decode(18, &g729_20ms));
        assert_eq!(samples.len(), 320);
        assert!(!enter_silence);

        // Standalone 2-byte G.729 Annex B SID enters DTX silence.
        let sid = [0x12u8, 0x34u8];
        assert_eq!(decoder.decode(18, &sid), Some(ReverseAudio::Silence));

        // The mixed packet preserves the SID's 10 ms as zeros.
        let mut speech_10ms_plus_sid = g729_20ms[..10].to_vec();
        speech_10ms_plus_sid.extend_from_slice(&sid);
        let (samples, enter_silence) = unwrap_speech(decoder.decode(18, &speech_10ms_plus_sid));
        assert_eq!(samples.len(), 320);
        assert_eq!(&samples[160..], &[0; 160]);
        assert!(enter_silence);

        let mut speech_20ms_plus_sid = g729_20ms.clone();
        speech_20ms_plus_sid.extend_from_slice(&sid);
        let (samples, enter_silence) = unwrap_speech(decoder.decode(18, &speech_20ms_plus_sid));
        assert_eq!(samples.len(), 480);
        assert_eq!(&samples[320..], &[0; 160]);
        assert!(enter_silence);

        // At 22,050 Hz the first 10 ms SID spans 221 samples on the FIR grid.
        let mut fractional_rate_decoder = BridgeReverseDecoder::new(None, BTreeMap::new(), 22_050);
        let (samples, enter_silence) =
            unwrap_speech(fractional_rate_decoder.decode(18, &speech_20ms_plus_sid));
        assert_eq!(samples.len(), 662);
        assert_eq!(&samples[441..], &[0; 221]);
        assert!(enter_silence);

        // RFC 3389 PT 13 CN and valid short Opus DTX both return Silence.
        assert_eq!(decoder.decode(13, &[40]), Some(ReverseAudio::Silence));
        assert_eq!(decoder.decode(106, &[0xF8]), Some(ReverseAudio::Silence));
        // Two 20 ms empty frames exceed the decoder's buffer but still signal DTX.
        assert_eq!(decoder.decode(106, &[0xFA, 0]), Some(ReverseAudio::Silence));
        assert_eq!(decoder.decode(106, &[0xFB, 2]), Some(ReverseAudio::Silence));
        assert!(decoder.decode(106, &[0xFA]).is_none());
        assert!(decoder.decode(106, &[0xFB, 7]).is_none());
        assert_ne!(decoder.decode(106, &[0xF8, 0]), Some(ReverseAudio::Silence));

        // Active speech resumes cleanly and clears enter_silence.
        let (samples, enter_silence) = unwrap_speech(decoder.decode(18, &g729_20ms));
        assert_eq!(samples.len(), 320);
        assert!(!enter_silence);
    }

    #[test]
    fn test_voip_bridge_reverse_decoder_keeps_opus_state_through_dtx() {
        let codec = audio_codec::CodecType::Opus;
        let mut bridge = BridgeReverseDecoder::new(Some((106, codec)), BTreeMap::new(), 48_000);
        let mut encoder = audio_codec::create_encoder(codec);
        let speech = encoder.encode(&sine_pcm(48_000, 960, 440.0));
        let resumed = encoder.encode(&sine_pcm(48_000, 960, 660.0));
        let marker = [speech[0] & !3];

        let mut reference = audio_codec::create_decoder(codec);
        assert_eq!(reference.decode(&speech).len(), 960);
        assert_eq!(reference.decode(&marker).len(), 960);
        let expected = reference.decode(&resumed);

        let mut without_marker = audio_codec::create_decoder(codec);
        without_marker.decode(&speech);
        assert_ne!(without_marker.decode(&resumed), expected);

        let (samples, enter_silence) = unwrap_speech(bridge.decode(106, &speech));
        assert_eq!(samples.len(), 960);
        assert!(!enter_silence);
        let other_channel_marker = [marker[0] ^ 0x04];
        assert_eq!(
            bridge.decode(106, &other_channel_marker),
            Some(ReverseAudio::Silence)
        );
        let (samples, enter_silence) = unwrap_speech(bridge.decode(106, &resumed));
        assert_eq!(samples, expected.as_slice());
        assert!(!enter_silence);
    }

    #[test]
    fn queue_routed_entry_flips_misclassified_outbound_to_inbound() {
        // Registered caller dialing a merchant DID with a foreign
        // Request-URI host: realm matrix says outbound, business flow is
        // inbound (vendor A2 — the CCF maps the 65 callType from this).
        assert_eq!(
            queue_routed_transfer_direction(Some("outbound"), true),
            Some("inbound".to_string())
        );
    }

    #[test]
    fn queue_routed_entry_keeps_inbound_and_absent_directions() {
        assert_eq!(
            queue_routed_transfer_direction(Some("inbound"), true),
            Some("inbound".to_string())
        );
        assert_eq!(queue_routed_transfer_direction(None, true), None);
    }

    #[test]
    fn non_queue_routed_calls_keep_their_classification() {
        // Outbound campaigns / relay targets: no queue route entry, no flip.
        assert_eq!(
            queue_routed_transfer_direction(Some("outbound"), false),
            Some("outbound".to_string())
        );
    }
}

    /// The seat-transfer release rides the cluster BYE as an RFC 3326 `Reason`
/// header with our protocol token — the same standard carrier as the
/// blind-transfer release.
pub(super) fn seat_release_reason_header(
    release: &crate::rwi::event::SeatTransferRelease,
) -> Option<rsipstack::sip::Header> {
    use base64::Engine as _;

    let body = serde_json::to_vec(release).ok()?;
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(body);
    Some(rsipstack::sip::Header::Reason(rsipstack::sip::Reason::new(
        format!("{};text=\"{encoded}\"", super::session::SEAT_RELEASE_REASON_PROTOCOL),
    )))
}
