use crate::call::domain::PlayOptions;
use crate::call::domain::{CallCommand, HangupCommand, LegId, MediaSource};
use crate::callrecord::CallRecordHangupReason;
use crate::proxy::proxy_call::sip_session::SipSessionHandle;
use dashmap::DashMap;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{info, warn};

/// An audio playback session. Playback completion is delivered to the app via
/// [`ControllerEvent::AudioComplete`] (keyed by [`PlaybackToken::track_id`]).
#[derive(Debug, Clone)]
pub struct PlaybackToken {
    pub(crate) track_id: String,
}

impl PlaybackToken {
    pub fn track_id(&self) -> &str {
        &self.track_id
    }
}

/// Details about a completed recording.
#[derive(Debug, Clone)]
pub struct RecordingInfo {
    pub path: String,
    pub duration: Duration,
    pub size_bytes: u64,
}

/// Single owner of a session's named one-shot timers. Replaces the former
/// three parallel maps (task-handle table + cancellation-flag set +
/// fired-but-unconsumed counts): cancellation is expressed by entry removal
/// plus a per-id generation counter — a waking task fires only when it can
/// remove an entry still bearing its own generation, so a stale task from a
/// cancelled or re-registered timer can never deliver, and no cross-map
/// flag bookkeeping is needed.
#[derive(Clone, Default)]
struct TimerTable {
    entries: Arc<DashMap<String, TimerEntry>>,
    /// Delivery counts for events already queued into `fired_timer_tx` but
    /// not yet consumed by the app event loop (`timeout_is_armed` observes
    /// them; `record_timer_consumed` retires them).
    pending: Arc<Mutex<HashMap<String, usize>>>,
}

struct TimerEntry {
    /// Bumped on every `set_timeout` for the same id; a task's claim only
    /// matches its own generation.
    generation: u64,
    handle: JoinHandle<()>,
}

impl TimerTable {
    /// Abort and drop any existing entry for `id`, returning the generation
    /// the next timer for this id must carry.
    fn reregister(&self, id: &str) -> u64 {
        match self.entries.remove(id) {
            Some((_, entry)) => {
                entry.handle.abort();
                entry.generation + 1
            }
            None => 0,
        }
    }

    fn attach(&self, id: &str, generation: u64, handle: JoinHandle<()>) {
        self.entries.insert(id.to_string(), TimerEntry { generation, handle });
    }

    /// Fire claim: remove the entry iff it still carries `generation`.
    fn claim(&self, id: &str, generation: u64) -> bool {
        self.entries
            .remove_if(id, |_, e| e.generation == generation)
            .is_some()
    }

    fn cancel(&self, id: &str) {
        if let Some((_, entry)) = self.entries.remove(id) {
            entry.handle.abort();
        }
    }

    fn cancel_all(&self) {
        let ids: Vec<String> = self.entries.iter().map(|e| e.key().clone()).collect();
        for id in ids {
            self.cancel(&id);
        }
    }

    fn bump_pending(&self, id: &str) {
        *self.pending.lock().entry(id.to_string()).or_default() += 1;
    }

    fn pending_count(&self, id: &str) -> usize {
        self.pending.lock().get(id).copied().unwrap_or(0)
    }

    fn consume_pending(&self, id: &str) {
        let mut pending = self.pending.lock();
        if let Some(count) = pending.get_mut(id) {
            *count -= 1;
            if *count == 0 {
                pending.remove(id);
            }
        }
    }
}

/// High-level API for controlling a call from within a `CallApp`.
///
/// Wraps the underlying `SipSessionHandle` but provides a simplified,
/// async interface tailored for IVR/Voicemail logic.
///
/// # Timer system
///
/// Use [`set_timeout`](Self::set_timeout) to schedule named one-shot timers.
/// When the delay elapses, [`CallApp::on_timeout`] is invoked with the same id.
/// Use [`cancel_timeout`](Self::cancel_timeout) to suppress a pending fire.
///
/// # Two-channel app-event contract (deliberate)
///
/// The app event loop consumes **two** channels with different latency
/// contracts — do NOT merge them:
/// - `event_rx` ([`ControllerEvent`]): ordered app events (DTMF, playback /
///   recording completion, hangup, transfer results, custom). Ordering
///   matters; queuing behind prior events is correct.
/// - `fired_timer_rx`: timer fires — the **urgency lane**. A ring timeout
///   drives ACD no-answer rotation; letting it queue behind an event backlog
///   would delay rotation. Timers bypass the event queue by design.
pub struct CallController {
    pub(crate) session: SipSessionHandle,
    pub(crate) event_rx: mpsc::UnboundedReceiver<ControllerEvent>,
    /// Sends fired timer IDs to the AppEventLoop.
    pub(crate) fired_timer_tx: mpsc::UnboundedSender<String>,
    /// Named one-shot timers (handle table + fired-but-unconsumed counts).
    timers: TimerTable,
    queue_recovery_request: Option<super::QueueDiagnosticRequest>,
}

/// Error returned when the remote party hangs up during `collect_dtmf`.
#[derive(Debug, Error)]
#[error("call hung up during DTMF collection")]
pub struct HangupDuringCollection {
    pub reason: Option<CallRecordHangupReason>,
}

/// Events sent from the proxy layer to the controller.
#[derive(Debug, Clone)]
pub enum ControllerEvent {
    /// Typed request answered by the actual running queue actor.
    QueueDiagnostic(super::QueueDiagnosticRequest),

    /// DTMF digit received.
    DtmfReceived(String),

    /// Audio playback finished.
    AudioComplete { track_id: String, interrupted: bool },

    /// Recording finished.
    RecordingComplete(RecordingInfo),

    /// An application-owned transfer reached a terminal outcome.
    TransferResult(crate::call::domain::TransferOutcome),

    /// Call hung up.
    Hangup(Option<CallRecordHangupReason>),

    /// A named timer registered via `CallController::set_timeout` has fired.
    Timeout(String),

    /// Custom event (e.g., from external webhook).
    Custom(String, serde_json::Value),
}

/// Configuration for collecting DTMF input.
#[derive(Debug, Clone)]
pub struct DtmfCollectConfig {
    /// Minimum digits required to return (informational; caller decides on partial).
    pub min_digits: usize,
    /// Maximum digits allowed; collection stops automatically when reached.
    pub max_digits: usize,
    /// Total time budget from the start of collection.
    pub timeout: Duration,
    /// Digit that terminates input early (e.g. `'#'`). Not stored in result.
    pub terminator: Option<char>,
    /// Optional prompt to play before listening.
    pub play_prompt: Option<String>,
    /// Maximum silence between consecutive digits. If the gap exceeds this,
    /// collection completes with whatever has been gathered so far.
    /// Defaults to the remaining `timeout` if not set (i.e. no inter-digit limit).
    pub inter_digit_timeout: Option<Duration>,
    /// Digits already gathered before this round (e.g. a barge-in keypress
    /// that arrived while a prompt was still playing). Collection continues
    /// from this prefix under the normal terminator / max_digits /
    /// inter-digit-timeout rules.
    pub initial_digits: String,
}

impl CallController {
    /// Create a controller and its paired timer-fire channel.
    ///
    /// The returned `UnboundedReceiver<String>` **must** be passed to
    /// [`AppEventLoop::new`] so fired timer IDs reach `on_timeout`.
    pub fn new(
        session: SipSessionHandle,
        event_rx: mpsc::UnboundedReceiver<ControllerEvent>,
    ) -> (Self, mpsc::UnboundedReceiver<String>) {
        let (fired_timer_tx, fired_timer_rx) = mpsc::unbounded_channel();
        let ctrl = Self {
            session,
            event_rx,
            fired_timer_tx,
            timers: TimerTable::default(),
            queue_recovery_request: None,
        };
        (ctrl, fired_timer_rx)
    }

    /// Answer the call (send 200 OK).
    pub async fn answer(&self) -> anyhow::Result<()> {
        self.session.send_command(CallCommand::Answer {
            leg_id: LegId::from("caller"),
        })?;
        Ok(())
    }

    /// Ring the caller with proactive early media: 183 Session Progress +
    /// the given audio source looped until the far side answers (the park
    /// app's caller-hold primitive).
    ///
    /// `path` accepts a file path (or an http(s):// URL, which the media
    /// layer downloads) and the `tone://freq,duration` one-shot syntax. Only
    /// file-ish sources reach the 183 path — the session's `handle_ring`
    /// EarlyMedia arm requires a `MediaSource::File`, and `tone://` strings
    /// are handled inside the file-source loader.
    pub fn ring_with_early_media(&self, path: impl Into<String>) -> anyhow::Result<()> {
        self.session.send_command(CallCommand::Ring {
            leg_id: LegId::from("caller"),
            ringback: Some(crate::call::domain::RingbackPolicy::EarlyMedia {
                source: crate::call::domain::MediaSource::File { path: path.into() },
            }),
        })
    }

    /// Start a realtime (AI voice) WebSocket bridge on the caller leg.
    ///
    /// The session connects to the endpoint (credentials ride the upgrade
    /// headers), taps caller audio and plays endpoint audio back. Transcripts
    /// / function calls / barge-in surface as RWI `realtime_event`s.
    /// Fire-and-forget like `answer` — lifecycle ends via `stop_realtime`
    /// (app exit) or an endpoint disconnect.
    pub fn start_realtime(
        &self,
        params: crate::call::realtime::RealtimeParams,
    ) -> anyhow::Result<()> {
        self.session
            .send_command(CallCommand::RealtimeStart { params })
    }

    /// Stop the active realtime bridge (clean app exit — no hangup).
    pub fn stop_realtime(&self) -> anyhow::Result<()> {
        self.session
            .send_command(CallCommand::RealtimeStop { reason: None })
    }

    /// Append an event to the session's call trace timeline.
    ///
    /// Allows call applications (voicemail, IVR, ...) to contribute entries
    /// to the call-record `metadata["trace"]` JSON array.
    pub fn record_trace(&self, event: crate::call_errors::TraceEvent) {
        let _ = self.session.send_command(CallCommand::Trace { event });
    }

    /// Report a standardized, call-affecting error.
    ///
    /// The session logs it at the level implied by the registry severity,
    /// appends a `TraceKind::Error` entry to the CDR `metadata["trace"]`, and
    /// emits the unified `call_error` RWI event. `stage` identifies the
    /// subsystem (e.g. `queue`, `cc`, `ivr_step`, `tts`, `rest_api`).
    pub fn report_call_error(
        &self,
        stage: &str,
        info: &'static crate::call_errors::CallErrInfo,
        detail: Option<serde_json::Value>,
    ) {
        let _ = self
            .session
            .send_command(CallCommand::ReportCallError {
                stage: stage.to_string(),
                app: info.app.to_string(),
                code: info.code.to_string(),
                severity: info.severity,
                message: info.message.to_string(),
                sip_status: info.sip_status,
                detail,
            });
    }

    /// Update the session's queue metadata (`CallCommand::UpdateQueueMeta`).
    ///
    /// Used by the queue app after an overflow / escalation stage joins
    /// another skill group so CDR / screen-pop / REST context reflect the
    /// queue the call is CURRENTLY queued in. `None` fields are preserved;
    /// non-queue context fields (ivr_node_id, ticket_id, customer_id) are
    /// never touched. Fire-and-forget, like `record_trace`.
    pub fn update_queue_meta(
        &self,
        queue_name: Option<String>,
        queue_label: Option<String>,
        skill_group_id: Option<String>,
    ) {
        let _ = self.session.send_command(CallCommand::UpdateQueueMeta {
            queue_name,
            queue_label,
            skill_group_id,
        });
    }

    /// Pin the CC agent attribution for a leg the queue is about to dial, so
    /// the leg's `call_ringing` event is enriched with the agent context even
    /// when the CC session hook has not run yet. Fire-and-forget.
    pub fn pin_agent_meta(&self, agent_id: Option<String>, agent_name: Option<String>) {
        let _ = self.session.send_command(CallCommand::PinAgentMeta {
            agent_id,
            agent_name,
        });
    }

    pub async fn hangup(
        &self,
        reason: Option<CallRecordHangupReason>,
        code: Option<u16>,
    ) -> anyhow::Result<()> {
        self.session
            .send_command_async(CallCommand::Hangup(HangupCommand::all(reason, code)))
            .await?;
        Ok(())
    }

    pub async fn transfer(&self, target: impl Into<String>) -> anyhow::Result<()> {
        let target = target.into();
        self.session.send_command(CallCommand::Transfer {
            leg_id: LegId::from("caller"),
            target,
            attended: false,
        })?;
        Ok(())
    }

    pub(crate) async fn transfer_await_result(
        &self,
        target: impl Into<String>,
        headers: HashMap<String, String>,
        timeouts: Option<crate::call::domain::TransferTimeouts>,
    ) -> anyhow::Result<()> {
        self.session
            .send_command(CallCommand::TransferAwaitResult {
                leg_id: LegId::from("caller"),
                target: target.into(),
                headers,
                timeouts,
            })?;
        Ok(())
    }

    /// Play an audio file.
    ///
    /// The `interruptible` flag determines if DTMF input should stop playback.
    /// Returns a handle to the playback session.
    pub async fn play_audio(
        &self,
        file: impl Into<String>,
        _interruptible: bool,
    ) -> anyhow::Result<PlaybackToken> {
        self.play_audio_with_options(file, None, false, _interruptible)
            .await
    }

    /// Play an audio file with full control over loop and DTMF interruptibility.
    ///
    /// - `track_id` – caller-assigned unique ID; a UUID is generated when `None`.
    ///   Kept for API compatibility; playback is tracked by leg for completion.
    /// - `loop_playback` – when `true`, the file loops until explicitly stopped.
    /// - `interruptible` – whether DTMF should stop playback (handled by the app).
    pub async fn play_audio_with_options(
        &self,
        file: impl Into<String>,
        track_id: Option<String>,
        loop_playback: bool,
        interruptible: bool,
    ) -> anyhow::Result<PlaybackToken> {
        let path = file.into();
        let track_id = track_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let source = if path.starts_with("http://") || path.starts_with("https://") {
            MediaSource::Url { url: path.clone() }
        } else {
            MediaSource::File { path: path.clone() }
        };
        self.session.send_command(CallCommand::Play {
            leg_id: None,
            source,
            options: Some(PlayOptions {
                loop_playback,
                await_completion: false,
                interrupt_on_dtmf: interruptible,
                track_id: Some(track_id.clone()),
                send_progress: false,
                side_only: false,
            }),
        })?;

        Ok(PlaybackToken { track_id })
    }

    /// Play audio as 183 EARLY MEDIA (Pranswer): the caller stays
    /// unanswered — the prompt plays while the call rings and a far-end
    /// rejection still reaches the caller as a final response, so the CDR
    /// records the real outcome. Use for failure/busy cues that must not
    /// complete the call.
    pub async fn play_audio_early_media(
        &self,
        file: impl Into<String>,
        loop_playback: bool,
    ) -> anyhow::Result<PlaybackToken> {
        let path = file.into();
        let track_id = uuid::Uuid::new_v4().to_string();
        let source = if path.starts_with("http://") || path.starts_with("https://") {
            MediaSource::Url { url: path.clone() }
        } else {
            MediaSource::File { path: path.clone() }
        };
        self.session.send_command(CallCommand::Play {
            leg_id: None,
            source,
            options: Some(PlayOptions {
                loop_playback,
                await_completion: false,
                interrupt_on_dtmf: false,
                track_id: Some(track_id.clone()),
                send_progress: true,
                side_only: false,
            }),
        })?;

        Ok(PlaybackToken { track_id })
    }

    /// Play an audio file to the caller leg only (no mirror onto the opposite
    /// leg), for caller-exclusive announcements the agent must not hear.
    pub async fn play_audio_caller_only(
        &self,
        file: impl Into<String>,
        interruptible: bool,
    ) -> anyhow::Result<PlaybackToken> {
        let path = file.into();
        let track_id = uuid::Uuid::new_v4().to_string();
        let source = if path.starts_with("http://") || path.starts_with("https://") {
            MediaSource::Url { url: path.clone() }
        } else {
            MediaSource::File { path: path.clone() }
        };
        self.session.send_command(CallCommand::Play {
            leg_id: None,
            source,
            options: Some(PlayOptions {
                loop_playback: false,
                await_completion: false,
                interrupt_on_dtmf: interruptible,
                track_id: Some(track_id.clone()),
                send_progress: false,
                side_only: true,
            }),
        })?;

        Ok(PlaybackToken { track_id })
    }

    /// Replace active audio playback with silence. Do not call before playing
    /// another source or bridging: the source replacement already stops it.
    pub async fn stop_audio(&self) -> anyhow::Result<()> {
        self.session
            .send_command(CallCommand::StopPlayback { leg_id: None })?;
        Ok(())
    }

    /// Register a named one-shot timer.
    ///
    /// After `delay`, [`CallApp::on_timeout`] will be invoked with `id`.
    ///
    /// Calling `set_timeout` with the same `id` before it fires **re-registers**
    /// the timer (the previous task is aborted). Use [`cancel_timeout`](Self::cancel_timeout)
    /// to suppress a pending fire without re-registering.
    pub fn set_timeout(&self, id: impl Into<String>, delay: Duration) {
        let id = id.into();
        // Re-registering: abort the previous timer task (if any). The new
        // entry's generation invalidates the old task's fire claim even if
        // the abort loses the wake race.
        let generation = self.timers.reregister(&id);

        let tx = self.fired_timer_tx.clone();
        let timers = self.timers.clone();
        let id_task = id.clone();
        let handle = crate::utils::spawn(async move {
            tokio::time::sleep(delay).await;
            // Claim the fire: remove the entry only if it still carries this
            // task's generation — a cancel or re-register removed/replaced it.
            if !timers.claim(&id_task, generation) {
                return; // cancelled or superseded — suppress the fire.
            }
            // Count queued delivery so `timeout_is_armed` never mistakes a
            // fired-but-unconsumed timer for a missing one.
            timers.bump_pending(&id_task);
            if tx.send(id_task.clone()).is_err() {
                timers.consume_pending(&id_task);
            }
        });
        self.timers.attach(&id, generation, handle);
    }

    pub(crate) fn timeout_is_armed(&self, id: &str) -> bool {
        self.timers.entries.contains_key(id) || self.timers.pending_count(id) > 0
    }

    pub(crate) fn record_timer_consumed(&self, id: &str) {
        self.timers.consume_pending(id);
    }

    pub(crate) fn set_queue_recovery_request(
        &mut self,
        request: Option<super::QueueDiagnosticRequest>,
    ) {
        self.queue_recovery_request = request;
    }

    /// Cancel a pending timer previously registered with [`set_timeout`](Self::set_timeout).
    ///
    /// If the timer has already fired, this is a no-op.
    pub fn cancel_timeout(&self, id: &str) {
        // Removing the entry invalidates the task's fire claim (its
        // generation no longer matches); aborting releases the sleeper
        // immediately. If the task already claimed the fire, the queued
        // event is still delivered — same "already fired" semantics as the
        // former cancellation-flag design.
        self.timers.cancel(id);
    }

    /// Start recording the call audio.
    pub async fn start_recording(
        &self,
        path: impl Into<String>,
        max_duration: Option<Duration>,
        beep: bool,
    ) -> anyhow::Result<()> {
        self.start_recording_with_layout(path, max_duration, beep, None, None, None)
            .await
    }

    /// Start a recording at an explicit path tagged with a segment type
    /// (e.g. `"csat"`). The tag flows into CDR `recording_segments` and
    /// `recording_metadata_available` so downstream consumers can tell this
    /// segment apart from full-call recordings. Still notifies the CallApp
    /// via `RecordingComplete`.
    pub async fn start_recording_typed(
        &self,
        path: impl Into<String>,
        max_duration: Option<Duration>,
        beep: bool,
        segment_type: impl Into<String>,
    ) -> anyhow::Result<()> {
        self.start_recording_with_layout(
            path,
            max_duration,
            beep,
            None,
            None,
            Some(segment_type.into()),
        )
        .await
    }

    /// Start a **mono caller-only** recording.
    ///
    /// Writes a single-channel WAV containing only the caller's ingress at
    /// full amplitude. Used by voicemail, where the egress leg is silence
    /// during the message — roughly halves the file size vs stereo.
    pub async fn start_recording_mono(
        &self,
        path: impl Into<String>,
        max_duration: Option<Duration>,
        beep: bool,
    ) -> anyhow::Result<()> {
        self.start_recording_with_layout(path, max_duration, beep, Some(1), Some(true), None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_recording_with_layout(
        &self,
        path: impl Into<String>,
        max_duration: Option<Duration>,
        beep: bool,
        channels: Option<u16>,
        mono_caller_only: Option<bool>,
        segment_type: Option<String>,
    ) -> anyhow::Result<()> {
        let p = path.into();
        let config = crate::call::domain::RecordConfig {
            unique_id: None,
            discard: None,
            path: p.clone(),
            max_duration_secs: max_duration.map(|d| d.as_secs() as u32),
            beep,
            format: None,
            channels,
            mono_caller_only,
            segment_type,
            segment_id: None,
            label: None,
            notify_app: Some(true),
        };
        self.session
            .send_command(CallCommand::StartRecording { config })?;
        Ok(())
    }

    /// Start a mid-call recording segment. Path is generated by SipSession from
    /// the root `session_id` + type/id. Does not notify the CallApp on stop
    /// (`notify_app = false`) so IVR flow is not hijacked.
    pub async fn start_recording_segment(
        &self,
        segment_type: impl Into<String>,
        segment_id: Option<String>,
        max_duration: Option<Duration>,
        beep: bool,
    ) -> anyhow::Result<()> {
        let config = crate::call::domain::RecordConfig {
            unique_id: None,
            discard: None,
            path: String::new(),
            max_duration_secs: max_duration.map(|d| d.as_secs() as u32),
            beep,
            format: None,
            channels: None,
            mono_caller_only: None,
            segment_type: Some(segment_type.into()),
            segment_id,
            label: None,
            notify_app: Some(false),
        };
        self.session
            .send_command(CallCommand::StartRecording { config })?;
        Ok(())
    }

    /// Stop recording without waiting for `RecordingComplete` on the
    /// controller event channel (segment stops are tracked by SipSession).
    pub fn stop_recording_nowait(&self) -> anyhow::Result<()> {
        self.session.send_command(CallCommand::StopRecording)?;
        Ok(())
    }

    /// Stop the active recording and wait for completion.
    ///
    /// Sends a stop command and waits for the `RecordingComplete` event.
    /// Returns the recording info including path, duration, and file size.
    ///
    /// # Errors
    /// Returns an error if the event channel is closed or a hangup occurs.
    pub async fn stop_recording(&mut self) -> anyhow::Result<RecordingInfo> {
        self.session.send_command(CallCommand::StopRecording)?;

        loop {
            match self.event_rx.recv().await {
                Some(ControllerEvent::RecordingComplete(info)) => {
                    return Ok(info);
                }
                Some(ControllerEvent::Hangup(reason)) => {
                    return Err(anyhow::anyhow!(
                        "Call hung up while stopping recording: {:?}",
                        reason
                    ));
                }
                Some(_) => {
                    // Ignore other events (DTMF, AudioComplete, etc.)
                }
                None => {
                    return Err(anyhow::anyhow!("Event channel closed"));
                }
            }
        }
    }

    /// Collect DTMF digits with timeout and inter-digit gap detection.

    /// Blocks until one of the following:
    /// - `max_digits` collected
    /// - terminator digit pressed
    /// - inter-digit silence exceeds `inter_digit_timeout` (after first digit)
    /// - overall `timeout` elapsed
    ///
    /// Returns the collected string (may be shorter than `min_digits` on timeout;
    /// the caller decides whether to re-prompt or accept partial input).
    ///
    /// # Errors
    /// Returns [`HangupDuringCollection`] if the remote party hangs up.
    pub async fn collect_dtmf(&mut self, config: DtmfCollectConfig) -> anyhow::Result<String> {
        if let Some(ref prompt) = config.play_prompt {
            self.play_audio(prompt.clone(), true).await?;
        }

        let mut collected = config.initial_digits.clone();
        if collected.len() >= config.max_digits {
            return Ok(collected);
        }
        let overall_deadline = Instant::now() + config.timeout;

        loop {
            let overall_remaining = overall_deadline.saturating_duration_since(Instant::now());
            if overall_remaining.is_zero() {
                break;
            }

            // After the first digit, honour inter_digit_timeout as the per-gap
            // budget. Cap at overall remaining so we never overshoot.
            let wait = if !collected.is_empty() {
                config
                    .inter_digit_timeout
                    .map(|idt| idt.min(overall_remaining))
                    .unwrap_or(overall_remaining)
            } else {
                overall_remaining
            };

            match tokio::time::timeout(wait, self.event_rx.recv()).await {
                Ok(Some(ControllerEvent::DtmfReceived(digit))) => {
                    if let Some(term) = config.terminator
                        && digit.contains(term)
                    {
                        break;
                    }
                    collected.push_str(&digit);
                    if collected.len() >= config.max_digits {
                        break;
                    }
                }
                Ok(Some(ControllerEvent::Hangup(reason))) => {
                    return Err(HangupDuringCollection { reason }.into());
                }
                Ok(None) => return Err(anyhow::anyhow!("event channel closed")),
                Err(_) => break, // inter-digit or overall timeout
                _ => {}          // audio events etc. are ignored during collection
            }
        }

        Ok(collected)
    }

    /// Wait for the next event from the channel.
    pub async fn wait_event(&mut self) -> Option<ControllerEvent> {
        self.event_rx.recv().await
    }

    /// Send a command to originate a call to an agent.
    /// This creates an independent leg; the application selects its bridge explicitly.
    pub async fn originate_call(
        &self,
        target_uri: impl Into<String>,
        _caller_id: Option<String>,
    ) -> anyhow::Result<String> {
        self.originate_call_with_headers(target_uri, _caller_id, Vec::new(), None)
            .await
    }

    /// Like [`originate_call`](Self::originate_call) but attaches extra SIP
    /// headers (e.g. `Call-Info` / `User-to-User`) to the outgoing INVITE.
    ///
    /// `purpose` declares the dial intent to the session (`Agent` for
    /// queue/skill-group dispatch, `Consult` for attended-transfer consult
    /// legs): the session stamps the agent-leg SIP Call-ID with the primary
    /// session id and emits `leg_role: "agent"` on the leg's RWI events.
    pub async fn originate_call_with_headers(
        &self,
        target_uri: impl Into<String>,
        _caller_id: Option<String>,
        headers: Vec<rsipstack::sip::Header>,
        purpose: Option<crate::call::domain::LegPurpose>,
    ) -> anyhow::Result<String> {
        let target = target_uri.into();
        let call_id = uuid::Uuid::new_v4().to_string();

        let header_pairs: Vec<(String, String)> = headers
            .into_iter()
            .map(|h| (h.name().to_string(), h.value().to_string()))
            .collect();

        let command = CallCommand::LegAdd {
            source_leg: None,
            target: target.clone(),
            leg_id: Some(LegId::from(call_id.clone())),
            headers: header_pairs,
            purpose,
        };
        let command = if let Some(request) = self.queue_recovery_request.as_ref() {
            if request.expired() {
                return Err(anyhow::anyhow!("request_expired"));
            }
            CallCommand::QueueRecoveryDial {
                request_id: request.request_id.clone(),
                app_execution_id: request
                    .expected_app_execution_id
                    .ok_or_else(|| anyhow::anyhow!("queue_generation_unavailable"))?,
                deadline: request.deadline,
                command: Box::new(command),
            }
        } else {
            command
        };
        self.session.send_command(command)?;

        info!(target = %target, call_id = %call_id, "Queue: originated call to agent");
        Ok(call_id)
    }

    /// Whether `target` is a known local user with no registration, so
    /// dialing it would be refused at once. `false` when unsure (unknown or
    /// remote number, lookup error): the dial then decides.
    pub async fn is_offline_local_user(&self, target: &str) -> bool {
        let (reply, rx) = tokio::sync::oneshot::channel();
        if self
            .session
            .send_command(CallCommand::ProbeOfflineTarget {
                target: target.to_string(),
                reply,
            })
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    /// Select the two legs whose live audio should be connected and restored.
    pub fn bridge(&self, leg_a: LegId, leg_b: LegId) -> anyhow::Result<()> {
        self.session.send_command(CallCommand::Bridge {
            leg_a,
            leg_b,
            mode: crate::call::domain::P2PMode::Audio,
        })?;
        Ok(())
    }

    /// Send a custom event to notify external systems (e.g., WebSocket, RWI).
    pub async fn notify_event(
        &self,
        event_name: impl Into<String>,
        data: serde_json::Value,
    ) -> anyhow::Result<()> {
        let name = event_name.into();
        self.session.send_command(CallCommand::InjectAppEvent {
            event: crate::call::domain::AppEvent::Custom { name, data },
        })?;
        Ok(())
    }

    /// Place the caller (or a specific leg) on hold, optionally with hold music.
    pub async fn hold(
        &self,
        leg_id: impl Into<String>,
        music: Option<String>,
    ) -> anyhow::Result<()> {
        let source = music.map(|path| {
            if path.starts_with("http://") || path.starts_with("https://") {
                MediaSource::Url { url: path }
            } else {
                MediaSource::File { path }
            }
        });
        self.session.send_command(CallCommand::Hold {
            leg_id: LegId::from(leg_id.into()),
            music: source,
        })?;
        Ok(())
    }

    /// Release a leg from hold.
    pub async fn unhold(&self, leg_id: impl Into<String>) -> anyhow::Result<()> {
        self.session.send_command(CallCommand::Unhold {
            leg_id: LegId::from(leg_id.into()),
        })?;
        Ok(())
    }

    /// Supervisor listen mode: the supervisor's leg monitors the target leg.
    pub async fn supervisor_listen(
        &self,
        supervisor_leg: impl Into<String>,
        target_leg: impl Into<String>,
    ) -> anyhow::Result<()> {
        self.session.send_command(CallCommand::SupervisorListen {
            supervisor_leg: LegId::from(supervisor_leg.into()),
            target_leg: LegId::from(target_leg.into()),
            supervisor_session_id: None,
        })?;
        Ok(())
    }

    /// Supervisor whisper mode: the supervisor can talk to the agent only.
    pub async fn supervisor_whisper(
        &self,
        supervisor_leg: impl Into<String>,
        target_leg: impl Into<String>,
    ) -> anyhow::Result<()> {
        self.session.send_command(CallCommand::SupervisorWhisper {
            supervisor_leg: LegId::from(supervisor_leg.into()),
            target_leg: LegId::from(target_leg.into()),
            supervisor_session_id: None,
        })?;
        Ok(())
    }

    /// Supervisor barge mode: the supervisor joins the conversation.
    pub async fn supervisor_barge(
        &self,
        supervisor_leg: impl Into<String>,
        target_leg: impl Into<String>,
    ) -> anyhow::Result<()> {
        self.session.send_command(CallCommand::SupervisorBarge {
            supervisor_leg: LegId::from(supervisor_leg.into()),
            target_leg: LegId::from(target_leg.into()),
            supervisor_session_id: None,
        })?;
        Ok(())
    }

    /// Supervisor takeover mode: the supervisor replaces the agent.
    pub async fn supervisor_takeover(
        &self,
        supervisor_leg: impl Into<String>,
        target_leg: impl Into<String>,
    ) -> anyhow::Result<()> {
        self.session.send_command(CallCommand::SupervisorTakeover {
            supervisor_leg: LegId::from(supervisor_leg.into()),
            target_leg: LegId::from(target_leg.into()),
            supervisor_session_id: None,
        })?;
        Ok(())
    }

    /// Stop supervisor mode for a leg.
    pub async fn supervisor_stop(&self, supervisor_leg: impl Into<String>) -> anyhow::Result<()> {
        self.session.send_command(CallCommand::SupervisorStop {
            supervisor_leg: LegId::from(supervisor_leg.into()),
        })?;
        Ok(())
    }

    /// Remove (cancel) a set of call legs by their leg IDs.
    ///
    /// Each leg is sent a `LegRemove` command, which causes the SIP session
    /// to send a BYE/CANCEL and clean up the dialog. `reason` rides the
    /// per-leg `call_hangup` emitted for a leg that never connected (e.g.
    /// `"ring_timeout"`, `"stage_switch"`, `"superseded"`).
    pub fn remove_legs(&self, leg_ids: &[String], reason: &str) {
        for leg_id in leg_ids {
            if let Err(e) = self.session.send_command(CallCommand::LegRemove {
                leg_id: LegId::from(leg_id.as_str()),
                reason: Some(reason.to_string()),
            }) {
                warn!("Failed to send LegRemove for {}: {}", leg_id, e);
            }
        }
    }
}

impl Drop for CallController {
    fn drop(&mut self) {
        // Abort every still-pending timer task so they don't keep sleeping (and
        // holding their captured Arc/channel clones) after the call has ended.
        self.timers.cancel_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::domain::CallCommand;
    use tokio::sync::mpsc;
    use tokio::time::{Duration, timeout};

    /// Creates a controller with access to both the event sender and command receiver.
    /// Returns (controller, event_tx, cmd_rx)
    fn make_controller_with_channels() -> (
        CallController,
        mpsc::UnboundedSender<ControllerEvent>,
        mpsc::Receiver<CallCommand>,
    ) {
        let (cmd_tx, cmd_rx) = mpsc::channel(256);
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();

        // Create a minimal SipSessionHandle for testing
        use crate::proxy::proxy_call::sip_session::SipSessionHandle;
        let handle = SipSessionHandle::new_for_test("test-session-id", cmd_tx);
        let (controller, _timer_rx) = CallController::new(handle, event_rx);
        (controller, event_tx, cmd_rx)
    }

    #[tokio::test]
    async fn test_stop_recording_returns_recording_info() {
        let (mut controller, event_tx, mut cmd_rx) = make_controller_with_channels();

        // Spawn a task that monitors commands and sends RecordingComplete when StopRecording is received
        let event_tx_clone = event_tx.clone();
        crate::utils::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                if matches!(cmd, CallCommand::StopRecording) {
                    // Simulate the session processing the stop and sending back RecordingComplete
                    let _ =
                        event_tx_clone.send(ControllerEvent::RecordingComplete(RecordingInfo {
                            path: "/tmp/test.wav".to_string(),
                            duration: Duration::from_secs(5),
                            size_bytes: 1024,
                        }));
                    break;
                }
            }
        });

        let result = timeout(Duration::from_secs(1), controller.stop_recording()).await;
        assert!(result.is_ok());
        let info = result.unwrap().unwrap();
        assert_eq!(info.path, "/tmp/test.wav");
        assert_eq!(info.duration, Duration::from_secs(5));
        assert_eq!(info.size_bytes, 1024);
    }

    #[tokio::test]
    async fn test_stop_recording_handles_hangup() {
        let (mut controller, event_tx, mut cmd_rx) = make_controller_with_channels();

        // Spawn a task that sends Hangup instead of RecordingComplete
        crate::utils::spawn(async move {
            // Wait for StopRecording command
            while let Some(cmd) = cmd_rx.recv().await {
                if matches!(cmd, CallCommand::StopRecording) {
                    let _ = event_tx.send(ControllerEvent::Hangup(None));
                    break;
                }
            }
        });

        let result = timeout(Duration::from_secs(1), controller.stop_recording()).await;
        assert!(result.is_ok());
        let result = result.unwrap();
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("hung up"));
    }

    #[tokio::test]
    async fn test_stop_recording_ignores_other_events() {
        let (mut controller, event_tx, mut cmd_rx) = make_controller_with_channels();

        let event_tx_clone = event_tx.clone();
        crate::utils::spawn(async move {
            // Wait for StopRecording command
            while let Some(cmd) = cmd_rx.recv().await {
                if matches!(cmd, CallCommand::StopRecording) {
                    // Send some other events first (simulating concurrent events)
                    let _ = event_tx_clone.send(ControllerEvent::DtmfReceived("1".to_string()));
                    let _ = event_tx_clone.send(ControllerEvent::AudioComplete {
                        track_id: "caller".to_string(),
                        interrupted: false,
                    });
                    // Then send RecordingComplete
                    let _ =
                        event_tx_clone.send(ControllerEvent::RecordingComplete(RecordingInfo {
                            path: "/tmp/test2.wav".to_string(),
                            duration: Duration::from_secs(10),
                            size_bytes: 2048,
                        }));
                    break;
                }
            }
        });

        let result = timeout(Duration::from_secs(1), controller.stop_recording()).await;
        assert!(result.is_ok());
        let info = result.unwrap().unwrap();
        assert_eq!(info.path, "/tmp/test2.wav");
        assert_eq!(info.duration, Duration::from_secs(10));
        assert_eq!(info.size_bytes, 2048);
    }

    /// Contract guard: `play_audio_with_options` must always emit
    /// `await_completion: false`. Voicemail (and other apps) rely on
    /// event-driven sequencing via `on_audio_complete`, NOT on the session
    /// blocking on playback. If this ever flips to true, voicemail's
    /// greeting→beep→record chain would break (the session would block the
    /// event loop). This invariant must hold regardless of the `interruptible`
    /// argument.
    #[tokio::test]
    async fn play_audio_with_options_always_emits_await_completion_false() {
        let (controller, _event_tx, mut cmd_rx) = make_controller_with_channels();

        controller
            .play_audio_with_options("prompt.wav", None, false, true)
            .await
            .expect("play_audio_with_options should succeed");

        let cmd = timeout(Duration::from_secs(1), cmd_rx.recv())
            .await
            .expect("timed out waiting for Play command")
            .expect("cmd channel closed");
        match cmd {
            CallCommand::Play { options, .. } => {
                let opts = options.expect("Play must carry options");
                assert!(
                    !opts.await_completion,
                    "app-originated playback must never request await_completion \
                     (voicemail relies on event-driven sequencing)"
                );
            }
            other => panic!("expected CallCommand::Play, got {other:?}"),
        }
    }
}
