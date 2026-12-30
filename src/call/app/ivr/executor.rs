use super::common::{self, ActionResult, SessionData, TerminalAction, WaitEvent};
use super::config::{ActionNode, EntryAction};
use super::fallback::{self, IVR_FALLBACK_USED_KEY};
use super::provider::{
    ActionProvider, ProviderContext, ProviderEvent, SessionContext, SessionEndReason, SessionEndTag,
};
use super::trace::{IvrTraceCollector, IvrTraceEntry, IvrTraceSession};
use crate::call::app::{
    AppAction, AppEvent, ApplicationContext, CallApp, CallAppType, CallController, RecordingInfo,
};
use crate::config::IvrFallbackConfig;
use async_trait::async_trait;
use dashmap::DashMap;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

const IVR_STATUS_KEY: &str = "ivr_status";
const IVR_NAME_KEY: &str = "ivr_name";
const IVR_END_REASON_KEY: &str = "ivr_end_reason";
const IVR_LAST_ERROR_KEY: &str = "ivr_last_error";

/// Shared session var written by `on_exit` when a resumable hand-off
/// (bridge / queue / jump) suspends the flow: the SUSPENDED execution's
/// runtime generation. The proxy's compensating `session_end` trace reads it
/// (via `app_context`) so a real hangup while suspended carries the ORIGINAL
/// execution's identity — never a successor's, never derived from `extra`.
/// Cleared by the next `on_enter` (any new instance owns the lifecycle from
/// there); internal key, never forwarded to the provider as an ivr param.
pub(crate) const IVR_SUSPENDED_EXECUTION_ID_KEY: &str = "_ivr_suspended_execution_id";

/// Source step of a route-point jump, kept until the next app starts or the handoff ends.
#[derive(Clone)]
pub(crate) struct SuspendedJumpTrace(pub crate::rwi::IvrStepTrace);

/// Default number of consecutive no-input prompt cycles before the step IVR
/// asks the provider to resolve (DtmfMenuTimeout). 0 disables the runaway guard.
const DEFAULT_MAX_REPEAT_PROMPTS: u32 = 10;

/// Session var holding the per-IVR re-entry bookkeeping (JSON map) for the
/// re-entry loop guard. Lives in shared session vars so the counter survives
/// across app restarts within one call; never forwarded to the provider
/// (filtered in `on_enter`).
const IVR_REENTRY_STATE_KEY: &str = "_ivr_reentry_state";

/// Default number of times the SAME IVR flow may be (re)started within the
/// re-entry window without real caller input before the executor diverts to
/// the IVR fallback (or hangs up) instead of POSTing another /start cycle.
/// Guards against a provider flow whose last node never terminates the call
/// (e.g. queue/transfer back into this IVR): each restart is a fresh
/// start→step→end cycle that a stateless provider repeats forever.
/// 0 disables the guard.
const DEFAULT_MAX_FLOW_RESTARTS: u32 = 3;

/// Default window (seconds) in which consecutive re-entries of the same IVR
/// flow are counted as a loop. Re-entries spaced further apart reset the
/// counter, so legitimate queue round-trips (ringing + wait) are not
/// misjudged as restart storms.
const DEFAULT_REENTRY_WINDOW_SECS: u64 = 60;

/// Per-flow re-entry bookkeeping persisted under [`IVR_REENTRY_STATE_KEY`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct IvrReentryEntry {
    /// (Re)entries of this flow within the current window.
    count: u32,
    /// RFC3339 timestamp of the last (re)entry.
    ts: String,
    /// `step_id` of the previous cycle's FIRST served node, when known.
    /// Resumed entries serving a different node are flow progress and never
    /// accumulate; only a repeated node counts toward the loop guard.
    /// Absent for state written by older builds (serde default) or for
    /// providers that do not return a step id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_node_id: Option<String>,
}

/// Originating bridge-step context injected by the proxy (`bridge_step_ctx`
/// ivr param) when a resumable voip_bridge returns with buffered DTMF. The
/// executor re-reports the suppressed bridge-DTMF trace from this context —
/// see `StepIvrApp::start`'s resume branch.
#[derive(Debug, Clone, serde::Deserialize)]
struct BridgeStepTraceCtx {
    step_id: Option<String>,
    step_name: Option<String>,
    extra: Option<serde_json::Value>,
    step_start_time: Option<String>,
    step_index: Option<u32>,
}

pub struct StepIvrApp {
    provider: Box<dyn ActionProvider>,
    provider_session: Option<SessionContext>,
    current_node: Option<ActionNode>,
    sess: SessionData,
    pending_menu: Option<PendingMenu>,
    current_track_id: Option<String>,
    interrupt_on_dtmf: bool,
    /// Whether digits must be ignored while the current non-interruptible prompt is playing.
    ignore_prompt_dtmf: bool,
    /// Whether the IVR is currently expecting DTMF input.
    ///
    /// Set to `true` once a `DtmfMenu` greeting finishes playing (or when the
    /// menu has no greeting audio), indicating that the caller may press a key.
    /// Cleared when a DTMF digit is processed, the menu times out, or a new
    /// non-DtmfMenu step begins.
    ///
    /// DTMF events that arrive while this is `false` (e.g. a key pressed during
    /// a plain `Prompt` playback) are silently ignored instead of being
    /// forwarded to the provider, which could derail the flow.
    awaiting_dtmf: bool,
    tts_service: Option<Arc<crate::tts::TtsService>>,
    trace: Option<Arc<IvrTraceCollector>>,
    step_index: u32,
    ivr_name: Option<String>,
    rwi_gateway: Option<crate::rwi::RwiGatewayRef>,
    /// Name of the route that dispatched this call into the IVR.
    route_name: Option<String>,
    /// Passthrough data set by the external provider (echoed back each step).
    custom_data: Option<serde_json::Value>,
    /// Transparent extra JSON object from provider — stored and passed through in events.
    extra: Option<serde_json::Value>,
    /// Previous step start time (RFC3339) for timing reporting.
    step_prev_start_time: Option<String>,
    /// Previous step wall-clock duration in ms.
    step_prev_duration_ms: u64,
    /// How this session entered IVR: `None` (fresh inbound), `"agent"`, `"queue"`.
    transferred_from: Option<String>,
    /// Last transfer target string (for SessionEndReason classification).
    last_transfer_target: Option<String>,
    /// Whether the last terminal action was caused by a DTMF timeout (max
    /// retries exceeded). Used in `on_exit` to classify the end reason as
    /// `Timeout` instead of the generic `Hangup`.
    timeout_induced: bool,
    /// Current step start time (ISO UTC) — set when a step begins, used for step_start_time.
    current_step_start_time: Option<String>,
    /// Monotonic instant when the current step really started (edge-cli response received).
    /// Used to compute the complete step duration including async waits (playback, user input).
    step_start_instant: Option<std::time::Instant>,
    /// Monotonic instant when the pending WaitFor step started (for duration calculation).
    pending_start_instant: Option<std::time::Instant>,
    /// Pending trace entry for a WaitFor step — finalized and recorded when the next event arrives.
    pending_trace: Option<IvrTraceEntry>,
    /// Params passed from a previous IVR via JumpIvr query string, merged into
    /// session variables on `on_enter` so the provider and variable substitution
    /// can reference them.
    ivr_params: Option<HashMap<String, String>>,
    /// Current step provider response metadata.
    current_step_id: Option<String>,
    current_step_name: Option<String>,
    /// Structured trigger that caused the current step (e.g. dtmf with digit detail).
    current_trigger: Option<crate::rwi::TriggerInfo>,
    runtime_vars: Option<Arc<DashMap<String, String>>>,
    /// Session extensions clone stashed in on_enter for use in on_exit.
    /// Only populated when the IVR was started via `ivr.exec`.
    session_extensions: Option<crate::proxy::proxy_call::session_hooks::SessionExtensions>,
    /// Runtime generation paired with `session_extensions` for result ownership.
    app_execution_id: Option<u64>,
    /// DTMF digits received while the current step is non-interruptible (or the
    /// step provider response is in flight). Delivered to the provider on the
    /// next step instead of being silently dropped, so caller input is never lost.
    pending_dtmf: VecDeque<String>,
    /// Runaway guard: consecutive `audio_complete` cycles with no caller input
    /// after which the app probes the provider with `DtmfMenuTimeout`. 0 disables.
    max_repeat_prompts: u32,
    /// Consecutive no-input prompt cycles (reset on any real input / terminal step).
    no_input_prompts: u32,
    /// Whether a `DtmfMenuTimeout` probe was already sent and ignored.
    probe_pending: bool,
    /// Global `[proxy.ivr_fallback]` — when set, provider `/step` failures jump
    /// to a built-in IVR instead of the hardcoded error.wav hangup.
    ivr_fallback: Option<Arc<IvrFallbackConfig>>,
    /// `delay_after_ms` of the prompt currently playing, held in
    /// `on_audio_complete` before the flow advances to the next step.
    pending_audio_delay_ms: u64,
    /// True when this instance resumes an already-started logical flow
    /// (`ivr_resumed` / `_ivr_resume` markers): the first node's lifecycle
    /// trace trigger is `resume` (or `dtmf`), never a second `session_start`.
    resumed_flow: bool,
    /// Session handle captured in `on_enter`, used to route step-level errors
    /// through the unified `CallCommand::ReportCallError` path (log + RWI +
    /// CDR trace). `None` in unit tests that drive the app without a session.
    session_handle: Option<crate::proxy::proxy_call::sip_session::SipSessionHandle>,
    /// Re-entry loop guard: how many times the SAME IVR flow may restart
    /// within `reentry_window_secs` without real caller input before the app
    /// diverts to the IVR fallback / hangs up. 0 disables the guard.
    max_flow_restarts: u32,
    /// Re-entry loop guard window in seconds.
    reentry_window_secs: u64,
}

#[derive(Clone)]
struct PendingMenu {
    entries: HashMap<String, ActionNode>,
    timeout_action: Option<Box<ActionNode>>,
    invalid_action: Option<Box<ActionNode>>,
    max_retries: u32,
    retry_count: u32,
    timeout_ms: u64,
}

impl StepIvrApp {
    pub fn with_provider(provider: Box<dyn ActionProvider>) -> Self {
        Self {
            provider,
            provider_session: None,
            current_node: None,
            sess: SessionData::default(),
            pending_menu: None,
            current_track_id: None,
            interrupt_on_dtmf: false,
            ignore_prompt_dtmf: false,
            awaiting_dtmf: false,
            tts_service: None,
            trace: None,
            step_index: 0,
            ivr_name: None,
            rwi_gateway: None,
            route_name: None,
            custom_data: None,
            extra: None,
            step_prev_start_time: None,
            step_prev_duration_ms: 0,
            transferred_from: None,
            last_transfer_target: None,
            timeout_induced: false,
            current_step_start_time: None,
            step_start_instant: None,
            pending_start_instant: None,
            pending_trace: None,
            current_step_id: None,
            current_step_name: None,
            current_trigger: None,
            runtime_vars: None,
            ivr_params: None,
            session_extensions: None,
            app_execution_id: None,
            pending_dtmf: VecDeque::new(),
            max_repeat_prompts: DEFAULT_MAX_REPEAT_PROMPTS,
            no_input_prompts: 0,
            probe_pending: false,
            ivr_fallback: None,
            pending_audio_delay_ms: 0,
            resumed_flow: false,
            session_handle: None,
            max_flow_restarts: DEFAULT_MAX_FLOW_RESTARTS,
            reentry_window_secs: DEFAULT_REENTRY_WINDOW_SECS,
        }
    }

    /// Test-only convenience: build with a default `StepProvider` for `url`.
    /// Production code uses [`StepIvrApp::with_provider`].
    #[cfg(test)]
    pub fn new(url: impl Into<String>, http_client: reqwest::Client) -> Self {
        let provider = Box::new(super::provider::StepProvider::new(url, http_client));
        Self::with_provider(provider)
    }

    pub fn with_tts(mut self, tts: Option<crate::tts::TtsConfig>) -> Self {
        self.tts_service = tts.map(|cfg| Arc::new(crate::tts::TtsService::new(cfg)));
        self
    }

    /// Attach the IVR trace collector for debugging.
    /// If None is passed, falls back to the global IVR_TRACE (set by IVR Editor addon).
    pub fn with_trace(mut self, trace: Option<Arc<IvrTraceCollector>>) -> Self {
        self.trace = trace;
        self
    }

    fn effective_trace(&self) -> Option<Arc<IvrTraceCollector>> {
        self.trace.clone()
    }

    /// Attach the RWI gateway for real-time event emission.
    pub fn with_rwi_gateway(mut self, gw: Option<crate::rwi::RwiGatewayRef>) -> Self {
        self.rwi_gateway = gw;
        self
    }

    /// Set the IVR name for identification in traces.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.ivr_name = Some(name.into());
        self
    }

    /// Set extra params passed from a previous IVR via JumpIvr query string.
    /// These are merged into session variables on `on_enter`.
    pub fn with_ivr_params(mut self, params: serde_json::Value) -> Self {
        if let Some(obj) = params.as_object() {
            let mut map = HashMap::new();
            for (k, v) in obj {
                if let Some(vs) = v.as_str() {
                    map.insert(k.clone(), vs.to_string());
                }
            }
            self.ivr_params = Some(map);
        }
        self
    }

    /// Set the route name that dispatched this call into the IVR.
    pub fn with_route_name(mut self, name: Option<String>) -> Self {
        self.route_name = name;
        self
    }

    /// Mark this session as re-entered from agent or queue.
    pub fn with_transferred_from(mut self, from: Option<String>) -> Self {
        self.transferred_from = from;
        self
    }

    /// Configure the runaway-loop guard: after `n` consecutive no-input prompt
    /// cycles the app probes the provider with `DtmfMenuTimeout`, and hangs up
    /// if it is still ignored. `0` disables the guard.
    pub fn with_max_repeat_prompts(mut self, n: u32) -> Self {
        self.max_repeat_prompts = n;
        self
    }

    /// Configure the re-entry loop guard: when the same IVR flow is restarted
    /// more than `n` times within [`Self::with_reentry_window_secs`] without
    /// real caller input, the next entry diverts to the IVR fallback (or hangs
    /// up) instead of POSTing another `/start` cycle. `0` disables the guard.
    pub fn with_max_flow_restarts(mut self, n: u32) -> Self {
        self.max_flow_restarts = n;
        self
    }

    /// Re-entry loop guard window in seconds (see
    /// [`Self::with_max_flow_restarts`]). Re-entries spaced further apart
    /// reset the counter.
    pub fn with_reentry_window_secs(mut self, secs: u64) -> Self {
        self.reentry_window_secs = secs;
        self
    }

    /// Attach global `[proxy.ivr_fallback]` for session-level recovery.
    pub fn with_ivr_fallback(mut self, config: Option<Arc<IvrFallbackConfig>>) -> Self {
        self.ivr_fallback = config;
        self
    }

    fn pending_take(&mut self) -> Option<IvrTraceEntry> {
        self.pending_trace.take()
    }

    /// Seed an `IvrTraceEntry` with the fields common to every trace site
    /// (identity, current step, timings zeroed, no end markers). Callers
    /// override the per-site fields (step end time, duration, end markers,
    /// successor ids) via struct-update syntax.
    #[allow(clippy::too_many_arguments)]
    fn trace_entry(
        &self,
        session_id: &str,
        caller: &str,
        callee: &str,
        trigger: crate::rwi::TriggerInfo,
        action_type: &str,
        action_json: Option<String>,
        error: Option<String>,
        step_id: Option<String>,
        step_name: Option<String>,
    ) -> IvrTraceEntry {
        IvrTraceEntry {
            session_id: session_id.to_string(),
            caller: caller.to_string(),
            callee: callee.to_string(),
            step_index: self.step_index,
            trigger,
            provider_url: None,
            action_type: action_type.to_string(),
            action_json,
            error,
            step_id,
            step_name,
            step_start_time: self.current_step_start_time.clone(),
            step_end_time: None,
            duration_ms: 0,
            extra: self.extra.clone(),
            end_reason: None,
            end_detail: None,
            next_node_id: None,
            next_step_id: None,
            end: None,
        }
    }

    fn record_trace(&self, mut entry: IvrTraceEntry) {
        // Completion contract, enforced at the SINGLE choke point every step
        // trace passes through: each emitted entry carries `step_end_time`
        // (the completion marker) and `step_start_time` (falling back to the
        // end so `end >= start` always holds) — `duration_ms` is non-optional
        // by type. A site that left a stamp unset is repaired here, so
        // consumers can rely on both fields unconditionally. The same
        // normalized entry feeds the CDR collector and the RWI fan-out.
        if entry.step_end_time.is_none() {
            entry.step_end_time = Some(chrono::Utc::now().to_rfc3339());
        }
        if entry.step_start_time.is_none() {
            entry.step_start_time = entry.step_end_time.clone();
        }
        // Provider payloads and trigger details can contain credentials or collected numbers.
        // Keep the durable observation limited to executed-node identity and outcome.
        let end_reason = serde_json::json!(entry.end_reason);
        tracing::info!(
            event = "ivr.step_completed",
            session_id = %entry.session_id,
            app_execution_id = self.app_execution_id.map(|id| id.to_string()).unwrap_or_default(),
            step_index = entry.step_index,
            step_id = entry.step_id.as_deref().unwrap_or(""),
            step_name = entry.step_name.as_deref().unwrap_or(""),
            trigger = %entry.trigger.r#type,
            action_type = %entry.action_type,
            step_start_time = entry.step_start_time.as_deref().unwrap_or(""),
            step_end_time = entry.step_end_time.as_deref().unwrap_or(""),
            duration_ms = entry.duration_ms,
            next_node_id = entry.next_node_id.as_deref().unwrap_or(""),
            end = entry.end.unwrap_or(false),
            end_reason = end_reason.as_str().unwrap_or(""),
            failed = entry.error.is_some(),
            "IVR step completed"
        );
        if let Some(ref handle) = self.session_handle {
            let detail = serde_json::json!({
                "event": "ivr.step_completed",
                "session_id": entry.session_id,
                "app_execution_id": self.app_execution_id,
                "step_index": entry.step_index,
                "step_id": entry.step_id,
                "step_name": entry.step_name,
                "trigger": entry.trigger.r#type,
                "action_type": entry.action_type,
                "step_start_time": entry.step_start_time,
                "step_end_time": entry.step_end_time,
                "duration_ms": entry.duration_ms,
                "next_node_id": entry.next_node_id,
                "end": entry.end.unwrap_or(false),
                "end_reason": entry.end_reason,
                "failed": entry.error.is_some(),
            });
            // Shutdown may stop consuming commands before on_exit completes; the log above
            // remains the terminal observation even when the CDR command cannot be consumed.
            if let Err(error) = handle.send_command(crate::call::domain::CallCommand::Trace {
                event: crate::call_errors::TraceEvent::new(
                    crate::call_errors::TraceKind::Ivr, "IVR step completed",
                ).detail(detail),
            }) {
                warn!(call_id = %entry.session_id, session_id = %entry.session_id,
                    step_id = ?entry.step_id, %error, "Failed to submit IVR CDR trace");
            }
        }
        if let Some(t) = self.effective_trace() {
            let ent = entry.clone();
            crate::utils::spawn(async move {
                t.record_entry(ent).await;
            });
        }
        if let Some(ref gw) = self.rwi_gateway {
            let call_id = entry.session_id.clone();
            let ev = crate::rwi::IvrStepTrace {
                call_id: call_id.clone(),
                session_id: entry.session_id.clone(),
                // Identity comes straight from THIS runtime instance — the
                // single source of truth for every executor-emitted trace.
                app_execution_id: self.app_execution_id,
                caller: entry.caller.clone(),
                callee: entry.callee.clone(),
                step_index: entry.step_index,
                trigger: entry.trigger.clone(),
                action_type: entry.action_type.clone(),
                action_json: entry.action_json.clone(),
                error: entry.error.clone(),
                step_id: entry.step_id,
                step_name: entry.step_name,
                step_start_time: entry.step_start_time,
                step_end_time: entry.step_end_time,
                duration_ms: entry.duration_ms,
                extra: entry.extra,
                sip_headers: Some(self.sess.sip_headers.clone()),
                end_reason: entry.end_reason,
                end_detail: entry.end_detail,
                next_node_id: entry.next_node_id,
                next_step_id: entry.next_step_id,
                end: entry.end,
            }
            // Belt-and-braces: the entry was normalized above, so this is a
            // no-op today — it keeps the "emitted event always carries both
            // stamps" guarantee local to the construction site as well.
            .with_completion_stamps();
            if ev.action_type == "JumpIvr"
                && ev.end_reason == Some(SessionEndTag::TransferToIvr)
                && ev.end_detail.as_deref().is_some_and(|target| target.starts_with("toivr:"))
                && let Some(extensions) = &self.session_extensions
            {
                extensions.write().insert(SuspendedJumpTrace(ev));
                return;
            }
            let guard = gw.read();
            guard.fan_out(&call_id, &ev);
        }
    }

    /// Emit the unified `call_error` RWI event for a step-IVR failure, logged
    /// at the registry severity's level. Used for provider `/step` and `/fail`
    /// failures; the CDR-side trace entry is the existing `ivr_step_trace`.
    fn report_step_error(
        &self,
        info: &'static crate::call_errors::CallErrInfo,
        detail: Option<serde_json::Value>,
    ) {
        // Preferred: route through the session so the error is logged, emitted
        // as `call_error`, AND recorded as a `TraceKind::Error` CDR entry.
        if let Some(ref handle) = self.session_handle {
            let _ = handle.send_command(crate::call::domain::CallCommand::ReportCallError {
                stage: "ivr_step".to_string(),
                app: info.app.to_string(),
                code: info.code.to_string(),
                severity: info.severity,
                message: info.message.to_string(),
                sip_status: info.sip_status,
                detail,
            });
            return;
        }
        // Fallback (no session, e.g. unit tests): log + RWI event only.
        let call_id = self.provider_session_context().session_id;
        crate::call_errors::log_call_error(&call_id, "ivr_step", info, detail.clone());
        if let Some(ref gw) = self.rwi_gateway {
            let ev = crate::rwi::CallError::from_info(call_id.clone(), "ivr_step", info, detail);
            gw.read().fan_out(&call_id, &ev);
        }
    }

    fn increment_total_steps(&self) {
        if let Some(t) = self.effective_trace() {
            let sid = self.provider_session_context().session_id;
            crate::utils::spawn(async move {
                t.increment_steps(&sid).await;
            });
        }
    }

    /// Write a string into the shared session-extensions bag (visible to the
    /// owning `SipSession` via `session_ext_get` — same underlying map).
    fn set_session_ext(&self, key: &str, value: impl Into<String>) {
        let value = value.into();
        if value.is_empty() {
            return;
        }
        if let Some(ref ext) = self.session_extensions {
            let mut guard = ext.write();
            if let Some(existing) = guard.get_mut::<std::collections::HashMap<String, String>>() {
                existing.insert(key.to_string(), value);
            } else {
                let mut m = std::collections::HashMap::new();
                m.insert(key.to_string(), value);
                guard.insert(m);
            }
        }
    }

    async fn record_session_start(
        &self,
        session_id: &str,
        caller: &str,
        callee: &str,
        direction: &str,
    ) {
        if let Some(t) = self.effective_trace() {
            let sess = IvrTraceSession {
                session_id: session_id.to_string(),
                caller: caller.to_string(),
                callee: callee.to_string(),
                direction: direction.to_string(),
                ivr_name: self.ivr_name.clone(),
                started_at: chrono::Utc::now(),
                ended_at: None,
                total_steps: 0,
                status: "active".to_string(),
            };
            crate::utils::spawn(async move {
                t.record_session(sess).await;
            });
        }
    }

    async fn record_session_end(&self, status: &str) {
        let session_id = self.provider_session_context().session_id;
        if let Some(t) = self.effective_trace() {
            let sid = session_id;
            let st = status.to_string();
            crate::utils::spawn(async move {
                t.update_session_end(&sid, chrono::Utc::now(), &st).await;
            });
        }
    }

    fn set_runtime_status(&self, ctx: &ApplicationContext, status: &str) {
        ctx.set_var(IVR_STATUS_KEY, status);
        if let Some(name) = &self.ivr_name {
            ctx.set_var(IVR_NAME_KEY, name);
        }
    }

    fn set_runtime_error(&self, ctx: &ApplicationContext, error: &str) {
        ctx.set_var(IVR_LAST_ERROR_KEY, error);
    }

    fn set_runtime_error_shared(&self, error: &str) {
        if let Some(vars) = &self.runtime_vars {
            vars.insert(IVR_LAST_ERROR_KEY.to_string(), error.to_string());
            if let Some(name) = &self.ivr_name {
                vars.insert(IVR_NAME_KEY.to_string(), name.clone());
            }
        }
    }

    fn set_runtime_status_shared(&self, status: &str) {
        if let Some(vars) = &self.runtime_vars {
            vars.insert(IVR_STATUS_KEY.to_string(), status.to_string());
            if let Some(name) = &self.ivr_name {
                vars.insert(IVR_NAME_KEY.to_string(), name.clone());
            }
        }
    }

    fn set_runtime_end_reason_shared(&self, reason: &str) {
        if let Some(vars) = &self.runtime_vars {
            vars.insert(IVR_END_REASON_KEY.to_string(), reason.to_string());
            vars.insert(IVR_STATUS_KEY.to_string(), reason.to_string());
            if let Some(name) = &self.ivr_name {
                vars.insert(IVR_NAME_KEY.to_string(), name.clone());
            }
        }
    }

    /// Freeze the SUSPENDED execution's identity in shared session vars so
    /// the proxy's compensating `session_end` (real hangup while suspended on
    /// a bridge / queue / jump hand-off) keys to THIS execution, not the
    /// successor that may start later. No identity → no stash (the field is
    /// then omitted downstream; it is never guessed).
    fn stash_suspended_execution_id(&self) {
        if let (Some(vars), Some(id)) = (&self.runtime_vars, self.app_execution_id) {
            vars.insert(IVR_SUSPENDED_EXECUTION_ID_KEY.to_string(), id.to_string());
        }
    }

    fn end_reason_label(
        reason: &crate::call::app::ExitReason,
        transfer_target: Option<&str>,
    ) -> &'static str {
        match reason {
            crate::call::app::ExitReason::Normal => "normal",
            crate::call::app::ExitReason::Hangup => "hangup",
            crate::call::app::ExitReason::RemoteHangup(_) => "remote_hangup",
            crate::call::app::ExitReason::Transferred => match transfer_target {
                Some(t) => Self::transfer_reason_label(t),
                None => "transferred",
            },
            crate::call::app::ExitReason::Error(_) => "error",
            crate::call::app::ExitReason::Cancelled => "cancelled",
            crate::call::app::ExitReason::Chained => "chained",
        }
    }

    /// Coarse label for a transfer target — mirrors
    /// [`Self::classify_transfer_target`] so the `ivr_end_reason` /
    /// `ivr_status` variables agree with the structured `SessionEndTag`.
    fn transfer_reason_label(target: &str) -> &'static str {
        match Self::classify_transfer_target(target) {
            SessionEndTag::TransferToQueue => "transfer_to_queue",
            SessionEndTag::TransferToIvr => "transfer_to_ivr",
            _ => "transfer",
        }
    }

    /// Classify a transfer target into the session-level end tag.
    ///
    /// Shared by `on_exit` (SessionEndReason construction) and the terminal
    /// step trace (resumable hand-off entries carrying the end reason inline,
    /// see `terminal_handoff_end`).
    fn classify_transfer_target(target: &str) -> SessionEndTag {
        if target.starts_with("queue:") {
            SessionEndTag::TransferToQueue
        } else if target.starts_with("toivr:") || target.starts_with("ivr:") {
            SessionEndTag::TransferToIvr
        } else {
            SessionEndTag::Transfer
        }
    }

    /// Whether a terminal transfer from `node` resumes the same logical flow
    /// (bridge/queue with a return app, or a JumpIvr) — the exact condition
    /// under which `on_exit` suppresses its `session_end` entry.
    fn is_resumable_handoff(node: &ActionNode, target: &str) -> bool {
        match &node.action {
            EntryAction::Bridge {
                return_app: Some(_),
                ..
            }
            | EntryAction::Transfer {
                return_app: Some(_),
                ..
            }
            | EntryAction::Queue {
                return_app: Some(_),
                ..
            } => true,
            _ => matches!(
                Self::classify_transfer_target(target),
                SessionEndTag::TransferToIvr
            ),
        }
    }

    fn action_type_label(action: &EntryAction) -> &'static str {
        match action {
            EntryAction::Transfer { .. } => "Transfer",
            EntryAction::Queue { .. } => "Queue",
            EntryAction::Menu { .. } => "Menu",
            EntryAction::Voicemail { .. } => "Voicemail",
            EntryAction::Play { .. } => "Play",
            EntryAction::Repeat => "Repeat",
            EntryAction::Exit => "Exit",
            EntryAction::Hangup { .. } => "Hangup",
            EntryAction::CollectExtension { .. } => "CollectExtension",
            EntryAction::Collect { .. } => "Collect",
            EntryAction::Webhook { .. } => "Webhook",
            EntryAction::PlayAndHangup { .. } => "PlayAndHangup",
            EntryAction::Back => "Back",
            EntryAction::Prompt { .. } => "Prompt",
            EntryAction::DtmfMenu { .. } => "DtmfMenu",
            EntryAction::CollectDtmf { .. } => "CollectDtmf",
            EntryAction::InputPhone { .. } => "InputPhone",
            EntryAction::InputVoice { .. } => "InputVoice",
            EntryAction::Api { .. } => "Api",
            EntryAction::Torecord { .. } => "Torecord",
            EntryAction::RecordStart { .. } => "RecordStart",
            EntryAction::RecordStop { .. } => "RecordStop",
            EntryAction::JumpIvr { .. } => "JumpIvr",
            EntryAction::RouteToAgent { .. } => "RouteToAgent",
            EntryAction::Bridge { .. } => "Bridge",
            EntryAction::StartApp { .. } => "StartApp",
        }
    }

    async fn __exec_node(
        &mut self,
        ctrl: &mut CallController,
        ctx: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        let node = self
            .current_node
            .as_ref()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("IVR executor: no current node to execute"))?;

        // Publish the current node into the session-extensions string bag so
        // session-side snapshots (transfer source recording, queue dispatch
        // context) can attribute the flow position to this node.
        {
            let node_id = node
                .step_id
                .clone()
                .or_else(|| self.current_step_id.clone())
                .or_else(|| node.step_name.clone())
                .or_else(|| self.current_step_name.clone());
            if let Some(node_id) = node_id {
                self.set_session_ext("ivr_node", node_id);
            }
        }

        // Executing a node means the flow has left any DtmfMenu waiting state.
        // Cancel the `ivr_dtmf_timeout` that was armed while the menu awaited
        // input. If it were left running it would fire `dtmf_timeout` at
        // whatever node runs next (e.g. a PROMPT_BREAK step before a
        // to-agent transfer), which the provider doesn't expect and answers
        // with hangup — killing the call before the transfer ever starts.
        ctrl.cancel_timeout("ivr_dtmf_timeout");

        // Reset the awaiting_dtmf flag unless this node is a DtmfMenu (which
        // will re-arm it via execute_node once the greeting finishes).
        if !node.action.is_dtmf_menu() {
            self.awaiting_dtmf = false;
        }

        let node_type_str = Self::action_type_label(&node.action).to_string();
        let action_json = serde_json::to_string(&node).ok();
        // Stamp THIS node's start here — not only in `request_next` — so
        // chained nodes (`node.next`, which skip `request_next`) don't inherit
        // the previous step's start. Every node's trace must bracket its own
        // execution: `step_start_time` and the duration instant are captured
        // together, keeping `duration_ms == step_end_time - step_start_time`
        // meaningful for consumers.
        let start = std::time::Instant::now();
        self.current_step_start_time = Some(chrono::Utc::now().to_rfc3339());
        self.step_start_instant = Some(start);
        let result = self.execute_node(&node, ctrl, ctx).await;
        let elapsed_ms = start.elapsed().as_millis() as u64;
        let step_end = chrono::Utc::now().to_rfc3339();

        let step_id = node
            .step_id
            .clone()
            .or_else(|| self.current_step_id.clone());
        let step_name = node
            .step_name
            .clone()
            .or_else(|| self.current_step_name.clone());

        let trigger = self
            .current_trigger
            .clone()
            .unwrap_or_else(|| crate::rwi::TriggerInfo::new("action_execute"));

        self.current_trigger = None;

        let provider_session = self.provider_session_context();
        let session_id = provider_session.session_id;
        let caller = provider_session.caller;
        let callee = provider_session.callee;

        match result {
            Ok(action_result) => {
                // Finalize any pending trace (from a previous WaitFor step) before
                // recording the current step's trace. The current node IS that
                // step's successor — carry its id as the step's next pointer.
                if let Some(mut pending) = self.pending_take() {
                    let end = std::time::Instant::now();
                    let duration = self
                        .pending_start_instant
                        .map(|s| end.duration_since(s).as_millis() as u64)
                        .unwrap_or(0);
                    let step_end = chrono::Utc::now().to_rfc3339();
                    let next_id = node
                        .step_id
                        .clone()
                        .or_else(|| step_id.clone())
                        .or_else(|| node.step_name.clone());
                    pending.next_node_id = next_id.clone();
                    pending.next_step_id = next_id;
                    self.record_trace(IvrTraceEntry {
                        step_end_time: Some(step_end),
                        duration_ms: duration,
                        ..pending
                    });
                }
                let app_action = match action_result {
                    ActionResult::Terminal(terminal) => {
                        self.step_index += 1;
                        self.increment_total_steps();
                        // Lifecycle exactly-once: resumable hand-offs (bridge/
                        // queue with a return app, JumpIvr) suppress the
                        // executor's `session_end` entry — the flow continues
                        // in the successor. Surface the hand-off reason on
                        // THIS step's completion entry so consumers still
                        // observe why the IVR segment ended (and where it
                        // went). Plain terminal transfers keep end_reason
                        // unset — on_exit's session_end carries it.
                        let handoff_end = match &terminal {
                            TerminalAction::Transfer(target) => {
                                Self::is_resumable_handoff(&node, target).then(|| {
                                    (Self::classify_transfer_target(target), target.clone())
                                })
                            }
                            _ => None,
                        };
                        // Terminal flow marker: this step ended the flow. A
                        // resumable hand-off (queue/bridge with a return app,
                        // JumpIvr resume) does NOT end the logical flow — it
                        // continues in the successor — so no `end` marker.
                        let flow_ended = !matches!(
                            &terminal,
                            TerminalAction::Transfer(target)
                                if Self::is_resumable_handoff(&node, target)
                        );
                        let mut trace = self.trace_entry(
                            &session_id,
                            &caller,
                            &callee,
                            trigger.clone(),
                            &node_type_str,
                            action_json,
                            None,
                            step_id.clone(),
                            step_name.clone(),
                        );
                        if let EntryAction::JumpIvr { params, .. } = &node.action
                            && let Some(id) = params.get("handoff_id").filter(|id| !id.is_empty())
                        {
                            let extra = trace.extra.get_or_insert_with(|| serde_json::json!({}));
                            if let Some(extra) = extra.as_object_mut() {
                                extra.insert(
                                    "handoff_id".into(),
                                    serde_json::Value::String(id.clone()),
                                );
                            }
                        }
                        self.record_trace(IvrTraceEntry {
                            step_end_time: Some(step_end),
                            duration_ms: elapsed_ms,
                            end_reason: handoff_end.as_ref().map(|(tag, _)| tag.clone()),
                            end_detail: handoff_end.map(|(_, target)| target),
                            end: flow_ended.then_some(true),
                            ..trace
                        });
                        match terminal {
                            TerminalAction::Transfer(target) => {
                                self.last_transfer_target = Some(target.clone());
                                AppAction::Transfer(target)
                            }
                            TerminalAction::Hangup { reason, code } => {
                                AppAction::Hangup { reason, code }
                            }
                            TerminalAction::Exit => AppAction::Exit,
                        }
                    }
                    ActionResult::ImmediateAudioComplete => {
                        // Reuse pending-trace completion so the no-media Prompt remains observable.
                        self.pending_start_instant = self.step_start_instant;
                        self.pending_trace = Some(self.trace_entry(
                            &session_id,
                            &caller,
                            &callee,
                            trigger.clone(),
                            &node_type_str,
                            action_json,
                            None,
                            step_id.clone(),
                            step_name.clone(),
                        ));
                        self.current_node = Some(
                            self.request_next(Some(ProviderEvent::AudioComplete {
                                interrupted: false,
                            }))
                            .await?,
                        );
                        return Box::pin(self.__exec_node(ctrl, ctx)).await;
                    }
                    ActionResult::ChainedTo(next) => {
                        self.current_trigger = Some(crate::rwi::TriggerInfo::new("chained"));
                        self.current_node = Some(next);
                        return Box::pin(self.__exec_node(ctrl, ctx)).await;
                    }
                    ActionResult::StartSubApp(sub_app) => {
                        self.step_index += 1;
                        self.increment_total_steps();
                        return Ok(AppAction::Chain(sub_app));
                    }
                    ActionResult::WaitFor(ref wait_event) => {
                        // InputPhone collects digits synchronously; forward to provider
                        if matches!(node.action, EntryAction::InputPhone { .. }) {
                            let (provider_event, step_trigger) = match wait_event {
                                WaitEvent::DtmfCollected { .. } => {
                                    let number = self
                                        .sess
                                        .variables
                                        .get("phone_number")
                                        .cloned()
                                        .unwrap_or_default();
                                    (
                                        ProviderEvent::PhoneCollected {
                                            number: number.clone(),
                                        },
                                        crate::rwi::TriggerInfo::with_detail(
                                            "phone_collected",
                                            serde_json::json!({ "number": number }),
                                        ),
                                    )
                                }
                                WaitEvent::DtmfTimeout => (
                                    ProviderEvent::DtmfTimeout,
                                    crate::rwi::TriggerInfo::new("dtmf_timeout"),
                                ),
                                other => {
                                    tracing::warn!(
                                        "InputPhone wait produced an unexpected event; treating as dtmf_timeout"
                                    );
                                    let _ = other;
                                    (
                                        ProviderEvent::DtmfTimeout,
                                        crate::rwi::TriggerInfo::new("dtmf_timeout"),
                                    )
                                }
                            };
                            self.pending_start_instant = self.step_start_instant;
                            self.pending_trace = Some(self.trace_entry(
                                &session_id,
                                &caller,
                                &callee,
                                step_trigger,
                                &node_type_str,
                                action_json,
                                None,
                                step_id.clone(),
                                step_name.clone(),
                            ));
                            // The pending trace is flushed by `request_next`
                            // once the successor resolves, so this step's
                            // event carries its next pointer.
                            self.current_node =
                                Some(self.request_next(Some(provider_event)).await?);
                            return Box::pin(self.__exec_node(ctrl, ctx)).await;
                        }

                        // Mid-call record_start / record_stop: do not wait; ask
                        // provider for the next action immediately.
                        if let WaitEvent::RecordControlDone { started } = wait_event {
                            let provider_event = match &node.action {
                                EntryAction::RecordStart {
                                    segment_type, id, ..
                                } => ProviderEvent::RecordingStarted {
                                    segment_type: segment_type
                                        .clone()
                                        .unwrap_or_else(|| "ivr".into()),
                                    segment_id: id.clone().unwrap_or_default(),
                                },
                                EntryAction::RecordStop { reason } => {
                                    ProviderEvent::RecordingStopped {
                                        reason: reason.clone(),
                                    }
                                }
                                _ => ProviderEvent::RecordingStopped { reason: None },
                            };
                            let _ = started;
                            self.step_index += 1;
                            self.increment_total_steps();
                            // Resolve the successor FIRST so the record-control
                            // step's trace can carry its next pointer.
                            let (next_node, next_id) = if let Some(ref next) = node.next {
                                let id = next.step_id.clone().or_else(|| next.step_name.clone());
                                (Some(*next.clone()), id)
                            } else {
                                let next = self.request_next(Some(provider_event)).await?;
                                let id = next.step_id.clone().or_else(|| next.step_name.clone());
                                (Some(next), id)
                            };
                            self.record_trace(IvrTraceEntry {
                                step_end_time: Some(step_end),
                                duration_ms: elapsed_ms,
                                next_node_id: next_id.clone(),
                                next_step_id: next_id,
                                ..self.trace_entry(
                                    &session_id,
                                    &caller,
                                    &callee,
                                    trigger.clone(),
                                    &node_type_str,
                                    action_json,
                                    None,
                                    step_id.clone(),
                                    step_name.clone(),
                                )
                            });
                            self.current_trigger =
                                Some(crate::rwi::TriggerInfo::new("record_control"));
                            self.current_node = next_node;
                            return Box::pin(self.__exec_node(ctrl, ctx)).await;
                        }

                        // API/webhook executed synchronously inside
                        // execute_action: the status/body are already in hand,
                        // and nothing downstream ever delivers ApiResponse as
                        // a ControllerEvent — waiting for one stalls the flow
                        // forever (acceptance §3.2.1.1 api row: "no flow
                        // advance after api/ApiResponse"). Ask the provider
                        // for the successor NOW; the provider owns the
                        // branch/dynamic-tree decision for the response
                        // (third_party getDynamicTree merges here), so
                        // `node.next` must NOT short-circuit it.
                        if let WaitEvent::ApiResponse { status, body } = wait_event {
                            // Resolving the successor changes the live step identity and timing.
                            let mut trace = IvrTraceEntry {
                                step_end_time: Some(step_end),
                                duration_ms: elapsed_ms,
                                ..self.trace_entry(
                                    &session_id,
                                    &caller,
                                    &callee,
                                    crate::rwi::TriggerInfo::with_detail(
                                        "api_response",
                                        serde_json::json!({ "status": status }),
                                    ),
                                    &node_type_str,
                                    action_json,
                                    None,
                                    step_id.clone(),
                                    step_name.clone(),
                                )
                            };
                            let next = self
                                .request_next(Some(ProviderEvent::ApiResponse {
                                    status: *status,
                                    body: body.clone(),
                                }))
                                .await?;
                            let next_id =
                                next.step_id.clone().or_else(|| next.step_name.clone());
                            trace.next_node_id = next_id.clone();
                            trace.next_step_id = next_id;
                            self.record_trace(trace);
                            self.current_trigger =
                                Some(crate::rwi::TriggerInfo::new("api_response"));
                            self.current_node = Some(next);
                            return Box::pin(self.__exec_node(ctrl, ctx)).await;
                        }

                        let step_trigger = match wait_event {
                            WaitEvent::DtmfCollected { digit } => {
                                crate::rwi::TriggerInfo::with_detail(
                                    "dtmf_collected",
                                    serde_json::json!({ "digit": digit }),
                                )
                            }
                            WaitEvent::DtmfTimeout => crate::rwi::TriggerInfo::new("dtmf_timeout"),
                            _ => trigger.clone(),
                        };
                        self.pending_start_instant = self.step_start_instant;
                        self.pending_trace = Some(self.trace_entry(
                            &session_id,
                            &caller,
                            &callee,
                            step_trigger,
                            &node_type_str,
                            action_json,
                            None,
                            step_id.clone(),
                            step_name.clone(),
                        ));
                        AppAction::Continue
                    }
                };
                Ok(app_action)
            }
            Err(e) => {
                // Recover via /fail → IVR fallback instead of ending the session,
                // then record the failed step with the recovery node as its next
                // pointer.
                let error_text = e.to_string();
                let recovery = self.recover_from_execute_failure(e).await?;
                let next_id = recovery
                    .step_id
                    .clone()
                    .or_else(|| recovery.step_name.clone());
                self.record_trace(IvrTraceEntry {
                    step_end_time: Some(step_end),
                    duration_ms: elapsed_ms,
                    next_node_id: next_id.clone(),
                    next_step_id: next_id,
                    ..self.trace_entry(
                        &session_id,
                        &caller,
                        &callee,
                        trigger,
                        &node_type_str,
                        action_json,
                        Some(error_text),
                        step_id,
                        step_name,
                    )
                });
                self.current_node = Some(recovery);
                return Box::pin(self.__exec_node(ctrl, ctx)).await;
            }
        }
    }

    fn get_sip_headers(&self) -> Option<HashMap<String, String>> {
        if self.sess.sip_headers.is_empty() {
            None
        } else {
            Some(self.sess.sip_headers.clone())
        }
    }

    fn provider_session_context(&self) -> SessionContext {
        match self.provider_session.clone() {
            Some(ctx) => ctx,
            None => self.build_session_context_from_vars(),
        }
    }

    /// Build a [`SessionContext`] from the executor's session state. Shared by
    /// `provider_session_context` (no provider session yet) and the provider
    /// failure path.
    fn build_session_context_from_vars(&self) -> SessionContext {
        SessionContext {
            session_id: self
                .sess
                .variables
                .get("session_id")
                .cloned()
                .unwrap_or_default(),
            root_session_id: None,
            app_execution_id: 0,
            caller: self
                .sess
                .variables
                .get("caller")
                .cloned()
                .unwrap_or_default(),
            callee: self
                .sess
                .variables
                .get("callee")
                .cloned()
                .unwrap_or_default(),
            direction: self
                .sess
                .variables
                .get("direction")
                .cloned()
                .unwrap_or_default(),
            tenant_id: self.sess.variables.get("tenant_id").cloned(),
            ivr_id: self.sess.variables.get("ivr_id").cloned(),
            variables: self.sess.variables.clone(),
            sip_headers: self.get_sip_headers(),
            route_name: self.route_name.clone(),
            custom_data: self.custom_data.clone(),
            transferred_from: self.transferred_from.clone(),
        }
    }

    fn fallback_already_used(&self) -> bool {
        self.sess
            .variables
            .get(IVR_FALLBACK_USED_KEY)
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
            || self
                .runtime_vars
                .as_ref()
                .and_then(|v| v.get(IVR_FALLBACK_USED_KEY).map(|e| e.value().clone()))
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false)
    }

    fn mark_fallback_used(&mut self) {
        self.sess
            .variables
            .insert(IVR_FALLBACK_USED_KEY.into(), "1".into());
        if let Some(ref runtime) = self.runtime_vars {
            runtime.insert(IVR_FALLBACK_USED_KEY.into(), "1".into());
        }
    }

    fn hangup_error_node() -> ActionNode {
        ActionNode::with_next(
            EntryAction::Prompt {
                file: Some("sounds/error.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: false,
                tts_api_url: None,
                delay_before_ms: 0,
                delay_after_ms: 0,
            },
            ActionNode::new(EntryAction::hangup_none()),
        )
    }

    /// Identity used by the re-entry loop guard: the IVR name when known,
    /// else the route name, else a shared bucket so unnamed flows still
    /// count against one counter.
    fn reentry_identity(&self) -> String {
        self.ivr_name
            .clone()
            .or_else(|| self.route_name.clone())
            .unwrap_or_else(|| "step_ivr".to_string())
    }

    /// Clear the re-entry guard bookkeeping — called when the caller provides
    /// real input (DTMF), proving the flow is making progress.
    fn clear_reentry_state(&self, context: &ApplicationContext) {
        context.session_vars.remove(IVR_REENTRY_STATE_KEY);
    }

    /// Load the shared per-flow re-entry bookkeeping. Tolerates state written
    /// by older builds — missing fields fall back to their serde defaults.
    fn load_reentry_state(context: &ApplicationContext) -> HashMap<String, IvrReentryEntry> {
        context
            .session_vars
            .get(IVR_REENTRY_STATE_KEY)
            .and_then(|e| serde_json::from_str(e.value()).ok())
            .unwrap_or_default()
    }

    /// Persist the re-entry bookkeeping back into shared session vars.
    fn save_reentry_state(
        &self,
        context: &ApplicationContext,
        state: &HashMap<String, IvrReentryEntry>,
    ) {
        context.session_vars.insert(
            IVR_REENTRY_STATE_KEY.to_string(),
            serde_json::to_string(state).unwrap_or_default(),
        );
    }

    /// Window-aware entry-count bump shared by both guard phases. Resets to 1
    /// when the last entry lies outside `reentry_window_secs`. Persists the
    /// state and returns the updated count.
    fn bump_reentry_count(
        &self,
        context: &ApplicationContext,
        state: &mut HashMap<String, IvrReentryEntry>,
        ivr_key: &str,
        now: chrono::DateTime<chrono::Utc>,
        window: chrono::Duration,
    ) -> u32 {
        let count = match state.get_mut(ivr_key) {
            Some(entry) => {
                let last = entry.ts.parse::<chrono::DateTime<chrono::Utc>>().ok();
                let within_window = last
                    .map(|t| now.signed_duration_since(t) < window)
                    .unwrap_or(false);
                if within_window {
                    entry.count += 1;
                    entry.ts = now.to_rfc3339();
                    entry.count
                } else {
                    // Outside the window this is a fresh, legitimate entry.
                    entry.count = 1;
                    entry.ts = now.to_rfc3339();
                    1
                }
            }
            None => {
                state.insert(
                    ivr_key.to_string(),
                    IvrReentryEntry {
                        count: 1,
                        ts: now.to_rfc3339(),
                        last_node_id: None,
                    },
                );
                1
            }
        };
        self.save_reentry_state(context, state);
        count
    }

    /// Divert the call on a proven re-entry loop: the IVR fallback (at most
    /// once per call) or, unconfigured/already used, error tone + hangup.
    fn reentry_loop_divert(&mut self, ivr_key: &str, count: u32) -> ActionNode {
        tracing::warn!(
            ivr = %ivr_key,
            count,
            max_restarts = self.max_flow_restarts,
            window_secs = self.reentry_window_secs,
            "StepIvrApp: IVR re-entry loop detected — diverting to ivr_fallback/hangup instead of restarting the flow"
        );
        self.enter_ivr_fallback_node("reentry_loop")
    }

    /// Pre-`/start` half of the session-level re-entry loop guard.
    ///
    /// State lives in shared session vars so the counter survives across app
    /// restarts (each re-entry constructs a fresh `StepIvrApp`, which would
    /// otherwise reset every in-app counter). Semantics:
    /// * a stored count already past `max_flow_restarts` blocks the entry
    ///   BEFORE `/start`, whatever kind of entry this is (backstop — the
    ///   previous cycle already proved the loop);
    /// * FRESH entries — a plain re-entry of the flow (no `ivr_resumed`
    ///   marker: `exit`-terminated flows, `start_app` returns) — count here,
    ///   where the loop evidence exists without any provider round-trip;
    /// * RESUMED entries (voip_bridge / queue returns, JumpIvr resume — the
    ///   per-node progression of one logical flow) are NOT counted here: the
    ///   served node may simply be the next one. [`Self::note_reentry_node`]
    ///   judges them by node identity after the first `/step`.
    ///
    /// Returns the fallback [`ActionNode`] to divert to, or `None` to proceed.
    fn check_reentry_loop(
        &mut self,
        context: &ApplicationContext,
        resumed: bool,
    ) -> Option<ActionNode> {
        if self.max_flow_restarts == 0 {
            return None;
        }
        let ivr_key = self.reentry_identity();
        let state = Self::load_reentry_state(context);

        if let Some(entry) = state.get(&ivr_key)
            && entry.count > self.max_flow_restarts
        {
            return Some(self.reentry_loop_divert(&ivr_key, entry.count));
        }

        if resumed {
            return None;
        }

        let now = chrono::Utc::now();
        let window = chrono::Duration::seconds(self.reentry_window_secs.max(1) as i64);
        let mut state = state;
        let count = self.bump_reentry_count(context, &mut state, &ivr_key, now, window);
        if count <= self.max_flow_restarts {
            return None;
        }
        Some(self.reentry_loop_divert(&ivr_key, count))
    }

    /// Post-`/step` half of the re-entry loop guard, run once the cycle's
    /// FIRST node is known.
    ///
    /// A RESUMED entry is judged by node identity: serving the same
    /// `step_id` again within the window (no real DTMF in between — input
    /// clears the state) is the stateless-provider "repeat my last node"
    /// loop the guard targets; a DIFFERENT `step_id` means the provider is
    /// advancing through its flow (per-node bridge progression, queue
    /// round-trips) — legitimate progress that resets the counter. A node
    /// without `step_id` cannot prove progress and counts conservatively.
    /// FRESH entries were already counted in [`Self::check_reentry_loop`]
    /// and only record the node id here.
    ///
    /// Returns the fallback [`ActionNode`] when the repeated-node count
    /// exceeds `max_flow_restarts`; the caller must divert instead of
    /// executing `first_node`.
    fn note_reentry_node(
        &mut self,
        context: &ApplicationContext,
        resumed: bool,
        first_node: &ActionNode,
    ) -> Option<ActionNode> {
        if self.max_flow_restarts == 0 {
            return None;
        }
        let node_id = first_node.step_id.clone();
        if !resumed {
            // Fresh cycle: counting already happened pre-`/start`; just keep
            // the node id so a later resumed entry can compare against it.
            if let Some(id) = node_id {
                let ivr_key = self.reentry_identity();
                let mut state = Self::load_reentry_state(context);
                if let Some(entry) = state.get_mut(&ivr_key) {
                    entry.last_node_id = Some(id);
                    self.save_reentry_state(context, &state);
                }
            }
            return None;
        }

        let ivr_key = self.reentry_identity();
        let now = chrono::Utc::now();
        let window = chrono::Duration::seconds(self.reentry_window_secs.max(1) as i64);
        let mut state = Self::load_reentry_state(context);

        let repeated = match state.get(&ivr_key) {
            Some(entry) => match (&entry.last_node_id, &node_id) {
                (Some(prev), Some(cur)) => prev == cur,
                // Provider served no node id — progress cannot be proven,
                // count conservatively (previous resumed behavior).
                (_, None) => true,
                // First identified node — nothing repeated yet.
                (None, Some(_)) => false,
            },
            // No bookkeeping (cleared by real input / first entry): baseline.
            None => false,
        };

        if !repeated {
            // Legitimate progress (or a fresh baseline): reset the counter
            // and anchor it at this node.
            state.insert(
                ivr_key.clone(),
                IvrReentryEntry {
                    count: 1,
                    ts: now.to_rfc3339(),
                    last_node_id: node_id,
                },
            );
            self.save_reentry_state(context, &state);
            return None;
        }

        let count = self.bump_reentry_count(context, &mut state, &ivr_key, now, window);
        if count <= self.max_flow_restarts {
            return None;
        }
        Some(self.reentry_loop_divert(&ivr_key, count))
    }

    /// Record a trace entry + RWI `ivr_step_trace` event for a fallback decision.
    fn record_fallback_trace(&self, reason: &str, target: Option<&str>) {
        let provider_session = self.provider_session_context();
        let session_id = provider_session.session_id;
        let caller = provider_session.caller;
        let callee = provider_session.callee;
        let now = chrono::Utc::now().to_rfc3339();
        let duration_ms =
            super::trace::duration_ms_between(self.current_step_start_time.as_deref(), &now);
        self.record_trace(IvrTraceEntry {
            session_id,
            caller,
            callee,
            step_index: self.step_index,
            trigger: crate::rwi::TriggerInfo::with_detail(
                "ivr_fallback",
                serde_json::json!({
                    "reason": reason,
                    "target": target,
                }),
            ),
            provider_url: None,
            action_type: "ivr_fallback".to_string(),
            action_json: None,
            duration_ms,
            error: Some(reason.to_string()),
            step_id: self.current_step_id.clone(),
            step_name: self.current_step_name.clone(),
            step_start_time: self.current_step_start_time.clone(),
            step_end_time: Some(now),
            extra: self.extra.clone(),
            end_reason: None,
            end_detail: None,
            next_node_id: None,
            next_step_id: None,
            end: None,
        });
    }

    /// Session-level recovery: match `[proxy.ivr_fallback]` → direct IVR, else hangup.
    fn enter_ivr_fallback_node(&mut self, reason: &str) -> ActionNode {
        if self.fallback_already_used() {
            tracing::warn!(
                reason = %reason,
                "StepIvrApp: IVR fallback already used, hanging up"
            );
            self.record_fallback_trace(&format!("{reason}: already_used"), None);
            return Self::hangup_error_node();
        }

        let Some(config) = self.ivr_fallback.as_ref().filter(|c| c.is_configured()) else {
            tracing::warn!(
                reason = %reason,
                "StepIvrApp: no ivr_fallback configured, hanging up"
            );
            self.record_fallback_trace(&format!("{reason}: not_configured"), None);
            return Self::hangup_error_node();
        };

        let provider_session = self.provider_session_context();
        let caller = provider_session.caller;
        let callee = provider_session.callee;
        let headers = self.get_sip_headers();

        let Some(target) =
            fallback::resolve_fallback_target(config.as_ref(), &caller, &callee, headers.as_ref())
        else {
            tracing::warn!(
                reason = %reason,
                "StepIvrApp: ivr_fallback resolved to none, hanging up"
            );
            self.record_fallback_trace(&format!("{reason}: no_match"), None);
            return Self::hangup_error_node();
        };

        self.mark_fallback_used();
        tracing::warn!(
            reason = %reason,
            target = %target,
            "StepIvrApp: entering direct IVR fallback"
        );
        self.record_fallback_trace(reason, Some(&target));
        let mut params = HashMap::new();
        params.insert(IVR_FALLBACK_USED_KEY.into(), "1".into());
        ActionNode::new(EntryAction::Transfer {
            target: format!("ivr:{target}"),
            headers: HashMap::new(),
            params,
            return_app: None,
            return_target: None,
        })
    }

    fn build_fail_provider_context(&self, reason: String) -> ProviderContext {
        let now_rfc3339 = chrono::Utc::now().to_rfc3339();
        let session = self.provider_session_context();
        ProviderContext {
            session_id: session.session_id,
            app_execution_id: session.app_execution_id,
            caller: session.caller,
            callee: session.callee,
            direction: session.direction,
            tenant_id: self.sess.variables.get("tenant_id").cloned(),
            ivr_id: self.sess.variables.get("ivr_id").cloned(),
            variables: self.sess.variables.clone(),
            sip_headers: self.get_sip_headers(),
            event: Some(ProviderEvent::Fail {
                reason,
                failed_step_id: self.current_step_id.clone(),
                failed_step_name: self.current_step_name.clone(),
                failed_action: self
                    .current_node
                    .as_ref()
                    .map(|n| Self::action_type_label(&n.action).to_string()),
            }),
            route_name: self.route_name.clone(),
            custom_data: self.custom_data.clone(),
            step_start_time: self.step_prev_start_time.clone(),
            step_end_time: Some(now_rfc3339),
            step_duration_ms: if self.step_prev_duration_ms > 0 {
                Some(self.step_prev_duration_ms)
            } else {
                None
            },
            step_index: Some(self.step_index),
            transferred_from: self.transferred_from.clone(),
        }
    }

    /// Node execute failed → POST `/fail`; on failure escalate to IVR fallback.
    async fn recover_from_execute_failure(
        &mut self,
        err: anyhow::Error,
    ) -> anyhow::Result<ActionNode> {
        let reason = err.to_string();
        self.report_step_error(
            &crate::call::app::error_catalog::IVR_STEP_EXECUTE_FAILED,
            Some(serde_json::json!({ "error": reason })),
        );
        self.set_runtime_error_shared(&reason);
        self.set_runtime_status_shared("execute_error");

        let ctx = self.build_fail_provider_context(reason.clone());
        match self.provider.fail_action(ctx).await {
            Ok(node) => {
                tracing::info!("StepIvrApp: /fail returned recovery action");
                Ok(node)
            }
            Err(e) => {
                self.report_step_error(
                    &crate::call::app::error_catalog::IVR_STEP_FAIL_FAILED,
                    Some(serde_json::json!({ "error": e.to_string() })),
                );
                Ok(self.enter_ivr_fallback_node(&format!("fail:{e}")))
            }
        }
    }

    async fn request_next(
        &mut self,
        mut event: Option<ProviderEvent>,
    ) -> anyhow::Result<ActionNode> {
        // Buffered DTMF may replace only prompt completion. Typed results from
        // later steps are authoritative and discard stale buffered digits.
        if let Some(digit) = self.pending_dtmf.pop_front() {
            if matches!(&event, Some(ProviderEvent::AudioComplete { .. }) | None) {
                tracing::info!(digit = %digit, "StepIvrApp: delivering buffered DTMF to provider");
                event = Some(ProviderEvent::Dtmf { digit });
            } else if matches!(&event, Some(ProviderEvent::Dtmf { .. })) {
                self.pending_dtmf.push_front(digit);
            } else {
                self.pending_dtmf.clear();
            }
        }

        // Runaway-loop guard: a provider that keeps re-offering the same
        // non-terminal prompt on every audio_complete (with no caller input)
        // would keep the call alive forever. After N consecutive no-input
        // cycles, probe once with DtmfMenuTimeout; if that is still ignored,
        // hang up so the app is always terminated and cleaned up.
        if self.max_repeat_prompts > 0
            && self.probe_pending
            && matches!(&event, Some(ProviderEvent::AudioComplete { .. }))
        {
            tracing::warn!("StepIvrApp: provider ignored DtmfMenuTimeout probe, hanging up");
            self.probe_pending = false;
            self.no_input_prompts = 0;
            return Ok(ActionNode::new(EntryAction::hangup_none()));
        }
        match &event {
            Some(ProviderEvent::AudioComplete { .. }) => {
                self.no_input_prompts += 1;
            }
            _ => {
                self.no_input_prompts = 0;
                self.probe_pending = false;
            }
        }
        if self.max_repeat_prompts > 0 && self.no_input_prompts > self.max_repeat_prompts {
            tracing::warn!(
                cycles = self.no_input_prompts,
                "StepIvrApp: no input for too many prompts, probing provider with DtmfMenuTimeout"
            );
            self.probe_pending = true;
            self.no_input_prompts = 0;
            event = Some(ProviderEvent::DtmfMenuTimeout);
        }

        let now_rfc3339 = chrono::Utc::now().to_rfc3339();
        let prev_step_duration_ms = self.step_prev_duration_ms;
        let session = self.provider_session_context();
        let ctx = ProviderContext {
            session_id: session.session_id,
            app_execution_id: session.app_execution_id,
            caller: session.caller,
            callee: session.callee,
            direction: session.direction,
            tenant_id: self.sess.variables.get("tenant_id").cloned(),
            ivr_id: self.sess.variables.get("ivr_id").cloned(),
            variables: self.sess.variables.clone(),
            sip_headers: self.get_sip_headers(),
            event,
            route_name: self.route_name.clone(),
            custom_data: self.custom_data.clone(),
            step_start_time: Some(
                self.step_prev_start_time
                    .clone()
                    .unwrap_or_else(|| now_rfc3339.clone()),
            ),
            step_end_time: Some(now_rfc3339.clone()),
            step_duration_ms: if prev_step_duration_ms > 0 {
                Some(prev_step_duration_ms)
            } else {
                None
            },
            step_index: Some(self.step_index),
            transferred_from: self.transferred_from.clone(),
        };

        // Finalize the pending WaitFor trace's timing but HOLD it until the
        // successor resolves, so the recorded entry can carry the successor's
        // id as its next pointer (single-notification protocol: each step
        // event answers "what ran, and what runs next").
        let mut completed_pending = self.pending_take().map(|mut pending| {
            let end = std::time::Instant::now();
            let now_str = chrono::Utc::now().to_rfc3339();
            pending.duration_ms = self
                .pending_start_instant
                .map(|s| end.duration_since(s).as_millis() as u64)
                .unwrap_or_else(|| {
                    // Bridge-resume pending traces have no live Instant (the
                    // step started in a previous app instance) — derive the
                    // duration from the stashed RFC3339 start instead.
                    super::trace::duration_ms_between(pending.step_start_time.as_deref(), &now_str)
                });
            pending.step_end_time = Some(now_str);
            pending
        });

        // Arm before the request: the remote provider can plan a jump even
        // if the caller hangs up before this actor receives its response.
        if self.provider.advertises_sip_trunk_jump()
            && let Some(extensions) = &self.session_extensions
        {
            let mut extensions = extensions.write();
            if extensions.get::<crate::rwi::event::IvrJumpResult>().is_none() {
                extensions.insert(crate::rwi::event::IvrJumpResult::default());
            }
        }
        let start = std::time::Instant::now();
        let result = self.provider.next_action(ctx.clone()).await;
        let elapsed_ms = start.elapsed().as_millis() as u64;

        // Save step timing for the next ProviderContext.
        self.step_prev_start_time = Some(now_rfc3339);
        self.step_prev_duration_ms = elapsed_ms;
        self.step_index += 1;

        // Extract transparent passthrough data from provider response.
        if let Ok(ref node) = result {
            if node.step_id.is_some() {
                self.current_step_id = node.step_id.clone();
            }
            if node.step_name.is_some() {
                self.current_step_name = node.step_name.clone();
            }
            if node.extra.is_some() {
                self.extra = node.extra.clone();
            }
        }

        // Mark when this step started executing.
        self.current_step_start_time = Some(chrono::Utc::now().to_rfc3339());
        self.step_start_instant = Some(std::time::Instant::now());

        // Store trigger event info for __exec_node to use when recording trace after node execution
        self.current_trigger = Some(match &ctx.event {
            // A resumed flow's first node must carry the `resume` lifecycle
            // trigger — the flow already emitted session_start at its true
            // first entry. (Kept for the `session_start` wire-mode fallback:
            // `StepProvider` may downgrade the `Resume` event to
            // `session_start` for legacy endpoints.)
            Some(ProviderEvent::SessionStart) if self.resumed_flow => {
                crate::rwi::TriggerInfo::new("resume")
            }
            Some(ProviderEvent::SessionStart) => crate::rwi::TriggerInfo::new("session_start"),
            Some(ProviderEvent::Resume {
                resume_from_step_id,
            }) => crate::rwi::TriggerInfo::with_detail(
                "resume",
                serde_json::json!({ "resume_from_step_id": resume_from_step_id }),
            ),
            Some(ProviderEvent::AudioComplete { .. }) => {
                crate::rwi::TriggerInfo::new("audio_complete")
            }
            Some(ProviderEvent::Dtmf { digit }) => {
                crate::rwi::TriggerInfo::with_detail("dtmf", serde_json::json!({ "digit": digit }))
            }
            Some(ProviderEvent::DtmfTimeout) => crate::rwi::TriggerInfo::new("dtmf_timeout"),
            Some(ProviderEvent::ApiResponse { status, .. }) => {
                crate::rwi::TriggerInfo::with_detail(
                    "api_response",
                    serde_json::json!({ "status": status }),
                )
            }
            Some(ProviderEvent::PhoneCollected { number }) => crate::rwi::TriggerInfo::with_detail(
                "phone_collected",
                serde_json::json!({ "number": number }),
            ),
            Some(ProviderEvent::RecordingComplete { url, duration_secs }) => {
                crate::rwi::TriggerInfo::with_detail(
                    "recording_complete",
                    serde_json::json!({ "url": url, "duration_secs": duration_secs }),
                )
            }
            Some(ProviderEvent::RecordingStarted {
                segment_type,
                segment_id,
            }) => crate::rwi::TriggerInfo::with_detail(
                "recording_started",
                serde_json::json!({
                    "segment_type": segment_type,
                    "segment_id": segment_id,
                }),
            ),
            Some(ProviderEvent::RecordingStopped { reason }) => {
                crate::rwi::TriggerInfo::with_detail(
                    "recording_stopped",
                    serde_json::json!({ "reason": reason }),
                )
            }
            Some(ProviderEvent::InputVoice { text, confidence }) => {
                crate::rwi::TriggerInfo::with_detail(
                    "input_voice",
                    serde_json::json!({ "text": text, "confidence": confidence }),
                )
            }
            Some(ProviderEvent::Error { reason }) => crate::rwi::TriggerInfo::with_detail(
                "error",
                serde_json::json!({ "reason": reason }),
            ),
            Some(ProviderEvent::Fail {
                reason,
                failed_step_id,
                failed_step_name,
                failed_action,
            }) => crate::rwi::TriggerInfo::with_detail(
                "fail",
                serde_json::json!({
                    "reason": reason,
                    "failed_step_id": failed_step_id,
                    "failed_step_name": failed_step_name,
                    "failed_action": failed_action,
                }),
            ),
            Some(ProviderEvent::DtmfMenuInvalid { digit }) => crate::rwi::TriggerInfo::with_detail(
                "dtmf_menu_invalid",
                serde_json::json!({ "digit": digit }),
            ),
            Some(ProviderEvent::DtmfMenuTimeout) => {
                crate::rwi::TriggerInfo::new("dtmf_menu_timeout")
            }
            Some(ProviderEvent::TransferResult { outcome }) => {
                crate::rwi::TriggerInfo::with_detail(
                    "transfer_result",
                    serde_json::json!({ "outcome": outcome }),
                )
            }
            None => crate::rwi::TriggerInfo::new("unknown"),
        });

        // Record the completed predecessor now that the successor is known:
        // carry the successor's id as the predecessor's next pointer, or mark
        // the predecessor as the flow's last observable step when the provider
        // failed and the flow drops into recovery/hangup.
        if let Some(mut pending) = completed_pending.take() {
            match &result {
                Ok(node) => {
                    let next_id = node.step_id.clone().or_else(|| node.step_name.clone());
                    pending.next_node_id = next_id.clone();
                    pending.next_step_id = next_id;
                }
                Err(_) => pending.end = Some(true),
            }
            self.record_trace(pending);
        }

        // Fallback on provider error instead of propagating
        match result {
            Ok(node) => Ok(node),
            Err(e) => {
                self.report_step_error(
                    &crate::call::app::error_catalog::IVR_STEP_NEXT_FAILED,
                    Some(serde_json::json!({ "error": e.to_string(), "step_index": self.step_index })),
                );
                let error_text = e.to_string();
                if self.step_index <= 1 {
                    self.set_runtime_status_shared("startup_error");
                } else {
                    self.set_runtime_status_shared("provider_error");
                }
                self.set_runtime_error_shared(&error_text);
                Ok(self.enter_ivr_fallback_node(&format!("step:{error_text}")))
            }
        }
    }

    async fn execute_node(
        &mut self,
        node: &ActionNode,
        ctrl: &mut CallController,
        ctx: &ApplicationContext,
    ) -> anyhow::Result<ActionResult> {
        // Bridge actions hand the media (and any DTMF) to an external
        // websocket bridge, so this session ends before the caller can press
        // keys. Stash the node identity: common.rs appends it to the bridge
        // URI (`_rst_*` params) and the proxy reports bridge DTMF as
        // `ivr_step_trace` events for THIS node (contract: menu nodes carry
        // `trigger.detail.digit`). The step start time is stashed too —
        // proxy-emitted traces carry `step_end_time` and consumers derive
        // duration as `event timestamp - step_start_time`; without the real
        // start they fall back to the envelope timestamp (stamped after the
        // end) which yields end < start.
        if matches!(node.action, EntryAction::Bridge { .. }) {
            self.sess.variables.insert(
                "_bridge_step_id".into(),
                node.step_id
                    .clone()
                    .or_else(|| self.current_step_id.clone())
                    .unwrap_or_default(),
            );
            self.sess.variables.insert(
                "_bridge_step_name".into(),
                node.step_name
                    .clone()
                    .or_else(|| self.current_step_name.clone())
                    .unwrap_or_default(),
            );
            if let Some(ex) = node
                .extra
                .clone()
                .or_else(|| self.extra.clone())
                .and_then(|e| serde_json::to_string(&e).ok())
            {
                self.sess.variables.insert("_bridge_extra".into(), ex);
            }
            self.sess.variables.insert(
                "_bridge_step_start_time".into(),
                self.current_step_start_time
                    .clone()
                    .unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
            );
            // `+1` mirrors the terminal trace this node produces at hand-off
            // (the terminal arm increments before recording), so the executor
            // trace and every proxy-emitted trace for THIS node share one
            // step_index.
            self.sess.variables.insert(
                "_bridge_step_index".into(),
                (self.step_index + 1).to_string(),
            );
            // Execution identity rides along (`_rst_app_execution_id`) so
            // proxy-emitted traces for THIS node (bridge DTMF, compensating
            // session_end) key to the suspended execution.
            if let Some(id) = self.app_execution_id {
                self.sess
                    .variables
                    .insert("_bridge_app_execution_id".into(), id.to_string());
            }
        }
        let result = common::execute_action(
            &node.action,
            node.wait_for_result,
            node.transfer_timeouts,
            ctrl,
            ctx,
            &mut self.sess,
            self.tts_service.as_ref(),
        )
        .await?;
        if let ActionResult::WaitFor(WaitEvent::AudioComplete { .. }) = &result {
            // Hold the node's delay_after_ms once this prompt finishes, before
            // the flow advances (see on_audio_complete).
            self.pending_audio_delay_ms = node.action.delay_after_ms();
            if node.action.is_dtmf_menu() {
                self.pending_menu = Some(self.build_pending_menu(&node.action));
            } else if node.action.is_interruptible() {
                self.interrupt_on_dtmf = true;
            } else if matches!(node.action, EntryAction::Prompt { .. }) {
                self.ignore_prompt_dtmf = node.ignore_prompt_dtmf;
            }
        }
        if matches!(&result, ActionResult::WaitFor(WaitEvent::NoAudio)) {
            if node.action.is_dtmf_menu() {
                self.pending_menu = Some(self.build_pending_menu(&node.action));
                self.awaiting_dtmf = true;
                if let Some(ref menu) = self.pending_menu {
                    ctrl.set_timeout("ivr_dtmf_timeout", Duration::from_millis(menu.timeout_ms));
                }
                return Ok(ActionResult::WaitFor(WaitEvent::AudioComplete {
                    interrupted: true,
                }));
            }
            let fallback = self
                .request_next(Some(ProviderEvent::Error {
                    reason: "TTS service not available".into(),
                }))
                .await?;
            return Ok(ActionResult::ChainedTo(fallback));
        }
        Ok(result)
    }

    fn build_pending_menu(&self, action: &EntryAction) -> PendingMenu {
        match action {
            EntryAction::DtmfMenu {
                entries,
                timeout_action,
                invalid_action,
                max_retries,
                timeout_ms,
                ..
            } => PendingMenu {
                entries: entries.clone(),
                timeout_action: timeout_action.clone(),
                invalid_action: invalid_action.clone(),
                max_retries: *max_retries,
                retry_count: 0,
                timeout_ms: *timeout_ms,
            },
            _ => {
                warn!(
                    "build_pending_menu called with unexpected action type, returning empty menu"
                );
                PendingMenu {
                    entries: HashMap::new(),
                    timeout_action: None,
                    invalid_action: None,
                    max_retries: 0,
                    retry_count: 0,
                    timeout_ms: 0,
                }
            }
        }
    }

    fn handle_menu_dtmf(&mut self, digit: &str) -> Option<ActionNode> {
        let menu = self.pending_menu.take()?;
        let next_retry = menu.retry_count + 1;
        let entries = menu.entries;
        let timeout_action = menu.timeout_action;
        let invalid_action = menu.invalid_action;
        let max_retries = menu.max_retries;
        let timeout_ms = menu.timeout_ms;

        if let Some(next) = entries.get(digit) {
            return Some(next.clone());
        }

        if let Some(action) = invalid_action {
            if next_retry >= max_retries {
                return Some(*action);
            }
            let next_action = *action;
            self.pending_menu = Some(PendingMenu {
                retry_count: next_retry,
                entries,
                timeout_action,
                invalid_action: None,
                max_retries,
                timeout_ms,
            });
            return Some(next_action);
        }
        self.pending_menu = Some(PendingMenu {
            retry_count: next_retry,
            entries,
            timeout_action,
            invalid_action: None,
            max_retries,
            timeout_ms,
        });
        None
    }

    fn handle_menu_timeout(&mut self) -> Option<ActionNode> {
        let menu = self.pending_menu.take()?;
        let next_retry = menu.retry_count + 1;
        let entries = menu.entries;
        let timeout_action = menu.timeout_action;
        let invalid_action = menu.invalid_action;
        let max_retries = menu.max_retries;
        let timeout_ms = menu.timeout_ms;

        if let Some(ta) = timeout_action {
            return Some(*ta);
        }
        if next_retry >= max_retries {
            return Some(ActionNode::new(EntryAction::hangup_none()));
        }
        self.pending_menu = Some(PendingMenu {
            retry_count: next_retry,
            entries,
            timeout_action: None,
            invalid_action,
            max_retries,
            timeout_ms,
        });
        None
    }
}

#[async_trait]
impl CallApp for StepIvrApp {
    fn app_type(&self) -> CallAppType {
        CallAppType::Ivr
    }

    fn name(&self) -> &str {
        "step_ivr"
    }

    async fn on_enter(
        &mut self,
        ctrl: &mut CallController,
        context: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        self.runtime_vars = Some(context.session_vars.clone());
        // Any new instance owns the lifecycle from here: drop the identity a
        // previous execution stashed for its compensating session_end trace,
        // so a later compensation can never attribute the successor's end to
        // the predecessor.
        context.session_vars.remove(IVR_SUSPENDED_EXECUTION_ID_KEY);
        context.session_extensions.write().remove::<SuspendedJumpTrace>();
        self.session_extensions = Some(context.session_extensions.clone());
        self.app_execution_id = context
            .invocation
            .as_ref()
            .map(|value| value.app_execution_id);
        // Capture the session handle so step-level failures can be routed
        // through the unified `ReportCallError` path (log + RWI + CDR trace).
        self.session_handle = Some(ctrl.session.clone());
        self.set_runtime_status(context, "starting");
        ctrl.answer().await?;

        let invocation =
            context
                .invocation
                .clone()
                .unwrap_or_else(|| crate::call::app::AppInvocationContext {
                    app_execution_id: 0,
                    callee: context.call_info.callee.clone(),
                    sip_headers: context.call_info.sip_headers.clone(),
                    variables: HashMap::new(),
                });

        self.sess
            .variables
            .insert("session_id".into(), context.call_info.session_id.clone());
        self.sess
            .variables
            .insert("caller".into(), context.call_info.caller.clone());
        self.sess
            .variables
            .insert("callee".into(), invocation.callee.clone());
        self.sess
            .variables
            .insert("direction".into(), context.call_info.direction.clone());

        // Clone SIP headers once; store in self.sess for future request_next calls,
        // then move into SessionContext to avoid a second full clone.
        let headers = invocation.sip_headers.clone();

        for (name, value) in &headers {
            let key = format!("sip_{}", name.replace(|c: char| !c.is_alphanumeric(), "_"));
            self.sess.variables.insert(key, value.clone());
        }

        self.sess.sip_headers = headers.clone();

        for variable in context.session_vars.iter() {
            // Internal guard bookkeeping is executor-private and must never
            // reach the provider payload (`ProviderContext.variables`).
            if variable.key() == IVR_REENTRY_STATE_KEY {
                continue;
            }
            self.sess
                .variables
                .insert(variable.key().clone(), variable.value().clone());
        }
        for (name, value) in &invocation.variables {
            self.sess.variables.insert(name.clone(), value.clone());
        }

        // Merge ivr_params (from JumpIvr query string) into session variables
        // so they are available for $var$ substitution and sent to the provider.
        // Reserved lifecycle keys stay out of the variable pool: they are
        // executor bookkeeping, must not reach the provider, and buffered
        // digits must not leak into provider payloads.
        const RESERVED_IVR_PARAM_KEYS: [&str; 3] =
            ["ivr_resumed", "bridge_dtmf_digits", "bridge_step_ctx"];
        if let Some(ref ivp) = self.ivr_params {
            for (k, v) in ivp {
                if RESERVED_IVR_PARAM_KEYS.contains(&k.as_str()) {
                    continue;
                }
                self.sess.variables.insert(k.clone(), v.clone());
            }
            // Also write to shared session_vars so the next chained app can see them.
            if let Some(ref runtime) = self.runtime_vars {
                for (k, v) in ivp {
                    if RESERVED_IVR_PARAM_KEYS.contains(&k.as_str()) {
                        continue;
                    }
                    runtime.insert(k.clone(), v.clone());
                }
            }
        }

        // Route-context starts (JumpIvr via `toivr:`) deliver `transferred_from`
        // as a plain invocation variable rather than ivr_params; surface it on
        // the dedicated ProviderContext field too (the ivr_params path sets it
        // at construction time in the builtin app factory).
        if self.transferred_from.is_none()
            && let Some(tf) = self.sess.variables.get("transferred_from")
        {
            self.transferred_from = Some(tf.clone());
        }

        // Lifecycle resume detection: `ivr_resumed=1` in ivr_params marks
        // this app instance as a CONTINUATION of an already-started logical
        // IVR flow (voip_bridge return, queue return — written by the
        // proxy's return-app start path from the `return_ivr_resume` marker;
        // JumpIvr — the `_ivr_resume` route-point param lands in the merged
        // variables and is consumed here). The trace lifecycle contract is
        // exactly-once per flow: `session_start` only on the true first
        // entry, `session_end` only on the true final exit. A resumed
        // instance's first node therefore carries a `dtmf` trigger (digits
        // buffered while suspended — the consumer contract for menu nodes
        // via voip_bridge) or a `resume` trigger (no digits), never a second
        // `session_start`. The provider protocol mirrors the trace: the
        // resumed instance's first event is `Resume` (with
        // `resume_from_step_id` when a bridge context is available), so a
        // stateless provider can continue the flow instead of re-entering
        // it. `StepProvider` adapts this to the configured wire format and
        // auto-downgrades to `session_start` for endpoints that reject it.
        let jump_resume_marker = self
            .sess
            .variables
            .remove("_ivr_resume")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let resumed = jump_resume_marker
            || self
                .ivr_params
                .as_ref()
                .and_then(|p| p.get("ivr_resumed"))
                .map(|v| v == "1" || v == "true")
                .unwrap_or(false);
        let resume_digits: Vec<String> = self
            .ivr_params
            .as_ref()
            .and_then(|p| p.get("bridge_dtmf_digits"))
            .map(|v| v.as_str())
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        // Buffered bridge digits are real caller input captured while the
        // bridge was up. They prove progress exactly like a live DTMF event
        // (this resume path never goes through `on_dtmf`) — reset the
        // re-entry loop guard before it is evaluated below.
        if !resume_digits.is_empty() {
            self.clear_reentry_state(context);
        }
        // Originating bridge-step context (`bridge_step_ctx` ivr param,
        // written by the proxy's return-app start path when a voip_bridge
        // suspended the flow). Parsed once here — it feeds both the
        // no-digit resume's `Resume` event (`resume_from_step_id`, so a
        // stateless provider can still route to the successor) and the
        // buffered-digits pending-trace rebuild below.
        let bridge_step_ctx: Option<BridgeStepTraceCtx> = self
            .ivr_params
            .as_ref()
            .and_then(|p| p.get("bridge_step_ctx"))
            .and_then(|v| serde_json::from_str::<BridgeStepTraceCtx>(v).ok());
        let resume_from_step_id = bridge_step_ctx.as_ref().and_then(|c| c.step_id.clone());
        let first_event = match resume_digits.first().cloned() {
            Some(digit) => {
                for d in resume_digits.iter().skip(1) {
                    self.pending_dtmf.push_back(d.clone());
                }
                tracing::info!(
                    digit = %digit,
                    buffered = resume_digits.len() - 1,
                    "StepIvrApp: resuming after bridge with buffered DTMF — first provider trigger is dtmf"
                );
                ProviderEvent::Dtmf { digit }
            }
            None => {
                if resumed {
                    tracing::info!(
                        resume_from_step_id = ?resume_from_step_id,
                        "StepIvrApp: resuming suspended flow without buffered digits — first provider event is resume"
                    );
                    ProviderEvent::Resume {
                        resume_from_step_id: resume_from_step_id.clone(),
                    }
                } else {
                    ProviderEvent::SessionStart
                }
            }
        };
        self.resumed_flow = resumed;
        if resumed {
            // A resumed instance is a CONTINUATION, not a fresh flow: mark
            // the runtime status and expose the suspension point so the
            // provider request self-describes the resume even when the
            // wire event is downgraded to `session_start`.
            self.set_runtime_status(context, "resuming");
            // The provider payload reads `sess.variables` (seeded from the
            // shared vars BEFORE this point) — refresh the status there too.
            self.sess
                .variables
                .insert(IVR_STATUS_KEY.to_string(), "resuming".to_string());
            if let Some(step_id) = &resume_from_step_id {
                self.sess
                    .variables
                    .insert("ivr_resume_from_step_id".to_string(), step_id.clone());
                if let Some(runtime) = &self.runtime_vars {
                    runtime
                        .insert("ivr_resume_from_step_id".to_string(), step_id.clone());
                }
            }
        }

        // Resumable bridge return with buffered digits: the proxy suppressed
        // its eager per-digit `ivr_step_trace` for this hand-off. Rebuild the
        // bridge step's pending trace from the stashed context —
        // `request_next` flushes it once the successor node resolves, so it
        // carries `next_node_id` (single-notification protocol). No context /
        // no digits → nothing to re-report (the successor's own trace carries
        // the `resume` trigger).
        if let Some(first_digit) = resume_digits.first().cloned() {
            if let Some(ctx) = bridge_step_ctx.clone() {
                self.pending_trace = Some(IvrTraceEntry {
                    session_id: context.call_info.session_id.clone(),
                    caller: context.call_info.caller.clone(),
                    callee: invocation.callee.clone(),
                    step_index: ctx.step_index.unwrap_or(0),
                    trigger: crate::rwi::TriggerInfo::with_detail(
                        "dtmf",
                        serde_json::json!({ "digit": first_digit, "digits": resume_digits }),
                    ),
                    provider_url: None,
                    action_type: "Bridge".to_string(),
                    action_json: None,
                    error: None,
                    step_id: ctx.step_id,
                    step_name: ctx.step_name,
                    step_start_time: ctx.step_start_time,
                    step_end_time: None,
                    duration_ms: 0,
                    extra: ctx.extra,
                    end_reason: None,
                    end_detail: None,
                    next_node_id: None,
                    next_step_id: None,
                    end: None,
                });
            }
        }

        let sess_ctx = SessionContext {
            session_id: context.call_info.session_id.clone(),
            root_session_id: context
                .rwi_gateway
                .as_ref()
                .and_then(|gw| gw.read().meta_store.get_sync(&context.call_info.session_id))
                .filter(|meta| meta.routing_session_id.as_ref() == Some(&context.call_info.session_id))
                .and_then(|meta| meta.session_id)
                .filter(|root| root != &context.call_info.session_id),
            app_execution_id: invocation.app_execution_id,
            caller: context.call_info.caller.clone(),
            callee: invocation.callee,
            direction: context.call_info.direction.clone(),
            tenant_id: None,
            ivr_id: None,
            variables: self.sess.variables.clone(),
            sip_headers: Some(headers),
            route_name: self.route_name.clone(),
            custom_data: self.custom_data.clone(),
            transferred_from: self.transferred_from.clone(),
        };
        self.provider_session = Some(sess_ctx.clone());
        self.set_runtime_status(context, "provider_start");

        // Re-entry loop guard (pre-`/start` phase): a provider flow whose
        // last node does not terminate the call (queue/transfer back into
        // this IVR, `exit`, …) makes the session restart the flow — each
        // restart POSTs a fresh /start, so a stateless provider repeats its
        // "last node" forever. Fresh re-entries count here and a proven loop
        // blocks BEFORE `/start` and the session-start trace. Resumed entries
        // (bridge/queue returns — the per-node progression of one logical
        // flow) are deferred to `note_reentry_node`, which judges them by the
        // served node id, so normal node-by-node advance is never misjudged.
        if let Some(fallback_node) = self.check_reentry_loop(context, resumed) {
            self.set_runtime_end_reason_shared("ivr_reentry_loop");
            self.current_node = Some(fallback_node);
            return self.__exec_node(ctrl, context).await;
        }

        if let Err(err) = self.provider.on_session_start(&sess_ctx).await {
            self.set_runtime_status(context, "startup_error");
            self.set_runtime_error(context, &err.to_string());
            self.current_node = Some(self.enter_ivr_fallback_node(&format!("start:{err}")));
            return self.__exec_node(ctrl, context).await;
        }

        self.step_prev_start_time = Some(chrono::Utc::now().to_rfc3339());

        // A resumed flow keeps the original collector session row — the row
        // is created once at the true first entry and closed once at the
        // true final exit (exactly-once lifecycle contract).
        if !resumed {
            self.record_session_start(
                &sess_ctx.session_id,
                &sess_ctx.caller,
                &sess_ctx.callee,
                &sess_ctx.direction,
            )
            .await;
        }

        self.set_runtime_status(context, "awaiting_first_step");
        let first_node = match self.request_next(Some(first_event)).await {
            Ok(node) => node,
            Err(err) => {
                self.set_runtime_status(context, "startup_error");
                self.set_runtime_error(context, &err.to_string());
                return Err(err);
            }
        };
        // Re-entry loop guard (post-`/step` phase): a resumed entry whose
        // FIRST node repeats the previous cycle's node within the window —
        // with no real input in between — is the stateless-provider loop;
        // a different node is legitimate progress. A proven loop diverts
        // here instead of executing the node again.
        if let Some(fallback_node) = self.note_reentry_node(context, resumed, &first_node) {
            self.set_runtime_end_reason_shared("ivr_reentry_loop");
            self.current_node = Some(fallback_node);
            return self.__exec_node(ctrl, context).await;
        }
        self.current_node = Some(first_node);
        self.set_runtime_status(context, "active");
        self.__exec_node(ctrl, context).await
    }

    async fn on_dtmf(
        &mut self,
        digit: String,
        ctrl: &mut CallController,
        context: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        // A provider may opt into legacy announcement semantics: finish the
        // prompt but ignore digits handled while that prompt is active.
        if self.ignore_prompt_dtmf {
            tracing::info!("StepIvrApp: ignoring DTMF during non-interruptible prompt");
            return Ok(AppAction::Continue);
        }

        // Real caller input proves the flow is progressing — clear the
        // re-entry loop guard so legitimate user-driven re-entries (queue
        // round-trips, menu navigation) are not misjudged as a restart loop.
        self.clear_reentry_state(context);

        // DTMF received — clear any stale timeout flag so a later hangup is
        // not misclassified as timeout-induced.
        self.timeout_induced = false;

        // A local DtmfMenu owns its own DTMF resolution: the digit must NEVER
        // be forwarded to the provider. Otherwise a single unexpected key
        // (e.g. one pressed while the greeting is still playing, or a key with
        // no matching entry and no invalid_action) would be sent to the
        // provider, which could return a terminal node and silently end the
        // whole IVR flow. Only provider-driven menus (empty entries) delegate
        // every digit.
        if self.pending_menu.is_some() {
            let is_provider_driven = self
                .pending_menu
                .as_ref()
                .map_or(false, |m| m.entries.is_empty());

            if is_provider_driven {
                self.awaiting_dtmf = false;
                ctrl.stop_audio().await.ok();
                self.current_track_id = None;
                self.interrupt_on_dtmf = false;
                self.pending_menu.take();
                if let Some(ref mut t) = self.pending_trace {
                    t.trigger = crate::rwi::TriggerInfo::with_detail(
                        "dtmf",
                        serde_json::json!({ "digit": digit }),
                    );
                }
                self.current_node = Some(
                    self.request_next(Some(ProviderEvent::Dtmf { digit }))
                        .await?,
                );
                return self.__exec_node(ctrl, context).await;
            }

            // Resolve the digit WITHOUT touching playback first, so a
            // non-matching key does not barge-in the greeting.
            if let Some(next) = self.handle_menu_dtmf(&digit) {
                // Matched entry (or configured invalid_action): consume it.
                self.awaiting_dtmf = false;
                ctrl.stop_audio().await.ok();
                self.current_track_id = None;
                self.interrupt_on_dtmf = false;
                self.provider.on_local_dtmf_match(&digit, &next).await;
                // Unified with the provider-driven path: a key press resolving
                // a menu always reports `dtmf` + detail.digit (consumer
                // contract: menu nodeType reads trigger.detail.digit).
                let dtmf_detail = serde_json::json!({ "digit": digit.clone() });
                self.current_trigger =
                    Some(crate::rwi::TriggerInfo::with_detail("dtmf", dtmf_detail));
                if let Some(ref mut t) = self.pending_trace {
                    t.trigger = crate::rwi::TriggerInfo::with_detail(
                        "dtmf",
                        serde_json::json!({ "digit": digit }),
                    );
                }
                self.current_node = Some(next);
                return self.__exec_node(ctrl, context).await;
            }

            // Non-matching key in a local menu with no invalid_action: keep
            // the menu alive and do NOT forward the digit to the provider.
            // If the greeting is still playing (`awaiting_dtmf == false`) we
            // let it finish untouched; otherwise the menu stays in its waiting
            // window and the existing `ivr_dtmf_timeout` timer keeps running,
            // so the caller may press again.
            tracing::info!(
                digit = %digit,
                awaiting_dtmf = self.awaiting_dtmf,
                "StepIvrApp: ignoring non-matching DTMF in local menu"
            );
            // Surface the rejected key: consumers key invalid-input analytics
            // (G-system `dtmferror`) off this event. Menu state is unchanged.
            let provider_session = self.provider_session_context();
            let end = chrono::Utc::now().to_rfc3339();
            self.record_trace(IvrTraceEntry {
                session_id: provider_session.session_id,
                caller: provider_session.caller,
                callee: provider_session.callee,
                step_index: self.step_index,
                trigger: crate::rwi::TriggerInfo::with_detail(
                    "dtmf_menu_invalid",
                    serde_json::json!({ "digit": digit }),
                ),
                provider_url: None,
                action_type: "DtmfMenu".to_string(),
                action_json: None,
                error: None,
                step_id: self.current_step_id.clone(),
                step_name: self.current_step_name.clone(),
                step_start_time: self.current_step_start_time.clone(),
                step_end_time: Some(end.clone()),
                duration_ms: super::trace::duration_ms_between(
                    self.current_step_start_time.as_deref(),
                    &end,
                ),
                extra: self.extra.clone(),
                end_reason: None,
                end_detail: None,
                next_node_id: None,
                next_step_id: None,
                end: None,
            });
            return Ok(AppAction::Continue);
        }

        // Interruptible Prompt barge-in (or a provider-driven menu awaiting
        // input): stop playback and forward the digit to the provider now.
        if self.interrupt_on_dtmf || self.awaiting_dtmf {
            self.awaiting_dtmf = false;
            if self.interrupt_on_dtmf {
                ctrl.stop_audio().await.ok();
                self.current_track_id = None;
                self.interrupt_on_dtmf = false;
            }

            if let Some(ref mut t) = self.pending_trace {
                t.trigger = crate::rwi::TriggerInfo::with_detail(
                    "dtmf",
                    serde_json::json!({ "digit": digit }),
                );
            }
            self.current_node = Some(
                self.request_next(Some(ProviderEvent::Dtmf { digit }))
                    .await?,
            );
            return self.__exec_node(ctrl, context).await;
        }

        // The current step is non-interruptible (e.g. an announcement) or the
        // provider response is still in flight. Do NOT drop the digit — buffer
        // it so it is delivered to the provider on the next step.
        tracing::info!(
            digit = %digit,
            "StepIvrApp: buffering DTMF during non-interruptible step"
        );
        self.pending_dtmf.push_back(digit);
        Ok(AppAction::Continue)
    }

    async fn on_audio_complete(
        &mut self,
        track_id: String,
        ctrl: &mut CallController,
        context: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        let was_menu = self.pending_menu.is_some();
        self.current_track_id = None;
        self.interrupt_on_dtmf = false;
        self.ignore_prompt_dtmf = false;

        // Hold the finished prompt's configured delay_after_ms before asking
        // the provider for the next step (e.g. so a goodbye prompt can sink
        // in before hangup). Reset first so an error path cannot leave it
        // stuck on.
        if self.pending_audio_delay_ms > 0 {
            let delay = common::node_delay(self.pending_audio_delay_ms);
            self.pending_audio_delay_ms = 0;
            tracing::debug!(
                delay_ms = delay.as_millis() as u64,
                "StepIvrApp: holding delay_after_ms"
            );
            tokio::time::sleep(delay).await;
        }

        if was_menu && track_id == "ivr_menu_greeting" {
            if let Some(ref menu) = self.pending_menu {
                self.awaiting_dtmf = true;
                ctrl.set_timeout("ivr_dtmf_timeout", Duration::from_millis(menu.timeout_ms));
                if let Some(digit) = self.pending_dtmf.pop_front() {
                    tracing::info!(
                        digit = %digit,
                        "StepIvrApp: delivering buffered DTMF after menu greeting"
                    );
                    return self.on_dtmf(digit, ctrl, context).await;
                }
                return Ok(AppAction::Continue);
            }
        }

        if let Some(ref node) = self.current_node {
            if let Some(ref next) = node.next {
                self.current_trigger = Some(crate::rwi::TriggerInfo::new("audio_complete"));
                self.current_node = Some(*next.clone());
                return self.__exec_node(ctrl, context).await;
            }
        }

        self.current_node = Some(
            self.request_next(Some(ProviderEvent::AudioComplete { interrupted: false }))
                .await?,
        );
        self.__exec_node(ctrl, context).await
    }

    async fn on_external_event(
        &mut self,
        event: AppEvent,
        ctrl: &mut CallController,
        context: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        match event {
            AppEvent::TransferResult { outcome } => {
                // Pending trace flushes inside `request_next` with the
                // successor attached.
                self.current_node = Some(
                    self.request_next(Some(ProviderEvent::TransferResult { outcome }))
                        .await?,
                );
                return self.__exec_node(ctrl, context).await;
            }
            AppEvent::Custom { name, data: _ } => {
                tracing::debug!(event = %name, "StepIvrApp custom event");
            }
        }
        Ok(AppAction::Continue)
    }

    async fn on_timeout(
        &mut self,
        timeout_id: String,
        ctrl: &mut CallController,
        context: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        if timeout_id != "ivr_dtmf_timeout" {
            return Ok(AppAction::Continue);
        }

        // A stale timer can fire if a menu was exited without cancelling it
        // (e.g. a valid DTMF already moved the flow to the next node before
        // the old timeout elapsed). With no menu pending there is nothing to
        // time out — ignore it instead of forwarding `dtmf_timeout` to the
        // provider, which would derail whatever node is currently running.
        if self.pending_menu.is_none() {
            return Ok(AppAction::Continue);
        }

        self.awaiting_dtmf = false;
        // Mark that this step was exited due to a DTMF timeout. If the
        // resulting provider action is Hangup, `on_exit` will classify the
        // end reason as `Timeout` instead of the generic `Hangup`.
        self.timeout_induced = true;

        if self.pending_menu.is_some() {
            // Provider-driven menus (empty entries) forward timeout to provider
            let is_provider_driven = self
                .pending_menu
                .as_ref()
                .map_or(false, |m| m.entries.is_empty());
            if is_provider_driven {
                self.pending_menu.take();
                // Symmetric with key presses: the menu step's own trace
                // records HOW it ended — overwrite the pending trigger.
                if let Some(ref mut t) = self.pending_trace {
                    t.trigger = crate::rwi::TriggerInfo::new("dtmf_menu_timeout");
                }
                self.current_node = Some(
                    self.request_next(Some(ProviderEvent::DtmfMenuTimeout))
                        .await?,
                );
                self.current_trigger = Some(crate::rwi::TriggerInfo::new("dtmf_menu_timeout"));
                return self.__exec_node(ctrl, context).await;
            }

            if let Some(next) = self.handle_menu_timeout() {
                if let Some(ref mut t) = self.pending_trace {
                    t.trigger = crate::rwi::TriggerInfo::new("dtmf_menu_timeout");
                }
                self.current_trigger = Some(crate::rwi::TriggerInfo::new("dtmf_menu_timeout"));
                self.current_node = Some(next);
                return self.__exec_node(ctrl, context).await;
            }
            // handle_menu_timeout returned None — local menu retry (no
            // timeout_action configured, retries remaining).  The pending_menu
            // was re-created internally.  Re-arm the timeout and stay in the
            // menu instead of forwarding DtmfTimeout to the provider, which
            // would leave the stale pending_menu intercepting future DTMF.
            if let Some(ref menu) = self.pending_menu {
                self.awaiting_dtmf = true;
                ctrl.set_timeout("ivr_dtmf_timeout", Duration::from_millis(menu.timeout_ms));
            }
            return Ok(AppAction::Continue);
        }

        self.current_node = Some(self.request_next(Some(ProviderEvent::DtmfTimeout)).await?);
        self.__exec_node(ctrl, context).await
    }

    async fn on_exit(&mut self, reason: crate::call::app::ExitReason) -> anyhow::Result<()> {
        // Finalize any pending trace (from a WaitFor step) before recording
        // the session end, so the last step's trace is not lost when the call
        // ends while waiting for DTMF, audio playback, or other async input.
        if let Some(mut pending) = self.pending_take() {
            // The pending step ended because the session did — surface WHY on
            // the step's own trigger (symmetric with the dtmf /
            // dtmf_menu_timeout overwrites: a node's trigger records how it
            // finished when the session terminates it). Vocabulary matches
            // the session-level end_reason tags.
            let hangup_trigger = match &reason {
                crate::call::app::ExitReason::RemoteHangup(_) => Some("user_hangup"),
                crate::call::app::ExitReason::Cancelled => Some("cancelled"),
                crate::call::app::ExitReason::Hangup => Some("hangup"),
                _ => None,
            };
            if let Some(t) = hangup_trigger {
                pending.trigger = crate::rwi::TriggerInfo::new(t);
            }
            let end = std::time::Instant::now();
            let duration = self
                .pending_start_instant
                .map(|s| end.duration_since(s).as_millis() as u64)
                .unwrap_or(0);
            self.pending_start_instant = None;
            let step_end = chrono::Utc::now().to_rfc3339();
            // The session terminated while this step was in flight — it is
            // the flow's last observable step.
            pending.end = Some(true);
            self.record_trace(IvrTraceEntry {
                step_end_time: Some(step_end),
                duration_ms: duration,
                ..pending
            });
        }

        let mut end_reason_label =
            Self::end_reason_label(&reason, self.last_transfer_target.as_deref()).to_string();
        // Provider notification: caller hangup IS a session end — the provider
        // receives `/end` with the `user_hangup` tag (protocol vocabulary)
        // exactly like any other termination. Only a system cancellation
        // (shutdown) skips the POST, to avoid hammering providers during a
        // restart storm. Resumable hand-offs still notify — the flow's
        // continuation is the successor session's concern.
        let skip_provider_end =
            matches!(reason, crate::call::app::ExitReason::Cancelled);
        let mut end_reason = match reason {
            crate::call::app::ExitReason::Normal => SessionEndReason {
                reason: SessionEndTag::Normal,
                detail: None,
            },
            crate::call::app::ExitReason::Hangup => SessionEndReason {
                reason: SessionEndTag::Hangup,
                detail: None,
            },
            crate::call::app::ExitReason::RemoteHangup(_) => SessionEndReason {
                reason: SessionEndTag::UserHangup,
                detail: None,
            },
            crate::call::app::ExitReason::Transferred => {
                // Determine transfer target type from the last action.
                let target = self.last_transfer_target.clone().unwrap_or_default();
                SessionEndReason {
                    reason: Self::classify_transfer_target(&target),
                    detail: Some(target),
                }
            }
            crate::call::app::ExitReason::Error(e) => SessionEndReason {
                reason: SessionEndTag::Error,
                detail: Some(e),
            },
            crate::call::app::ExitReason::Cancelled => SessionEndReason {
                reason: SessionEndTag::Hangup,
                detail: None,
            },
            _ => SessionEndReason {
                reason: SessionEndTag::Normal,
                detail: None,
            },
        };

        // If the exit was caused by a DTMF timeout (provider returned Hangup
        // in response to a DtmfTimeout/DtmfMenuTimeout event), refine the end
        // reason from `Hangup` to `Timeout`.
        if self.timeout_induced && matches!(end_reason.reason, SessionEndTag::Hangup) {
            end_reason.reason = SessionEndTag::Timeout;
            end_reason_label = "timeout".to_string();
        }
        let provider_session = self.provider_session_context();
        let session_id = provider_session.session_id;
        let end_sr = end_reason.clone();

        // Always record the session_end trace entry — including on
        // RemoteHangup/Cancelled (caller hung up or system terminated the
        // session) — so the last executed node is captured and surfaced as an
        // `ivr_step_trace` event even when the session ends mid-flow.
        let (last_action_type, last_step_id, last_step_name, last_extra) = match &self.current_node
        {
            Some(node) => (
                Self::action_type_label(&node.action).to_string(),
                node.step_id
                    .clone()
                    .or_else(|| self.current_step_id.clone()),
                node.step_name
                    .clone()
                    .or_else(|| self.current_step_name.clone()),
                node.extra.clone(),
            ),
            None => (
                "session_end".to_string(),
                self.current_step_id.clone(),
                self.current_step_name.clone(),
                None,
            ),
        };
        let caller = provider_session.caller;
        let callee = provider_session.callee;
        // Lifecycle exactly-once: a hand-off the flow will resume from
        // (voip_bridge with return_app, queue with return_app, or a jump to
        // another IVR) does NOT end the logical flow — suppress the
        // `session_end` trace and leave the collector session row active.
        // The proxy compensates with a synthetic session_end if the flow
        // dies while suspended (caller hangup / hand-off failure). Only the
        // trace lifecycle changes here: provider /end hooks and shared
        // ivr_status/ivr_end_reason variables behave exactly as before.
        let resumable_handoff = match &self.current_node {
            Some(node) => {
                Self::is_resumable_handoff(node, self.last_transfer_target.as_deref().unwrap_or(""))
            }
            None => false,
        };
        if !resumable_handoff {
            let end = chrono::Utc::now().to_rfc3339();
            self.record_trace(IvrTraceEntry {
                session_id: session_id.clone(),
                caller,
                callee,
                step_index: self.step_index,
                trigger: crate::rwi::TriggerInfo::new("session_end"),
                provider_url: None,
                action_type: last_action_type,
                action_json: None,
                error: None,
                step_id: last_step_id,
                step_name: last_step_name,
                step_start_time: self.current_step_start_time.clone(),
                step_end_time: Some(end.clone()),
                duration_ms: super::trace::duration_ms_between(
                    self.current_step_start_time.as_deref(),
                    &end,
                ),
                extra: last_extra,
                end_reason: Some(end_sr.reason.clone()),
                end_detail: end_sr.detail.clone(),
                next_node_id: None,
                next_step_id: None,
                end: Some(true),
            });
        } else {
            // Suspended-flow lifecycle: freeze the SUSPENDED execution's
            // identity for the proxy's compensating session_end (real hangup
            // while suspended on this hand-off). Cleared by the next
            // on_enter — never read once a successor owns the flow.
            self.stash_suspended_execution_id();
        }

        let status = serde_json::to_string(&end_sr.reason)
            .unwrap_or_else(|_| "\"unknown\"".to_string())
            .trim_matches('"')
            .to_string();
        if let Some(name) = &self.ivr_name {
            self.sess
                .variables
                .insert(IVR_NAME_KEY.into(), name.clone());
        }
        self.sess
            .variables
            .insert(IVR_STATUS_KEY.into(), end_reason_label.clone());
        self.sess
            .variables
            .insert(IVR_END_REASON_KEY.into(), end_reason_label.clone());
        self.set_runtime_end_reason_shared(&end_reason_label);
        // Clean up local state
        if self.current_track_id.is_some() {
            // Audio track will be cleaned up by media layer
            self.current_track_id = None;
        }
        self.pending_menu = None;

        // Publish the segment snapshot before the provider `/end` request can
        // block. A fast successor may otherwise complete and consume the
        // logical ivr.exec result before this segment becomes available.
        if let Some(ref ext) = self.session_extensions {
            let mut collected: std::collections::HashMap<String, String> = self
                .sess
                .variables
                .iter()
                .filter(|(k, _)| {
                    !["session_id", "caller", "callee", "direction"].contains(&k.as_str())
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if let Some(node) = self
                .current_node
                .as_ref()
                .filter(|node| matches!(node.action, EntryAction::Exit))
            {
                collected.extend(node.result_variables.clone());
            }
            super::exec::write_ivr_exec_result(
                ext,
                self.app_execution_id.unwrap_or(0),
                super::exec::build_ivr_exec_result(
                    super::exec::ivr_exec_status(&end_reason_label),
                    &end_reason_label,
                    self.last_transfer_target.clone(),
                    collected,
                    0,
                ),
            );
        }

        // Cancellation can win before on_enter establishes a provider invocation.
        // An unentered invocation has no provider lifecycle to finalize.
        if !skip_provider_end
            && let Some(provider_session) = self.provider_session.as_ref()
        {
            self.provider
                .on_session_end_context(&end_reason, provider_session)
                .await
                .ok();
        }
        if !resumable_handoff {
            self.record_session_end(&status).await;
        }

        Ok(())
    }

    async fn on_record_complete(
        &mut self,
        info: RecordingInfo,
        ctrl: &mut CallController,
        context: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        // Only advance the provider when we were waiting on a torecord-style
        // capture. Mid-call record_start/stop sets notify_app=false but hangup
        // finalize may still deliver RecordingComplete — ignore those.
        let waiting_for_recording = self
            .pending_trace
            .as_ref()
            .map(|t| t.action_type == "Torecord")
            .unwrap_or(false);
        if !waiting_for_recording {
            return Ok(AppAction::Continue);
        }
        let duration_secs = info.duration.as_secs();
        self.current_node = Some(
            self.request_next(Some(ProviderEvent::RecordingComplete {
                url: info.path,
                duration_secs,
            }))
            .await?,
        );
        self.__exec_node(ctrl, context).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::app::ivr::{ResumeEventMode, RetryConfig, StepProvider};
    use crate::call::app::testing::MockCallStack;
    use crate::call::app::{ApplicationContext, CallInfo};
    use crate::call::domain::CallCommand;
    use crate::config::Config;
    use async_trait::async_trait;
    use chrono::Utc;
    use sea_orm::DatabaseConnection;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    /// A mock provider that returns pre-defined nodes in sequence
    struct MockProvider {
        nodes: Vec<ActionNode>,
        idx: std::sync::Mutex<usize>,
        start_called: std::sync::Mutex<bool>,
        start_context: std::sync::Mutex<Option<SessionContext>>,
        end_called: std::sync::Mutex<bool>,
        events: std::sync::Mutex<Vec<Option<ProviderEvent>>>,
        contexts: std::sync::Mutex<Vec<ProviderContext>>,
    }

    impl MockProvider {
        fn new(nodes: Vec<ActionNode>) -> Self {
            Self {
                nodes,
                idx: std::sync::Mutex::new(0),
                start_called: std::sync::Mutex::new(false),
                start_context: std::sync::Mutex::new(None),
                end_called: std::sync::Mutex::new(false),
                events: std::sync::Mutex::new(Vec::new()),
                contexts: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    struct MockProviderHandle(Arc<MockProvider>);

    #[async_trait]
    impl ActionProvider for MockProvider {
        async fn next_action(&self, ctx: ProviderContext) -> anyhow::Result<ActionNode> {
            self.events.lock().unwrap().push(ctx.event.clone());
            self.contexts.lock().unwrap().push(ctx);
            let mut idx = self.idx.lock().unwrap();
            if *idx < self.nodes.len() {
                let node = self.nodes[*idx].clone();
                *idx += 1;
                Ok(node)
            } else {
                Err(anyhow::anyhow!("no more nodes"))
            }
        }

        async fn on_session_start(&self, ctx: &SessionContext) -> anyhow::Result<()> {
            *self.start_called.lock().unwrap() = true;
            *self.start_context.lock().unwrap() = Some(ctx.clone());
            Ok(())
        }

        async fn on_session_end(
            &self,
            _reason: &SessionEndReason,
            _session_id: &str,
        ) -> anyhow::Result<()> {
            *self.end_called.lock().unwrap() = true;
            Ok(())
        }
    }

    #[async_trait]
    impl ActionProvider for MockProviderHandle {
        async fn next_action(&self, ctx: ProviderContext) -> anyhow::Result<ActionNode> {
            self.0.next_action(ctx).await
        }

        async fn on_session_start(&self, ctx: &SessionContext) -> anyhow::Result<()> {
            self.0.on_session_start(ctx).await
        }

        async fn on_session_end(
            &self,
            reason: &SessionEndReason,
            session_id: &str,
        ) -> anyhow::Result<()> {
            self.0.on_session_end(reason, session_id).await
        }
    }

    fn mock_app(nodes: Vec<ActionNode>) -> StepIvrApp {
        StepIvrApp::with_provider(Box::new(MockProvider::new(nodes)))
    }

    #[test]
    fn completed_step_logs_correlated_progress_without_provider_payload() {
        let (logs, _guard, _interest) = crate::log_capture::LogCapture::start_filtered("info");
        let mut app = mock_app(vec![]);
        app.app_execution_id = Some(3);
        let mut entry = app.trace_entry(
            "ivr-observation-session-full-id",
            "1001",
            "2000",
            crate::rwi::TriggerInfo::with_detail(
                "dtmf",
                serde_json::json!({"number": "private-collected-number"}),
            ),
            "Prompt",
            Some("private-action-payload".into()),
            Some("private-provider-error".into()),
            Some("menu-1".into()),
            Some("Main menu".into()),
        );
        entry.extra = Some(serde_json::json!({"token": "private-extra-payload"}));
        entry.next_node_id = Some("prompt-2".into());
        entry.duration_ms = 25;
        entry.end = Some(true);
        entry.end_reason = Some(SessionEndTag::UserHangup);
        app.record_trace(entry);

        let output = logs.text();
        assert_eq!(output.lines().count(), 1, "{output}");
        for field in [
            "event=\"ivr.step_completed\"",
            "session_id=ivr-observation-session-full-id",
            "app_execution_id=\"3\"",
            "step_id=\"menu-1\"",
            "step_name=\"Main menu\"",
            "trigger=dtmf",
            "action_type=Prompt",
            "step_start_time=\"",
            "step_end_time=\"",
            "duration_ms=25",
            "next_node_id=\"prompt-2\"",
            "end=true",
            "end_reason=\"user_hangup\"",
            "failed=true",
        ] {
            assert!(output.contains(field), "missing {field}: {output}");
        }
        assert!(!output.contains("private-"), "{output}");
    }

    #[test]
    fn completed_steps_submit_sanitized_cdr_trace_for_normal_and_terminal_nodes() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
        let mut app = mock_app(vec![]);
        app.session_handle = Some(
            crate::proxy::proxy_call::sip_session::SipSessionHandle::new_for_test(
                "ivr-cdr-session-full-id", sender,
            ),
        );
        for terminal in [false, true] {
            let mut entry = app.trace_entry(
                "ivr-cdr-session-full-id", "1001", "2000",
                crate::rwi::TriggerInfo::new(if terminal { "session_end" } else { "audio_complete" }),
                "Prompt", Some("private-action-payload".into()), None,
                Some("prompt-1".into()), Some("Greeting".into()),
            );
            entry.end = terminal.then_some(true);
            entry.end_reason = terminal.then_some(SessionEndTag::UserHangup);
            app.record_trace(entry);
            let CallCommand::Trace { event } = receiver.try_recv()
                .expect("completed IVR node must submit its existing CDR trace command") else {
                panic!("expected CDR trace command");
            };
            let trace = serde_json::to_value(event).unwrap();
            assert_eq!(trace["kind"], "ivr");
            assert_eq!(trace["detail"]["event"], "ivr.step_completed");
            assert_eq!(trace["detail"]["session_id"], "ivr-cdr-session-full-id");
            assert_eq!(trace["detail"]["step_id"], "prompt-1");
            assert_eq!(trace["detail"]["end"], terminal);
            assert_eq!(trace["detail"]["end_reason"], if terminal {
                serde_json::json!("user_hangup")
            } else { serde_json::Value::Null });
            assert!(!trace.to_string().contains("private-"));
        }
    }

    fn make_test_context() -> ApplicationContext {
        ApplicationContext::new(
            DatabaseConnection::default(),
            CallInfo {
                session_id: "test-session".into(),
                caller: "1001".into(),
                callee: "2000".into(),
                direction: "inbound".into(),
                started_at: Utc::now(),
                sip_headers: HashMap::new(),
                route_name: None,
            },
            Arc::new(Config::default()),
            reqwest::Client::new(),
        )
    }

    /// Consumer contract for `ivr_step_trace`: `duration_ms` must equal
    /// `step_end_time - step_start_time`. The executor measures with a
    /// monotonic Instant while the stamps are wall clock — both captured at
    /// the same execution points, so ±25ms absorbs scheduling jitter.
    /// Returns the asserted duration for further window assertions.
    fn assert_trace_duration_matches_stamps(payload: &serde_json::Value) -> u64 {
        let start = payload["step_start_time"]
            .as_str()
            .expect("step_start_time must be present");
        let end = payload["step_end_time"]
            .as_str()
            .expect("step_end_time must be present");
        let expected = crate::call::app::ivr::trace::duration_ms_between(Some(start), end);
        let duration = payload["duration_ms"]
            .as_u64()
            .unwrap_or_else(|| panic!("duration_ms must be present, got {payload}"));
        assert!(
            (duration as i64 - expected as i64).abs() <= 25,
            "duration_ms ({duration}ms) must equal step_end_time - step_start_time \
             ({expected}ms, ±25ms scheduling tolerance)"
        );
        duration
    }

    fn parse_stamp(payload: &serde_json::Value, field: &str) -> chrono::DateTime<chrono::Utc> {
        payload[field]
            .as_str()
            .unwrap_or_else(|| panic!("{field} must be present"))
            .parse::<chrono::DateTime<chrono::Utc>>()
            .expect("trace stamps must be RFC3339")
    }

    #[tokio::test]
    async fn ivr_exec_step_provider_uses_invocation_identity_and_variables() {
        let provider = Arc::new(MockProvider::new(vec![ActionNode::new(
            EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            },
        )]));
        let mut context = make_test_context();
        context.invocation = Some(crate::call::app::AppInvocationContext {
            app_execution_id: 2,
            callee: "39230".into(),
            sip_headers: HashMap::from([("X-Business-Type".into(), "34".into())]),
            variables: HashMap::from([
                ("session_id".into(), "business-value".into()),
                ("order_id".into(), "order-001".into()),
            ]),
        });
        let app = StepIvrApp::with_provider(Box::new(MockProviderHandle(provider.clone())))
            .with_name("routed-menu")
            .with_ivr_params(serde_json::json!({
                "workflow_id": "workflow-test",
                "subject_id": "subject-test",
                "operation": "confirm",
                "source": "source-test"
            }));
        let mut stack = MockCallStack::run_with_context(Box::new(app), context);

        stack
            .assert_cmd(2000, "accept", |command| {
                matches!(command, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |command| matches!(command, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let start = provider.start_context.lock().unwrap().clone().unwrap();
        assert_eq!(start.session_id, "test-session");
        assert_eq!(start.app_execution_id, 2);
        assert_eq!(start.callee, "39230");
        assert_eq!(start.sip_headers.as_ref().unwrap()["X-Business-Type"], "34");
        assert_eq!(start.variables["session_id"], "business-value");
        assert_eq!(start.variables["ivr_name"], "routed-menu");
        assert_eq!(start.variables["workflow_id"], "workflow-test");
        assert_eq!(start.variables["subject_id"], "subject-test");
        assert_eq!(start.variables["operation"], "confirm");
        assert_eq!(start.variables["source"], "source-test");
        let contexts = provider.contexts.lock().unwrap();
        assert_eq!(contexts[0].session_id, "test-session");
        assert_eq!(contexts[0].app_execution_id, 2);
        assert_eq!(contexts[0].variables["session_id"], "business-value");
        assert_eq!(contexts[0].variables["ivr_name"], "routed-menu");
        assert_eq!(contexts[0].variables["operation"], "confirm");
    }

    #[tokio::test]
    async fn ivr_exec_returns_exit_result_variables() {
        let mut node = ActionNode::new(EntryAction::Exit);
        node.result_variables = HashMap::from([
            ("decision".into(), "accepted".into()),
            ("payload".into(), "result-value".into()),
            ("result_kind".into(), "post_flow".into()),
        ]);
        let mut context = make_test_context();
        context.invocation = Some(crate::call::app::AppInvocationContext {
            app_execution_id: 2,
            ..Default::default()
        });
        let extensions = context.session_extensions.clone();
        extensions
            .write()
            .insert(crate::proxy::proxy_call::ivr_exec_hook::IvrExecState {
                app_execution_id: Some(2),
                request_id: "request-test".into(),
                held_leg: None,
                initiator_leg: crate::call::domain::LegId::from("callee"),
                webhook_url: None,
                app_name: "ivr".into(),
                metadata: serde_json::Value::Null,
            });
        let app = StepIvrApp::with_provider(Box::new(MockProvider::new(vec![node])));
        let mut stack = MockCallStack::run_with_context(Box::new(app), context);

        stack
            .assert_cmd(2000, "accept", |command| {
                matches!(command, CallCommand::Answer { .. })
            })
            .await;
        stack.join().await.expect("exit flow must complete");

        let guard = extensions.read();
        let result = guard
            .get::<crate::proxy::proxy_call::ivr_exec_hook::IvrExecResult>()
            .expect("IVR result must be available for the completion hook");
        assert_eq!(result.status, "completed");
        assert_eq!(result.reason, "normal");
        assert_eq!(result.collected["decision"], "accepted");
        assert_eq!(result.collected["payload"], "result-value");
        assert_eq!(result.collected["result_kind"], "post_flow");
    }

    struct BlockingProvider {
        entered_next: Arc<Notify>,
        release_next: Arc<Notify>,
        end_called: Arc<AtomicBool>,
    }

    #[async_trait]
    impl ActionProvider for BlockingProvider {
        async fn next_action(&self, _ctx: ProviderContext) -> anyhow::Result<ActionNode> {
            self.entered_next.notify_one();
            self.release_next.notified().await;
            Ok(ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }))
        }

        async fn on_session_end(
            &self,
            _reason: &SessionEndReason,
            _session_id: &str,
        ) -> anyhow::Result<()> {
            self.end_called.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    struct FailingProvider;

    #[async_trait]
    impl ActionProvider for FailingProvider {
        async fn next_action(&self, _ctx: ProviderContext) -> anyhow::Result<ActionNode> {
            Err(anyhow::anyhow!("provider bootstrap failed"))
        }
    }

    #[tokio::test]
    async fn test_transfer() {
        let mut stack = MockCallStack::run(
            Box::new(mock_app(vec![ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            })])),
            "1001",
            "2000",
        );
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    #[tokio::test]
    async fn non_await_transfer_rejects_headers_instead_of_silently_dropping_them() {
        let mut stack = MockCallStack::run(
            Box::new(mock_app(vec![ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::from([("X-Route-Metadata".into(), "workflow=example".into())]),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            })])),
            "1001",
            "2000",
        );
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "reject-transfer-headers", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "sounds/error.wav"
                )
            })
            .await;
        stack.cancel();
        stack.join().await.expect("cancel should stop app");
    }

    #[tokio::test]
    async fn transfer_result_finalizes_pending_trace_with_original_trigger() {
        use crate::call::app::ControllerEvent;
        use crate::call::domain::TransferOutcome;
        use crate::rwi::gateway::RwiGateway;

        let mut transfer: ActionNode = serde_json::from_value(serde_json::json!({
            "type": "transfer", "target": "sip:target@example.test", "wait_for_result": true,
            "headers": {"X-Route-Metadata": "workflow=example"},
            "params": {"from_user": "relay-caller"},
            "transfer_timeouts": {"connect_timeout_ms": 3000, "max_duration_ms": 12000}
        })).unwrap();
        transfer.step_id = Some("transfer-step".into());
        transfer.extra = Some(serde_json::json!({"nodetype": "transfer"}));
        let hangup = ActionNode::new(EntryAction::hangup_none());
        let gateway = RwiGateway::new();
        let mut events = gateway.subscribe_events();
        let mut app = mock_app(vec![transfer, hangup]);
        app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gateway)));

        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "transfer", |c| {
                matches!(c, CallCommand::TransferAwaitResult { target, headers, timeouts, .. }
                    if target == "sip:target@example.test?from_user=relay-caller"
                        && timeouts.connect_timeout_ms.map(|ms| ms.get()) == Some(3000)
                        && timeouts.max_duration_ms.map(|ms| ms.get()) == Some(12000)
                        && headers.get("X-Route-Metadata").map(String::as_str)
                            == Some("workflow=example"))
            })
            .await;
        stack
            .event_sender()
            .send(ControllerEvent::TransferResult(
                TransferOutcome::NotConnected,
            ))
            .unwrap();
        stack
            .assert_cmd(2000, "hangup", |c| matches!(c, CallCommand::Hangup { .. }))
            .await;

        // Single finalized trace: original trigger, end time filled, no
        // wait_finalized duplicate.
        let finalized = events.try_recv().expect("transfer trace must be enqueued");
        assert_eq!(finalized.event.payload["step_id"], "transfer-step");
        assert_eq!(finalized.event.payload["trigger"]["type"], "session_start");
        assert!(finalized.event.payload["step_end_time"].is_string());
        // Subsequent events are legitimate (hangup step trace, session_end) —
        // none may be a wait_finalized duplicate.
        while let Ok(ev) = events.try_recv() {
            assert_ne!(
                ev.event.payload["trigger"]["type"], "wait_finalized",
                "wait completion must not emit a wait_finalized duplicate"
            );
        }
    }

    #[tokio::test]
    async fn test_prompt_then_transfer_via_next() {
        let node = ActionNode::with_next(
            EntryAction::Prompt {
                file: Some("hello.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: false,
                tts_api_url: None,

                delay_before_ms: 0,
                delay_after_ms: 0,
            },
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![node])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path }, ..
                    } if path == "hello.wav"
                )
            })
            .await;

        stack.audio_complete("ivr_prompt");

        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    #[tokio::test]
    async fn test_prompt_then_provider() {
        use crate::rwi::gateway::RwiGateway;

        let mut prompt = ActionNode::new(EntryAction::Prompt {
            file: Some("hello.wav".into()),
            tts_text: None,
            tts_voice: None,
            record_name_list: None,
            interruptible: false,
            tts_api_url: None,

            delay_before_ms: 0,
            delay_after_ms: 0,
        });
        prompt.step_id = Some("prompt-step".into());
        let mut transfer = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });
        transfer.step_id = Some("transfer-step".into());
        let gateway = RwiGateway::new();
        let mut events = gateway.subscribe_events();
        let mut app = mock_app(vec![prompt, transfer]);
        app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gateway)));

        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path }, ..
                    } if path == "hello.wav"
                )
            })
            .await;
        stack.audio_complete("ivr_prompt");

        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let prompt_trace = events.try_recv().expect("prompt trace must be enqueued");
        let transfer_trace = events.try_recv().expect("transfer trace must be enqueued");
        assert_eq!(prompt_trace.event.payload["step_id"], "prompt-step");
        assert_eq!(
            prompt_trace.event.payload["trigger"]["type"],
            "session_start"
        );
        assert_eq!(transfer_trace.event.payload["step_id"], "transfer-step");
    }

    // ── Step duration contract: duration_ms == step_end_time - step_start_time ──
    //
    // 播报+等待输入 nodes (prompt playback, menu key wait) are what consumers
    // build nodeDuration analytics from. The executor measures these waits
    // with a monotonic Instant; the emitted event must carry a duration that
    // reflects the real wait window AND agrees with its own RFC3339 stamps.

    /// A prompt step waiting for playback completion must report the real
    /// wait window — not 0 — and the duration must equal its own stamps.
    #[tokio::test]
    async fn test_prompt_wait_duration_matches_stamps() {
        use crate::rwi::gateway::RwiGateway;

        let mut prompt = ActionNode::new(EntryAction::Prompt {
            file: Some("hello.wav".into()),
            tts_text: None,
            tts_voice: None,
            record_name_list: None,
            interruptible: false,
            tts_api_url: None,

            delay_before_ms: 0,
            delay_after_ms: 0,
        });
        prompt.step_id = Some("prompt-step".into());
        let transfer = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });

        let gateway = RwiGateway::new();
        let mut events = gateway.subscribe_events();
        let mut app = mock_app(vec![prompt, transfer]);
        app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gateway)));

        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "hello.wav"
                )
            })
            .await;

        // Simulated playback + listener dwell: the WaitFor prompt step must
        // measure this window (finalize happens when audio_complete arrives).
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        stack.audio_complete("ivr_prompt");

        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let prompt_trace = events.try_recv().expect("prompt trace must be enqueued");
        let payload = &prompt_trace.event.payload;
        assert_eq!(payload["step_id"], "prompt-step");
        let duration = assert_trace_duration_matches_stamps(payload);
        assert!(
            duration >= 50,
            "prompt wait duration must reflect the real wait window (~80ms), got {duration}ms"
        );
    }

    /// A menu step waiting for a key press (greeting dwell + input window)
    /// must report the accumulated wait — not 0 — matching its own stamps.
    #[tokio::test]
    async fn test_menu_key_wait_duration_matches_stamps() {
        use crate::rwi::gateway::RwiGateway;

        let mut menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 5000,
            max_retries: 3,
            entries: HashMap::new(),
            timeout_action: None,
            invalid_action: None,
            greeting_api_url: None,
        });
        menu.step_id = Some("menu-step".into());
        let transfer = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });

        let gateway = RwiGateway::new();
        let mut events = gateway.subscribe_events();
        let mut app = mock_app(vec![menu, transfer]);
        app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gateway)));

        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "menu.wav"
                )
            })
            .await;

        // Greeting dwell + key-wait window — the menu step must measure it all.
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        stack.dtmf("1");

        // DTMF barge-in stops playback before the next step's transfer.
        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let menu_trace = events.try_recv().expect("menu trace must be enqueued");
        let payload = &menu_trace.event.payload;
        assert_eq!(payload["step_id"], "menu-step");
        assert_eq!(payload["trigger"]["type"], "dtmf");
        assert_eq!(payload["trigger"]["detail"]["digit"], "1");
        let duration = assert_trace_duration_matches_stamps(payload);
        assert!(
            duration >= 50,
            "menu key-wait duration must reflect the real wait window (~80ms), got {duration}ms"
        );
    }

    /// A chained node (`node.next` — skips `request_next`) must re-stamp its
    /// own start; inheriting the previous step's start would inflate its
    /// duration by the whole previous step's window.
    #[tokio::test]
    async fn test_chained_node_gets_fresh_step_start() {
        use crate::rwi::gateway::RwiGateway;

        let mut node_a = ActionNode::with_next(
            EntryAction::Prompt {
                file: Some("hello.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: false,
                tts_api_url: None,

                delay_before_ms: 0,
                delay_after_ms: 0,
            },
            {
                let mut b = ActionNode::new(EntryAction::Prompt {
                    file: Some("world.wav".into()),
                    tts_text: None,
                    tts_voice: None,
                    record_name_list: None,
                    interruptible: false,
                    tts_api_url: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                });
                b.step_id = Some("step-b".into());
                b
            },
        );
        node_a.step_id = Some("step-a".into());
        let transfer = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });

        let gateway = RwiGateway::new();
        let mut events = gateway.subscribe_events();
        let mut app = mock_app(vec![node_a, transfer]);
        app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gateway)));

        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "hello.wav"
                )
            })
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        stack.audio_complete("ivr_prompt");

        // Chained step B executes without a provider round-trip.
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "world.wav"
                )
            })
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        stack.audio_complete("ivr_prompt");

        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let trace_a = events.try_recv().expect("step A trace must be enqueued");
        let trace_b = events
            .try_recv()
            .expect("chained step B trace must be enqueued");
        let _transfer_trace = events.try_recv().expect("transfer trace must be enqueued");

        assert_eq!(trace_a.event.payload["step_id"], "step-a");
        assert_eq!(trace_b.event.payload["step_id"], "step-b");

        let dur_a = assert_trace_duration_matches_stamps(&trace_a.event.payload);
        let dur_b = assert_trace_duration_matches_stamps(&trace_b.event.payload);
        assert!(
            dur_a >= 40,
            "step A duration must reflect its own window (~60ms), got {dur_a}ms"
        );
        assert!(
            dur_b >= 40,
            "chained step B duration must reflect its own window (~60ms), got {dur_b}ms"
        );

        let start_a = parse_stamp(&trace_a.event.payload, "step_start_time");
        let start_b = parse_stamp(&trace_b.event.payload, "step_start_time");
        let gap = (start_b - start_a).num_milliseconds();
        assert!(
            gap >= 40,
            "chained node must re-stamp its own start (gap {gap}ms) — \
             inheriting step A's start inflates step B's duration"
        );
    }

    #[tokio::test]
    async fn test_empty_prompt_completes_without_audio() {
        use crate::rwi::gateway::RwiGateway;

        let prompt: ActionNode = serde_json::from_value(serde_json::json!({
            "type": "prompt",
            "tts_text": "",
            "step_id": "empty-prompt-step",
            "extra": { "nodetype": "dynamic_prompt" }
        }))
        .expect("provider-shaped empty Prompt must deserialize");
        let mut transfer = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });
        transfer.step_id = Some("next-step".into());
        let gateway = RwiGateway::new();
        let mut events = gateway.subscribe_events();
        let mut app = mock_app(vec![prompt, transfer]);
        app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gateway)));

        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let prompt_trace = events
            .try_recv()
            .expect("empty prompt trace must be enqueued");
        let transfer_trace = events.try_recv().expect("next step trace must be enqueued");
        assert_eq!(prompt_trace.event.payload["step_id"], "empty-prompt-step");
        assert_eq!(prompt_trace.event.payload["action_type"], "Prompt");
        assert_eq!(
            prompt_trace.event.payload["extra"]["nodetype"],
            "dynamic_prompt"
        );
        assert_eq!(transfer_trace.event.payload["step_id"], "next-step");
        assert_eq!(
            transfer_trace.event.payload["trigger"]["type"],
            "audio_complete"
        );
    }

    #[tokio::test]
    async fn test_missing_prompt_audio_reports_provider_error() {
        let prompt: ActionNode = serde_json::from_value(serde_json::json!({
            "type": "prompt",
            "step_id": "missing-audio-step"
        }))
        .expect("provider-shaped Prompt without media must deserialize");
        let mut transfer = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });
        transfer.step_id = Some("error-step".into());
        let provider = Arc::new(MockProvider::new(vec![prompt, transfer]));
        let app = StepIvrApp::with_provider(Box::new(MockProviderHandle(provider.clone())));

        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        assert!(provider.events.lock().unwrap().iter().any(|event| {
            matches!(
                event,
                Some(ProviderEvent::Error { reason }) if reason == "TTS service not available"
            )
        }));
    }

    #[tokio::test]
    async fn test_dtmf_menu_with_local_entries() {
        let mut entries = HashMap::new();
        entries.insert(
            "1".into(),
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );
        entries.insert(
            "2".into(),
            ActionNode::new(EntryAction::Queue {
                target: "support".into(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );

        let menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 5000,
            max_retries: 3,
            entries,
            timeout_action: Some(Box::new(ActionNode::new(EntryAction::Repeat))),
            invalid_action: Some(Box::new(ActionNode::new(EntryAction::Repeat))),
            greeting_api_url: None,
        });

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![menu])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path }, ..
                    } if path == "menu.wav"
                )
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");

        // Drain pending cmds before injecting DTMF
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));
        stack.dtmf("1");

        // DTMF triggers StopPlayback first, then Transfer
        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    // ── Provider-driven menu (empty entries): DTMF must be forwarded to provider ──

    struct EventCapturingProvider {
        first_call: std::sync::atomic::AtomicBool,
        captured_events: Arc<std::sync::Mutex<Vec<Option<ProviderEvent>>>>,
    }

    impl EventCapturingProvider {
        fn new() -> Self {
            Self {
                first_call: std::sync::atomic::AtomicBool::new(false),
                captured_events: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait]
    impl ActionProvider for EventCapturingProvider {
        async fn next_action(&self, ctx: ProviderContext) -> anyhow::Result<ActionNode> {
            if !self
                .first_call
                .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                return Ok(ActionNode::new(EntryAction::DtmfMenu {
                    greeting: Some("menu.wav".into()),
                    greeting_text: None,
                    greeting_record_list: None,
                    greeting_voice: None,
                    timeout_ms: 5000,
                    max_retries: 3,
                    entries: HashMap::new(),
                    timeout_action: None,
                    invalid_action: None,
                    greeting_api_url: None,
                }));
            }
            self.captured_events.lock().unwrap().push(ctx.event.clone());
            Ok(ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }))
        }
    }

    #[tokio::test]
    async fn test_provider_driven_menu_dtmf_forwards_digit() {
        let provider = EventCapturingProvider::new();
        let events_handle = provider.captured_events.clone();
        let app = StepIvrApp::with_provider(Box::new(provider)).with_name("provider-driven-ivr");
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "menu.wav"
                )
            })
            .await;

        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));
        stack.dtmf("1");

        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let events: Vec<String> = events_handle
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Some(ProviderEvent::Dtmf { digit }) => Some(format!("dtmf:{digit}")),
                Some(ProviderEvent::SessionStart) => Some("session_start".into()),
                Some(ProviderEvent::AudioComplete { .. }) => Some("audio_complete".into()),
                Some(other) => Some(format!("{:?}", other)),
                None => Some("none".into()),
            })
            .collect();
        assert!(
            events.iter().any(|e| e == "dtmf:1"),
            "provider should have received Dtmf{{digit:\"1\"}}, got: {:?}",
            events
        );
    }

    struct GreetingTextMenuProvider {
        captured_events: Arc<std::sync::Mutex<Vec<Option<ProviderEvent>>>>,
    }

    #[async_trait]
    impl ActionProvider for GreetingTextMenuProvider {
        async fn next_action(&self, ctx: ProviderContext) -> anyhow::Result<ActionNode> {
            self.captured_events.lock().unwrap().push(ctx.event.clone());
            if matches!(&ctx.event, Some(ProviderEvent::Dtmf { .. })) {
                return Ok(ActionNode::new(EntryAction::Transfer {
                    target: "2001".into(),
                    headers: HashMap::new(),
                    params: HashMap::new(),
                    return_app: None,
                    return_target: None,
                }));
            }
            Ok(ActionNode::new(EntryAction::DtmfMenu {
                greeting: Some("menu.wav".into()),
                greeting_text: Some("请按1转坐席".into()),
                greeting_record_list: None,
                greeting_voice: None,
                timeout_ms: 5000,
                max_retries: 3,
                entries: HashMap::new(),
                timeout_action: None,
                invalid_action: None,
                greeting_api_url: None,
            }))
        }
    }

    #[tokio::test]
    async fn test_provider_driven_menu_tts_dtmf_forwards_digit() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = GreetingTextMenuProvider {
            captured_events: captured.clone(),
        };
        let app = StepIvrApp::with_provider(Box::new(provider)).with_name("menu-tts-ivr");
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "menu.wav"
                )
            })
            .await;

        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));
        stack.dtmf("1");

        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let events: Vec<String> = captured
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Some(ProviderEvent::Dtmf { digit }) => Some(format!("dtmf:{digit}")),
                Some(ProviderEvent::SessionStart) => Some("session_start".into()),
                Some(other) => Some(format!("{other:?}")),
                None => Some("none".into()),
            })
            .collect();
        assert!(
            events.iter().any(|e| e == "dtmf:1"),
            "greeting_text DtmfMenu must POST digit to provider, got: {:?}",
            events
        );
    }

    #[tokio::test]
    async fn test_menu_tts_dtmf_during_greeting_forwards_digit() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = GreetingTextMenuProvider {
            captured_events: captured.clone(),
        };
        let app = StepIvrApp::with_provider(Box::new(provider)).with_name("menu-tts-bargein");
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "menu.wav"
                )
            })
            .await;

        // Barge-in while the TTS/file greeting is still playing.
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));
        stack.dtmf("2");

        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let events: Vec<String> = captured
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Some(ProviderEvent::Dtmf { digit }) => Some(format!("dtmf:{digit}")),
                _ => None,
            })
            .collect();
        assert!(
            events.iter().any(|e| e == "dtmf:2"),
            "DTMF during menu_tts greeting must be pushed to provider, got: {:?}",
            events
        );
    }

    struct FlushBufferedDtmfProvider {
        captured_events: Arc<std::sync::Mutex<Vec<Option<ProviderEvent>>>>,
    }

    #[async_trait]
    impl ActionProvider for FlushBufferedDtmfProvider {
        async fn next_action(&self, ctx: ProviderContext) -> anyhow::Result<ActionNode> {
            self.captured_events.lock().unwrap().push(ctx.event.clone());
            if matches!(&ctx.event, Some(ProviderEvent::Dtmf { .. })) {
                return Ok(ActionNode::new(EntryAction::Transfer {
                    target: "2001".into(),
                    headers: HashMap::new(),
                    params: HashMap::new(),
                    return_app: None,
                    return_target: None,
                }));
            }
            let menu = ActionNode::new(EntryAction::DtmfMenu {
                greeting: Some("menu.wav".into()),
                greeting_text: Some("请按1".into()),
                greeting_record_list: None,
                greeting_voice: None,
                timeout_ms: 5000,
                max_retries: 3,
                entries: HashMap::new(),
                timeout_action: None,
                invalid_action: None,
                greeting_api_url: None,
            });
            Ok(ActionNode::with_next(
                EntryAction::Prompt {
                    file: Some("announce.wav".into()),
                    tts_text: None,
                    tts_voice: None,
                    record_name_list: None,
                    interruptible: false,
                    tts_api_url: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                },
                menu,
            ))
        }
    }

    #[tokio::test]
    async fn test_buffered_dtmf_flushed_after_menu_greeting() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = FlushBufferedDtmfProvider {
            captured_events: captured.clone(),
        };
        let app = StepIvrApp::with_provider(Box::new(provider)).with_name("flush-dtmf-ivr");
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "announce.wav"
                )
            })
            .await;

        // Digit during the non-interruptible announcement is buffered.
        stack.dtmf("1");
        stack.audio_complete("ivr_prompt");

        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "menu.wav"
                )
            })
            .await;

        // Greeting complete must flush the buffered digit to the provider.
        stack.audio_complete("ivr_menu_greeting");
        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let events: Vec<String> = captured
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Some(ProviderEvent::Dtmf { digit }) => Some(format!("dtmf:{digit}")),
                Some(ProviderEvent::SessionStart) => Some("session_start".into()),
                Some(other) => Some(format!("{other:?}")),
                None => Some("none".into()),
            })
            .collect();
        assert!(
            events.iter().any(|e| e == "dtmf:1"),
            "buffered DTMF must be delivered after menu greeting, got: {:?}",
            events
        );
    }

    // ── Verify trace trigger for local-menu DTMF ──

    #[tokio::test]
    async fn test_local_menu_dtmf_trace_trigger() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let trace = IvrTraceCollector::new();

        let mut entries = HashMap::new();
        entries.insert(
            "1".into(),
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );

        let menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 5000,
            max_retries: 3,
            entries,
            timeout_action: None,
            invalid_action: None,
            greeting_api_url: None,
        });

        let mut app: StepIvrApp = mock_app(vec![menu]);
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "menu.wav"
                )
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));
        stack.dtmf("1");

        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let sessions = trace.sessions().await;
        let sess = &sessions[0];
        let entries = trace.query_by_session(&sess.session_id).await;
        let menu_entry = entries.iter().find(|e| e.action_type == "DtmfMenu");
        assert!(
            menu_entry.is_some(),
            "expected a DtmfMenu trace entry, all entries: {:?}",
            entries
                .iter()
                .map(|e| (&e.action_type, &e.trigger.r#type))
                .collect::<Vec<_>>()
        );
        let menu_entry = menu_entry.unwrap();
        assert_eq!(
            menu_entry.trigger.r#type, "dtmf",
            "local DtmfMenu step trigger should be 'dtmf' (unified), got: {:?}",
            menu_entry.trigger
        );
        assert_eq!(
            menu_entry
                .trigger
                .detail
                .as_ref()
                .and_then(|d| d.get("digit").and_then(|v| v.as_str())),
            Some("1"),
            "DtmfMenu step trigger should contain digit '1'"
        );
    }

    // ── Verify trace trigger for provider-driven menu DTMF ──

    #[tokio::test]
    async fn test_provider_driven_menu_dtmf_trace_trigger() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let trace = IvrTraceCollector::new();
        let provider = EventCapturingProvider::new();
        let mut app: StepIvrApp =
            StepIvrApp::with_provider(Box::new(provider)).with_name("provider-driven-trace-ivr");
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "menu.wav"
                )
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));
        stack.dtmf("1");

        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let sessions = trace.sessions().await;
        let sess = &sessions[0];
        let entries = trace.query_by_session(&sess.session_id).await;
        let menu_entry = entries.iter().find(|e| e.action_type == "DtmfMenu");
        assert!(
            menu_entry.is_some(),
            "expected a DtmfMenu trace entry, all entries: {:?}",
            entries
                .iter()
                .map(|e| (&e.action_type, &e.trigger.r#type))
                .collect::<Vec<_>>()
        );
        let menu_entry = menu_entry.unwrap();
        assert_eq!(
            menu_entry.trigger.r#type, "dtmf",
            "provider-driven DtmfMenu step trigger should be 'dtmf' (after fix), got: {:?}",
            menu_entry.trigger
        );
        assert_eq!(
            menu_entry
                .trigger
                .detail
                .as_ref()
                .and_then(|d| d.get("digit").and_then(|v| v.as_str())),
            Some("1"),
            "provider-driven DtmfMenu step trigger should contain digit '1'"
        );
        let next_entry = entries
            .iter()
            .find(|e| e.action_type == "Transfer")
            .expect("expected a Transfer trace entry");
        assert_eq!(
            next_entry.trigger.r#type, "dtmf",
            "Transfer step (after provider-driven menu) should have trigger 'dtmf', got: {:?}",
            next_entry.trigger
        );
    }

    // ── A3: local-menu unmatched key surfaces a dtmf_menu_invalid trace ──

    #[tokio::test]
    async fn test_local_menu_unmatched_dtmf_invalid_trace() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let trace = IvrTraceCollector::new();

        let mut entries = HashMap::new();
        entries.insert(
            "1".into(),
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );

        let menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 5000,
            max_retries: 3,
            entries,
            timeout_action: None,
            invalid_action: None,
            greeting_api_url: None,
        });

        let mut app: StepIvrApp = mock_app(vec![menu]);
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(c, CallCommand::Play { source: crate::call::domain::MediaSource::File { path }, .. } if path == "menu.wav")
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));

        // Unmatched key: menu must stay alive (no transfer) and the key must
        // still be reported as invalid input.
        stack.dtmf("9");
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let sessions = trace.sessions().await;
        let sess = &sessions[0];
        let entries = trace.query_by_session(&sess.session_id).await;
        let invalid = entries
            .iter()
            .find(|e| e.trigger.r#type == "dtmf_menu_invalid")
            .expect("unmatched key must produce a dtmf_menu_invalid trace entry");
        assert_eq!(
            invalid
                .trigger
                .detail
                .as_ref()
                .and_then(|d| d.get("digit").and_then(|v| v.as_str())),
            Some("9"),
            "dtmf_menu_invalid trace must carry the rejected digit"
        );
        assert_eq!(invalid.action_type, "DtmfMenu");

        // Contract: the rejected-key event carries the menu step's elapsed
        // time (start → key press), not a hardcoded 0.
        let invalid_duration = crate::call::app::ivr::trace::duration_ms_between(
            invalid.step_start_time.as_deref(),
            invalid
                .step_end_time
                .as_deref()
                .expect("invalid trace must carry step_end_time"),
        );
        assert_eq!(
            invalid.duration_ms, invalid_duration,
            "dtmf_menu_invalid duration_ms must equal step_end_time - step_start_time"
        );
        assert!(
            invalid.duration_ms >= 40,
            "dtmf_menu_invalid duration must reflect the menu's elapsed window (≥50ms sleep), \
             got {}ms",
            invalid.duration_ms
        );

        // The menu is still waiting: a subsequent valid key must resolve.
        stack.dtmf("1");
        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    // ── A2: menu timeout overwrites the pending step trigger ──

    #[tokio::test]
    async fn test_provider_driven_menu_timeout_trace_trigger() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let trace = IvrTraceCollector::new();
        let provider = EventCapturingProvider::new();
        let mut app: StepIvrApp =
            StepIvrApp::with_provider(Box::new(provider)).with_name("timeout-trace-ivr");
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(c, CallCommand::Play { source: crate::call::domain::MediaSource::File { path }, .. } if path == "menu.wav")
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));

        // Fire the armed menu timeout → provider-driven path asks the
        // provider with DtmfMenuTimeout → Transfer.
        stack.timeout("ivr_dtmf_timeout");
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let sessions = trace.sessions().await;
        let sess = &sessions[0];
        let entries = trace.query_by_session(&sess.session_id).await;
        let menu_entry = entries
            .iter()
            .find(|e| e.action_type == "DtmfMenu")
            .expect("expected a DtmfMenu trace entry");
        assert_eq!(
            menu_entry.trigger.r#type, "dtmf_menu_timeout",
            "menu step ended by timeout must carry trigger 'dtmf_menu_timeout' (symmetric with key presses), got: {:?}",
            menu_entry.trigger
        );
    }

    // ── B: InputPhone completion finalizes the wait with its original trigger ──

    #[tokio::test]
    async fn test_input_phone_completion_keeps_original_trigger() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let trace = IvrTraceCollector::new();
        let app = mock_app(vec![
            ActionNode::new(EntryAction::InputPhone {
                prompt: None,
                prompt_text: None,
                prompt_voice: None,
                min_digits: 1,
                max_digits: 1,
                timeout_ms: 5000,
                inter_digit_timeout_ms: 3000,
                terminator: "#".into(),
            }),
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        ]);
        let mut app = app;
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));

        stack.dtmf("1");
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let sessions = trace.sessions().await;
        let sess = &sessions[0];
        let entries = trace.query_by_session(&sess.session_id).await;
        let finalized = entries
            .iter()
            .find(|e| e.trigger.r#type == "phone_collected")
            .expect("InputPhone completion must emit a phone_collected entry");
        assert_eq!(
            finalized.action_type, "InputPhone",
            "the finalized entry must describe the step that finished"
        );
        assert!(
            finalized.step_end_time.is_some(),
            "the finalized entry must carry step_end_time (completion marker)"
        );
        assert!(
            !entries.iter().any(|e| e.trigger.r#type == "session_end"
                && e.step_id.is_some()
                && e.end_reason.is_none()),
            "mid-flow wait completion must NOT be reported as session_end (reserved for on_exit with end_reason)"
        );
    }

    // ── Barge-in trace: DTMF during menu greeting ──

    #[tokio::test]
    async fn test_menu_tts_dtmf_during_greeting_trace() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let trace = IvrTraceCollector::new();
        let provider = EventCapturingProvider::new();
        let events_handle = provider.captured_events.clone();
        let mut app: StepIvrApp =
            StepIvrApp::with_provider(Box::new(provider)).with_name("bargein-trace-ivr");
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(c, CallCommand::Play { source: crate::call::domain::MediaSource::File { path }, .. } if path == "menu.wav")
            })
            .await;
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));

        // Barge-in while the greeting is still playing.
        stack.dtmf("2");
        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        // No spurious AudioComplete may follow the DTMF (a stop must not be
        // reported as a natural playback completion).
        let events: Vec<String> = events_handle
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Some(ProviderEvent::Dtmf { digit }) => Some(format!("dtmf:{digit}")),
                Some(ProviderEvent::AudioComplete { .. }) => Some("audio_complete".into()),
                _ => None,
            })
            .collect();
        let dtmf_pos = events
            .iter()
            .position(|e| e == "dtmf:2")
            .expect("DTMF must be forwarded");
        assert!(
            !events[dtmf_pos + 1..].iter().any(|e| e == "audio_complete"),
            "no AudioComplete may be forwarded to the provider after barge-in DTMF, got: {:?}",
            events
        );

        let sessions = trace.sessions().await;
        let sess = &sessions[0];
        let entries = trace.query_by_session(&sess.session_id).await;
        let menu_entry = entries
            .iter()
            .find(|e| e.action_type == "DtmfMenu")
            .expect("expected a DtmfMenu trace entry");
        assert_eq!(
            menu_entry.trigger.r#type, "dtmf",
            "barge-in DtmfMenu step trigger should be 'dtmf', got: {:?}",
            menu_entry.trigger
        );
        assert_eq!(
            menu_entry
                .trigger
                .detail
                .as_ref()
                .and_then(|d| d.get("digit").and_then(|v| v.as_str())),
            Some("2")
        );
    }

    // ── menu_tts_api: greeting fetched via API (greeting_api_url) ──

    #[tokio::test]
    async fn test_menu_tts_api_greeting_fetch_and_trace() {
        use crate::call::app::ivr::trace::IvrTraceCollector;
        use axum::{Router, routing::get};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let trace = IvrTraceCollector::new();
        let fetches = Arc::new(AtomicUsize::new(0));
        let fetches_for_handler = fetches.clone();
        let tts_app = Router::new().route(
            "/tts",
            get(move || {
                let fetches = fetches_for_handler.clone();
                async move {
                    fetches.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({"tts_text": "请按1"}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        crate::utils::spawn(async move {
            axum::serve(listener, tts_app).await.ok();
        });
        let greeting_api = format!("http://{}:{}/tts", addr.ip(), addr.port());

        let provider = EventCapturingProvider::new();
        let mut app: StepIvrApp =
            StepIvrApp::with_provider(Box::new(provider)).with_name("menu-tts-api-ivr");
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(c, CallCommand::Play { source: crate::call::domain::MediaSource::File { path }, .. } if path == "menu.wav")
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));
        stack.dtmf("1");

        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
        // Sanity for the harness: the EventCapturingProvider menu above does
        // not use greeting_api_url. This test's real assertion target is the
        // greeting-fetched menu below.
        drop(stack);

        // Now the actual greeting_api_url menu: the API text is fetched, and
        // with no TTS engine configured the menu degrades to a silent wait
        // (NoAudio path) but keys/timeouts/traces must behave identically.
        let trace2 = IvrTraceCollector::new();
        let menu_node = ActionNode::new(EntryAction::DtmfMenu {
            greeting: None,
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 5000,
            max_retries: 3,
            entries: HashMap::new(),
            timeout_action: None,
            invalid_action: None,
            greeting_api_url: Some(greeting_api),
        });
        let mut app2 = mock_app(vec![
            menu_node,
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        ]);
        app2.trace = Some(trace2.clone());
        let mut stack2 = MockCallStack::run(Box::new(app2), "1001", "2000");

        stack2
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        // The fetched text is synthesized via TTS when a TTS backend is
        // available (greeting plays), otherwise the menu degrades to a
        // silent wait (NoAudio path). Both paths must wait for keys.
        if let Some(CallCommand::Play { .. }) = stack2.next_cmd(500).await {
            stack2.audio_complete("ivr_menu_greeting");
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
        let _ = stack2.drain_cmds();
        stack2.dtmf("1");
        stack2
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack2
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        assert!(
            fetches.load(Ordering::SeqCst) >= 1,
            "greeting_api_url must be fetched when the menu executes"
        );

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let sessions = trace2.sessions().await;
        let sess = &sessions[0];
        let entries = trace2.query_by_session(&sess.session_id).await;
        let menu_entry = entries
            .iter()
            .find(|e| e.action_type == "DtmfMenu")
            .expect("expected a DtmfMenu trace entry");
        assert_eq!(
            menu_entry.trigger.r#type, "dtmf",
            "menu_tts_api menu step trigger should be 'dtmf', got: {:?}",
            menu_entry.trigger
        );
        assert_eq!(
            menu_entry
                .trigger
                .detail
                .as_ref()
                .and_then(|d| d.get("digit").and_then(|v| v.as_str())),
            Some("1")
        );
    }

    // ── Bridge return: buffered DTMF must reach the provider as `dtmf` ──
    //
    // Regression guard: `SipSession::handle_start_return_app` restarts this
    // app with `ivr_params.bridge_dtmf_digits` after a voip_bridge ends, and
    // those digits used to be merged into session variables WITHOUT ever
    // being forwarded — the provider only ever saw session_start/session_end.

    fn bridge_return_app(handle: &MockProviderHandle, digits: &str) -> StepIvrApp {
        StepIvrApp::with_provider(Box::new(MockProviderHandle(handle.0.clone())))
            .with_name("bridge-return-ivr")
            .with_ivr_params(serde_json::json!({
                "bridge_dtmf_digits": digits,
                "return_menu": "lf-step-ivr",
                // Lifecycle marker written by SipSession::resolve_return_app
                // from the executor's `return_ivr_resume=1` bridge param.
                "ivr_resumed": "1",
            }))
    }

    fn first_events(provider: &MockProvider, n: usize) -> Vec<String> {
        provider
            .events
            .lock()
            .unwrap()
            .iter()
            .take(n)
            .map(|e| match e {
                Some(ProviderEvent::Dtmf { digit }) => format!("dtmf:{digit}"),
                Some(ProviderEvent::SessionStart) => "session_start".into(),
                Some(ProviderEvent::Resume { .. }) => "resume".into(),
                Some(ProviderEvent::AudioComplete { .. }) => "audio_complete".into(),
                Some(other) => format!("{other:?}"),
                None => "none".into(),
            })
            .collect()
    }

    #[tokio::test]
    async fn test_bridge_return_replays_first_digit_as_dtmf_trigger() {
        let provider = MockProvider::new(vec![ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        })]);
        let handle = MockProviderHandle(Arc::new(provider));

        let mut app = bridge_return_app(&handle, "1");
        let trace = crate::call::app::ivr::trace::IvrTraceCollector::new();
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(
                2000,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let events = first_events(&handle.0, 2);
        assert_eq!(
            events.first().map(String::as_str),
            Some("dtmf:1"),
            "resumed app must deliver the buffered digit as the FIRST trigger, not session_start. events: {events:?}"
        );
        assert!(
            !events.contains(&"session_start".to_string()),
            "a bridge resume must not re-send session_start. events: {events:?}"
        );

        // Consumer contract (ivr_step_trace): the executed step carries
        // trigger.type == "dtmf" with detail.digit. (A resumed flow creates
        // no new collector session row — query by the fixed session id.)
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let entries = trace.query_by_session("test-session").await;
        let traced = entries
            .iter()
            .find(|e| e.trigger.r#type == "dtmf")
            .expect("expected a trace entry triggered by dtmf");
        assert_eq!(
            traced
                .trigger
                .detail
                .as_ref()
                .and_then(|d| d.get("digit").and_then(|v| v.as_str())),
            Some("1")
        );
    }

    /// Bridge return WITHOUT buffered digits (prompt finished / remote close /
    /// timeout): the resumed instance's first provider event must be `resume`
    /// — carrying `resume_from_step_id` from the proxy-attached bridge context
    /// — never a second `session_start`, which is what made providers
    /// re-enter the flow (the "caller hears the menu again" regression).
    #[tokio::test]
    async fn test_bridge_return_no_digits_sends_resume_event_with_step_id() {
        let provider = Arc::new(MockProvider::new(vec![ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        })]));

        let mut app = StepIvrApp::with_provider(Box::new(MockProviderHandle(provider.clone())))
            .with_name("bridge-return-ivr")
            .with_ivr_params(serde_json::json!({
                "ivr_resumed": "1",
                // Serialized bridge snapshot, as the proxy's return-app start
                // injects it on every bridge return (digit-carrying or not).
                "bridge_step_ctx": serde_json::json!({
                    "step_id": "1000141102024500020003",
                    "step_name": "菜单",
                    "extra": { "nodetype": "menu_tts" },
                    "step_start_time": "2026-01-01T00:00:00+00:00",
                    "step_index": 2
                }).to_string()
            }));
        let trace = crate::call::app::ivr::trace::IvrTraceCollector::new();
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(
                2000,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let events = first_events(&provider, 2);
        assert_eq!(
            events.first().map(String::as_str),
            Some("resume"),
            "a no-digit bridge resume must open with the resume event, got: {events:?}"
        );
        assert!(
            !events.contains(&"session_start".to_string()),
            "a resumed instance must never re-send session_start. events: {events:?}"
        );

        // The provider request must self-describe the resume even for a
        // stateless consumer: suspension point as a variable, status
        // `resuming` (not `starting`), and the step id on the wire event.
        let contexts = provider.contexts.lock().unwrap();
        let first_ctx = contexts.first().expect("provider must have been called");
        assert_eq!(
            first_ctx
                .variables
                .get("ivr_resume_from_step_id")
                .map(String::as_str),
            Some("1000141102024500020003"),
            "the bridge suspension point must be exposed as a variable"
        );
        assert_eq!(
            first_ctx.variables.get("ivr_status").map(String::as_str),
            Some("resuming"),
            "a resumed instance must not advertise itself as starting"
        );
        let wire_step_id = match &first_ctx.event {
            Some(ProviderEvent::Resume {
                resume_from_step_id,
            }) => resume_from_step_id.clone(),
            other => panic!("unexpected first provider event: {other:?}"),
        };
        assert_eq!(
            wire_step_id.as_deref(),
            Some("1000141102024500020003"),
            "the resume event must carry the bridge suspension point"
        );

        // Trace contract unchanged: the executed node's trigger is `resume`.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let entries = trace.query_by_session("test-session").await;
        let traced = entries
            .iter()
            .find(|e| e.trigger.r#type == "resume")
            .expect("expected a trace entry triggered by resume");
        assert_eq!(
            traced
                .trigger
                .detail
                .as_ref()
                .and_then(|d| d.get("resume_from_step_id").and_then(|v| v.as_str())),
            Some("1000141102024500020003")
        );
    }

    /// Resumable bridge return with stashed node context (`bridge_step_ctx`):
    /// the proxy suppressed the eager per-digit trace for this hand-off, so
    /// the resumed executor must report the bridge step itself — once the
    /// successor node resolves — carrying the digit trigger AND the
    /// successor's id as `next_node_id`/`next_step_id`.
    #[tokio::test]
    async fn test_bridge_return_reports_step_with_next_node_id() {
        let mut successor = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });
        successor.step_id = Some("1000141102024500020012".into());
        let provider = MockProvider::new(vec![successor]);
        let handle = MockProviderHandle(Arc::new(provider));

        let mut app = StepIvrApp::with_provider(Box::new(MockProviderHandle(handle.0.clone())))
            .with_name("bridge-resume-ctx-ivr")
            .with_ivr_params(serde_json::json!({
                "bridge_dtmf_digits": "8",
                "ivr_resumed": "1",
                // Serialized form, as the proxy's return-app start injects it
                // (`with_ivr_params` keeps string values only).
                "bridge_step_ctx": serde_json::json!({
                    "step_id": "1000141102024500020003",
                    "step_name": "菜单",
                    "extra": { "nodetype": "menu_tts" },
                    "step_start_time": "2026-01-01T00:00:00+00:00",
                    "step_index": 2
                }).to_string()
            }));
        let trace = crate::call::app::ivr::trace::IvrTraceCollector::new();
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(
                2000,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let entries = trace.query_by_session("test-session").await;
        let bridge_entry = entries
            .iter()
            .find(|e| e.action_type == "Bridge")
            .expect("the suppressed bridge step must be reported by the resumed executor");
        assert_eq!(bridge_entry.step_id.as_deref(), Some("1000141102024500020003"));
        assert_eq!(bridge_entry.step_index, 2);
        assert_eq!(bridge_entry.trigger.r#type, "dtmf");
        assert_eq!(
            bridge_entry
                .trigger
                .detail
                .as_ref()
                .and_then(|d| d.get("digit").and_then(|v| v.as_str())),
            Some("8")
        );
        assert_eq!(
            bridge_entry.next_node_id.as_deref(),
            Some("1000141102024500020012"),
            "bridge step trace must carry the successor's step_id as next_node_id"
        );
        assert_eq!(
            bridge_entry.next_step_id.as_deref(),
            Some("1000141102024500020012")
        );
        assert_eq!(
            bridge_entry.step_start_time.as_deref(),
            Some("2026-01-01T00:00:00+00:00"),
            "start time must come from the stashed bridge context"
        );
        assert!(bridge_entry.step_end_time.is_some());
        assert!(
            bridge_entry.duration_ms > 0,
            "duration must derive from the stashed RFC3339 start (no live Instant on resume)"
        );

        // The successor's own entry keeps its own trigger + id, without a
        // next pointer (terminal transfer).
        let successor_entry = entries
            .iter()
            .find(|e| e.step_id.as_deref() == Some("1000141102024500020012"))
            .expect("the successor node must be traced");
        assert_eq!(successor_entry.trigger.r#type, "dtmf");
        assert!(successor_entry.next_node_id.is_none());
    }

    #[tokio::test]
    async fn test_bridge_return_extra_digits_flow_via_pending_buffer() {
        // "1,2": digit 1 is the resume trigger; digit 2 must be delivered on
        // the NEXT provider request (after the first node completes).
        let provider = MockProvider::new(vec![
            ActionNode::new(EntryAction::Prompt {
                file: Some("bridge_resume_prompt.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: false,
                tts_api_url: None,
                delay_before_ms: 0,
                delay_after_ms: 0,
            }),
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        ]);
        let handle = MockProviderHandle(Arc::new(provider));

        let app = bridge_return_app(&handle, "1,2");
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| matches!(c, CallCommand::Play { .. }))
            .await;
        stack.audio_complete("bridge_resume_prompt");
        stack
            .assert_cmd(
                2000,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let events = first_events(&handle.0, 3);
        assert_eq!(
            events,
            vec!["dtmf:1".to_string(), "dtmf:2".to_string()],
            "buffered digits must replay in press order across steps. events: {events:?}"
        );
    }

    #[tokio::test]
    async fn test_bridge_return_without_digits_uses_resume_trigger() {
        // No digits buffered while suspended: the provider protocol receives
        // the explicit `Resume` event (mirroring the lifecycle trace), and
        // the first node's trace trigger is `resume` — the flow already
        // emitted its session_start at the true first entry (exactly-once
        // contract). The legacy `session_start` wire shape is covered by the
        // StepProvider downgrade test (`resume_event_mode=session_start`).
        let provider = MockProvider::new(vec![ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        })]);
        let handle = MockProviderHandle(Arc::new(provider));

        let mut app = bridge_return_app(&handle, "");
        let trace = crate::call::app::ivr::trace::IvrTraceCollector::new();
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(
                2000,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let events = first_events(&handle.0, 1);
        assert_eq!(
            events.first().map(String::as_str),
            Some("resume"),
            "a no-digit resume must open with the explicit Resume event. events: {events:?}"
        );

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let entries = trace.query_by_session("test-session").await;
        assert!(
            entries.iter().any(|e| e.trigger.r#type == "resume"),
            "resumed first node must carry the `resume` lifecycle trigger, got: {:?}",
            entries
                .iter()
                .map(|e| e.trigger.r#type.clone())
                .collect::<Vec<_>>()
        );
        assert!(
            !entries.iter().any(|e| e.trigger.r#type == "session_start"),
            "a resumed flow must never re-emit session_start"
        );
    }

    // ── Timeout replay loop: each replay produces its own DtmfMenu trace ──

    struct MenuReplayProvider {
        timeout_count: std::sync::atomic::AtomicUsize,
        captured_events: Arc<std::sync::Mutex<Vec<Option<ProviderEvent>>>>,
    }

    #[async_trait]
    impl ActionProvider for MenuReplayProvider {
        async fn next_action(&self, ctx: ProviderContext) -> anyhow::Result<ActionNode> {
            self.captured_events.lock().unwrap().push(ctx.event.clone());
            match ctx.event {
                // Initial step and first timeout replay the menu (like
                // ThirdPartyTreeProvider); then give up with a transfer.
                Some(ProviderEvent::SessionStart) | Some(ProviderEvent::DtmfMenuTimeout)
                    if self
                        .timeout_count
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        <= 1 =>
                {
                    Ok(ActionNode::new(EntryAction::DtmfMenu {
                        greeting: Some("menu.wav".into()),
                        greeting_text: None,
                        greeting_record_list: None,
                        greeting_voice: None,
                        timeout_ms: 5000,
                        max_retries: 3,
                        entries: HashMap::new(),
                        timeout_action: None,
                        invalid_action: None,
                        greeting_api_url: None,
                    }))
                }
                _ => Ok(ActionNode::new(EntryAction::Transfer {
                    target: "2001".into(),
                    headers: HashMap::new(),
                    params: HashMap::new(),
                    return_app: None,
                    return_target: None,
                })),
            }
        }
    }

    #[tokio::test]
    async fn test_menu_tts_timeout_replay_produces_trace_per_cycle() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let trace = IvrTraceCollector::new();
        let provider = MenuReplayProvider {
            timeout_count: std::sync::atomic::AtomicUsize::new(0),
            captured_events: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let mut app: StepIvrApp =
            StepIvrApp::with_provider(Box::new(provider)).with_name("replay-trace-ivr");
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(c, CallCommand::Play { source: crate::call::domain::MediaSource::File { path }, .. } if path == "menu.wav")
            })
            .await;

        // Cycle 1: greeting completes → timeout → provider replays menu.
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));
        stack.timeout("ivr_dtmf_timeout");
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(c, CallCommand::Play { source: crate::call::domain::MediaSource::File { path }, .. } if path == "menu.wav")
            })
            .await;

        // Cycle 2: second timeout → provider gives up with Transfer.
        stack.timeout("ivr_dtmf_timeout");
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));
        stack.timeout("ivr_dtmf_timeout");
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let sessions = trace.sessions().await;
        let sess = &sessions[0];
        let entries = trace.query_by_session(&sess.session_id).await;
        let menu_entries: Vec<_> = entries
            .iter()
            .filter(|e| e.action_type == "DtmfMenu")
            .collect();
        assert!(
            menu_entries.len() >= 2,
            "each menu cycle (initial + replay) must produce its own DtmfMenu trace, got: {:?}",
            entries
                .iter()
                .map(|e| (&e.action_type, &e.trigger.r#type))
                .collect::<Vec<_>>()
        );
        // The replayed menu step ended by the second timeout.
        assert!(
            menu_entries
                .iter()
                .any(|e| e.trigger.r#type == "dtmf_menu_timeout"),
            "timeout-ended menu steps must carry trigger 'dtmf_menu_timeout'"
        );
    }

    #[tokio::test]
    async fn test_hangup_no_prompt() {
        let mut stack = MockCallStack::run(
            Box::new(mock_app(vec![ActionNode::new(EntryAction::hangup_none())])),
            "1001",
            "2000",
        );
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    #[tokio::test]
    async fn test_jump_ivr() {
        let mut stack = MockCallStack::run(
            Box::new(mock_app(vec![ActionNode::new(EntryAction::JumpIvr {
                route_point: "39290".into(),
                params: HashMap::from([("businessType".into(), "7".into())]),
            })])),
            "1001",
            "2000",
        );
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "transfer", |c| {
                matches!(c, CallCommand::Transfer { target, .. }
                    if target == "toivr:39290?businessType=7&_ivr_resume=1")
            })
            .await;
    }

    #[tokio::test]
    async fn test_bridge() {
        let mut stack = MockCallStack::run(
            Box::new(mock_app(vec![ActionNode::new(EntryAction::Bridge {
                create_room_uri: "https://voip.example.com/rooms".into(),
                headers: HashMap::from([("Authorization".into(), "Bearer token".into())]),
                timeout_ms: Some(30000),
                return_app: None,
                return_target: None,
                success: None,
                failure: None,
            })])),
            "1001",
            "2000",
        );
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "transfer", |c| {
                matches!(c, CallCommand::Transfer { target, .. }
                    if target.starts_with("bridge:https://voip.example.com/rooms?")
                        && {
                            let params: HashMap<&str, &str> = target
                                .split('?')
                                .nth(1)
                                .unwrap_or_default()
                                .split('&')
                                .filter_map(|p| p.split_once('='))
                                .collect();
                            let start_ok = chrono::DateTime::parse_from_rfc3339(
                                &urlencoding::decode(
                                    params.get("_rst_step_start_time").copied().unwrap_or_default(),
                                )
                                .unwrap_or_default(),
                            )
                            .is_ok();
                            // First fetch → terminal records fetch+1 = 2; the
                            // stashed index must mirror that terminal trace.
                            let index_ok = params.get("_rst_step_index") == Some(&"2");
                            start_ok && index_ok
                        })
            })
            .await;
    }

    #[tokio::test]
    async fn test_bridge_with_return_to_ivr() {
        // Bridge with return_to_ivr must append the resume marker as a query
        // string (common.rs execute_action: sep '?' when uri has no '?').
        let mut stack = MockCallStack::run(
            Box::new(mock_app(vec![ActionNode::new(EntryAction::Bridge {
                create_room_uri: "wss://voip.example.com/room1".into(),
                headers: HashMap::new(),
                timeout_ms: None,
                return_app: Some("ivr".into()),
                return_target: Some("main".into()),
                success: Some(Box::new(ActionNode::new(EntryAction::hangup_none()))),
                failure: None,
            })])),
            "1001",
            "2000",
        );
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "transfer", |c| {
                matches!(c, CallCommand::Transfer { target, .. }
                    if target.starts_with("bridge:wss://voip.example.com/room1?return_app=ivr&return_target=main&return_ivr_resume=1&_rst_step_start_time="))
            })
            .await;
    }

    // ── Lifecycle exactly-once: resumable hand-offs suppress session_end ──

    #[tokio::test]
    async fn test_on_exit_suppresses_session_end_on_bridge_handoff() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let mut app = mock_app(vec![ActionNode::new(EntryAction::Bridge {
            create_room_uri: "wss://voip.example.com/room1".into(),
            headers: HashMap::new(),
            timeout_ms: None,
            return_app: Some("ivr".into()),
            return_target: Some("main".into()),
            success: None,
            failure: None,
        })]);
        let trace = IvrTraceCollector::new();
        app.trace = Some(trace.clone());
        // Real identity wiring: on_enter picks the generation up from the
        // invocation, so the suspension stash and the `_rst_*` param both
        // carry it — the same way production wires a resumed generation.
        let mut ctx = make_test_context();
        ctx.invocation = Some(crate::call::app::AppInvocationContext {
            app_execution_id: 3,
            ..Default::default()
        });
        let shared_vars = ctx.session_vars.clone();
        let mut stack = MockCallStack::run_with_context(Box::new(app), ctx);
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "transfer", |c| {
                matches!(c, CallCommand::Transfer { target, .. }
                    if target.starts_with("bridge:")
                        && target.contains("_rst_app_execution_id=3"))
            })
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let sessions = trace.sessions().await;
        let sess = &sessions[0];
        let entries = trace.query_by_session(&sess.session_id).await;
        assert!(
            !entries.iter().any(|e| e.trigger.r#type == "session_end"),
            "bridge hand-off with return_app must NOT emit session_end (flow resumes), got: {:?}",
            entries
                .iter()
                .map(|e| e.trigger.r#type.clone())
                .collect::<Vec<_>>()
        );
        // Suspended-flow identity stash: the compensating session_end the
        // proxy emits on a real hangup while suspended must key to THIS
        // execution (3), never the successor's.
        assert_eq!(
            shared_vars
                .get(super::IVR_SUSPENDED_EXECUTION_ID_KEY)
                .map(|v| v.value().clone()),
            Some("3".to_string()),
            "resumable hand-off must stash the suspended execution's identity"
        );
        // The node's own execution trace is still recorded — and because the
        // session_end is suppressed, the hand-off reason lives on it.
        let bridge = entries
            .iter()
            .find(|e| e.action_type == "Bridge")
            .expect("the Bridge node's execution trace must remain");
        assert_eq!(
            bridge.end_reason,
            Some(crate::call::app::ivr::provider::SessionEndTag::Transfer),
            "suspended bridge entry must carry the hand-off end reason"
        );
        assert!(
            bridge
                .end_detail
                .as_deref()
                .is_some_and(|d| d.starts_with("bridge:")),
            "bridge entry detail must carry the bridge target, got {:?}",
            bridge.end_detail
        );
        // The collector session row stays open until the flow truly ends.
        assert_eq!(
            sess.status, "active",
            "suspended flow must not close the collector session row"
        );
    }

    /// Ownership handover: as soon as ANY new instance enters (the successor
    /// return app / jump target), the predecessor's suspended-identity stash
    /// must be dropped — a later compensation must never attribute the
    /// successor's end to the predecessor's execution.
    #[tokio::test]
    async fn test_on_enter_clears_suspended_execution_id_stash() {
        let ctx = make_test_context();
        let shared_vars = ctx.session_vars.clone();
        shared_vars.insert(
            super::IVR_SUSPENDED_EXECUTION_ID_KEY.to_string(),
            "3".to_string(),
        );

        // Empty flow: on_enter runs the ownership handover immediately.
        let mut stack = MockCallStack::run_with_context(Box::new(mock_app(vec![])), ctx);
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        assert!(
            shared_vars
                .get(super::IVR_SUSPENDED_EXECUTION_ID_KEY)
                .is_none(),
            "successor on_enter must clear the predecessor's identity stash"
        );
    }

    #[tokio::test]
    async fn test_on_exit_suppresses_session_end_on_jumpivr() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let mut app = mock_app(vec![ActionNode::new(EntryAction::JumpIvr {
            route_point: "39290".into(),
            params: HashMap::new(),
        })]);
        let trace = IvrTraceCollector::new();
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "transfer", |c| {
                matches!(c, CallCommand::Transfer { target, .. }
                    if target.starts_with("toivr:39290"))
            })
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let sessions = trace.sessions().await;
        let sess = &sessions[0];
        let entries = trace.query_by_session(&sess.session_id).await;
        assert!(
            !entries.iter().any(|e| e.trigger.r#type == "session_end"),
            "JumpIvr continues the SAME logical flow — no session_end at the jump, got: {:?}",
            entries
                .iter()
                .map(|e| e.trigger.r#type.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            sess.status, "active",
            "jump must not close the collector session row"
        );
        // The suppressed session_end's reason lives on the jump node's own
        // completion entry instead.
        let jump = entries
            .iter()
            .find(|e| e.action_type == "JumpIvr")
            .expect("JumpIvr node trace must exist");
        assert_eq!(
            jump.end_reason,
            Some(crate::call::app::ivr::provider::SessionEndTag::TransferToIvr),
            "jump entry must carry the hand-off end reason"
        );
        assert!(
            jump.end_detail
                .as_deref()
                .is_some_and(|d| d.starts_with("toivr:39290")),
            "jump entry detail must carry the toivr target, got {:?}",
            jump.end_detail
        );
    }

    #[tokio::test]
    async fn ivr_exec_terminal_transfer_reports_transferred_and_session_end() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        // Regression guard for the suppression: a plain Transfer (no
        // return_app, not an IVR jump) is a true flow end — session_end stays.
        let mut app = mock_app(vec![ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        })]);
        let trace = IvrTraceCollector::new();
        app.trace = Some(trace.clone());
        let mut context = make_test_context();
        context.invocation = Some(crate::call::app::AppInvocationContext {
            app_execution_id: 3,
            ..Default::default()
        });
        let extensions = context.session_extensions.clone();
        extensions
            .write()
            .insert(crate::proxy::proxy_call::ivr_exec_hook::IvrExecState {
                app_execution_id: Some(3),
                request_id: "request-transfer".into(),
                held_leg: None,
                initiator_leg: crate::call::domain::LegId::from("callee"),
                webhook_url: None,
                app_name: "ivr".into(),
                metadata: serde_json::Value::Null,
            });
        let mut stack = MockCallStack::run_with_context(Box::new(app), context);
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(
                2000,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let sessions = trace.sessions().await;
        let sess = &sessions[0];
        let entries = trace.query_by_session(&sess.session_id).await;
        let session_end = entries
            .iter()
            .find(|e| e.trigger.r#type == "session_end")
            .expect("terminal transfer must still record session_end");
        assert_eq!(sess.status, "transfer");
        assert_eq!(
            session_end.end_reason,
            Some(crate::call::app::ivr::provider::SessionEndTag::Transfer)
        );
        // A plain transfer is NOT a resumable hand-off: its node entry stays
        // reason-free — the session_end above is the only end-reason carrier.
        let node_entry = entries
            .iter()
            .find(|e| e.trigger.r#type != "session_end")
            .expect("transfer node trace must exist");
        assert_eq!(node_entry.end_reason, None);
        assert_eq!(node_entry.end_detail, None);
        let guard = extensions.read();
        let result = guard
            .get::<crate::proxy::proxy_call::ivr_exec_hook::IvrExecResult>()
            .expect("terminal transfer must produce an ivr.exec result");
        assert_eq!(result.status, "transferred");
        assert_eq!(result.reason, "transfer");
    }

    #[tokio::test]
    async fn test_session_start_recorded_once_across_resume() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        // The first app instance (fresh flow) creates the collector session
        // row; a resumed instance (`ivr_resumed=1`) must NOT add a second row
        // for the same session_id.
        let trace = IvrTraceCollector::new();

        let mut first = mock_app(vec![ActionNode::new(EntryAction::Bridge {
            create_room_uri: "wss://voip.example.com/room1".into(),
            headers: HashMap::new(),
            timeout_ms: None,
            return_app: Some("ivr".into()),
            return_target: Some("main".into()),
            success: None,
            failure: None,
        })]);
        first.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(first), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "transfer", |c| {
                matches!(c, CallCommand::Transfer { .. })
            })
            .await;

        // Resume in a second app instance sharing the same collector + session_id
        // (MockCallStack uses the same "test-session" call_info for both).
        let resumed =
            StepIvrApp::with_provider(Box::new(MockProvider::new(vec![ActionNode::new(
                EntryAction::Transfer {
                    target: "2001".into(),
                    headers: HashMap::new(),
                    params: HashMap::new(),
                    return_app: None,
                    return_target: None,
                },
            )])))
            .with_ivr_params(serde_json::json!({ "ivr_resumed": "1" }));
        let mut resumed = resumed;
        resumed.trace = Some(trace.clone());
        let mut stack2 = MockCallStack::run(Box::new(resumed), "1001", "2000");
        stack2
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack2
            .assert_cmd(2000, "transfer", |c| {
                matches!(c, CallCommand::Transfer { .. })
            })
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let sessions = trace.sessions().await;
        assert_eq!(
            sessions.len(),
            1,
            "a resumed flow must not create a second collector session row, got {} rows",
            sessions.len()
        );
    }

    #[tokio::test]
    async fn test_route_to_agent() {
        // RouteToAgent is terminal: it substitutes the target and emits a plain
        // Transfer. The skill_group_id/key_id/channel_code are written to
        // internal session variables consumed by downstream routing (verified
        // end-to-end in the tier3 step-mode test).
        let mut stack = MockCallStack::run(
            Box::new(mock_app(vec![ActionNode::new(EntryAction::RouteToAgent {
                target: "1001".into(),
                skill_group_id: Some("support".into()),
                key_id: Some("night".into()),
                channel_code: Some("chat".into()),
            })])),
            "1001",
            "2000",
        );
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "1001"),
            )
            .await;
    }

    #[tokio::test]
    async fn test_trace_integration() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let trace = IvrTraceCollector::new();
        let mut app = mock_app(vec![ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        })]);
        app.trace = Some(trace.clone());
        app.ivr_name = Some("test-ivr".to_string());

        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        // Wait for async trace writes
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // Verify trace was recorded
        let sessions = trace.sessions().await;
        assert!(!sessions.is_empty(), "expected at least one trace session");
        let sess = &sessions[0];
        assert_eq!(sess.caller, "1001");
        assert_eq!(sess.callee, "2000");
        assert_eq!(sess.ivr_name.as_deref(), Some("test-ivr"));
        assert_eq!(sess.status, "transfer");

        // Verify trace entries exist
        let entries = trace.query_by_session(&sess.session_id).await;
        assert!(!entries.is_empty(), "expected at least one trace entry");
        assert!(
            entries.iter().any(|e| e.action_type == "Transfer"),
            "expected a Transfer step entry"
        );
        // The session_end entry should carry the transfer end reason + detail.
        let session_end = entries
            .iter()
            .find(|e| e.trigger.r#type == "session_end")
            .expect("expected a session_end trace entry");
        assert_eq!(
            session_end.end_reason,
            Some(crate::call::app::ivr::provider::SessionEndTag::Transfer)
        );
        assert_eq!(session_end.end_detail.as_deref(), Some("2001"));
        assert_eq!(
            session_end.action_type, "Transfer",
            "session_end entry should reuse the last node's action_type"
        );
    }

    #[tokio::test]
    async fn test_next_chain_skip() {
        // When next is present, provider should NOT be called after completion
        let node = ActionNode::with_next(
            EntryAction::Prompt {
                file: Some("hello.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: false,
                tts_api_url: None,

                delay_before_ms: 0,
                delay_after_ms: 0,
            },
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![node])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path }, ..
                    } if path == "hello.wav"
                )
            })
            .await;

        // After prompt completes, Transfer should fire WITHOUT provider call
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    #[tokio::test]
    async fn test_error_action_returns_error() {
        // Mock provider that returns a VoipBridge (which succeeds) initially,
        // but we test with an InputVoice which returns an error
        let mut stack = MockCallStack::run(
            Box::new(mock_app(vec![ActionNode::new(EntryAction::InputVoice {
                scene: "test_scene".into(),
                timeout_ms: 5000,
            })])),
            "1001",
            "2000",
        );
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        // InputVoice should produce an answer error in the app
        // The app currently returns the error from execute_action
        // which gets propagated up through on_enter
    }

    // ── Integration tests with real HTTP StepProvider ─────────────────────

    /// Start a lightweight HTTP server that returns pre-programmed responses.
    async fn spawn_mock_provider(responses: Vec<serde_json::Value>) -> String {
        use axum::{Json, Router, routing::post};
        use std::sync::Mutex;

        let responses = Arc::new(Mutex::new(responses.into_iter()));
        let app = Router::new()
            .route(
                "/ivr/step",
                post(move |Json(_body): Json<serde_json::Value>| {
                    let resp = {
                        let mut it = responses.lock().unwrap();
                        it.next().unwrap_or(serde_json::json!({"type": "hangup"}))
                    };
                    async move { Json(resp) }
                }),
            )
            // The provider POSTs a start notification before the first /step
            // (and fail-fasts on 4xx) — the mock must accept it without
            // consuming a scripted response.
            .route("/ivr/step/start", post(|| async { axum::http::StatusCode::OK }))
            .route("/ivr/step/end", post(|| async { Json(serde_json::json!({"ok": true})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        crate::utils::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        format!("http://{}:{}/ivr/step", addr.ip(), addr.port())
    }

    /// Mock provider with separate `/step` and `/fail` scripted responses.
    async fn spawn_mock_provider_with_fail(
        step_responses: Vec<serde_json::Value>,
        fail_responses: Vec<Result<serde_json::Value, u16>>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
        use std::sync::Mutex;

        let paths = Arc::new(Mutex::new(Vec::<String>::new()));
        let paths_step = paths.clone();
        let paths_fail = paths.clone();
        let step_q = Arc::new(Mutex::new(step_responses.into_iter()));
        let fail_q = Arc::new(Mutex::new(fail_responses.into_iter()));

        let app = Router::new()
            .route(
                "/ivr/step",
                post(move |Json(_body): Json<serde_json::Value>| {
                    paths_step.lock().unwrap().push("step".into());
                    let resp = {
                        let mut it = step_q.lock().unwrap();
                        it.next().unwrap_or(serde_json::json!({"type": "hangup"}))
                    };
                    async move { Json(resp) }
                }),
            )
            .route(
                "/ivr/step/fail",
                post(move |Json(_body): Json<serde_json::Value>| {
                    paths_fail.lock().unwrap().push("fail".into());
                    let next = {
                        let mut it = fail_q.lock().unwrap();
                        it.next()
                    };
                    async move {
                        match next {
                            Some(Ok(body)) => Json(body).into_response(),
                            Some(Err(code)) => StatusCode::from_u16(code)
                                .unwrap_or(StatusCode::SERVICE_UNAVAILABLE)
                                .into_response(),
                            None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        }
                    }
                }),
            )
            .route(
                "/ivr/step/start",
                post(|| async { Json(serde_json::json!({"ok": true})) }),
            )
            .route(
                "/ivr/step/end",
                post(|| async { Json(serde_json::json!({"ok": true})) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        crate::utils::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (
            format!("http://{}:{}/ivr/step", addr.ip(), addr.port()),
            paths,
        )
    }

    #[tokio::test]
    async fn test_http_e2e_fail_recovers_with_transfer() {
        // /step returns tree-only `repeat` → execute fails → /fail returns transfer.
        let (url, paths) = spawn_mock_provider_with_fail(
            vec![serde_json::json!({"type": "repeat"})],
            vec![Ok(
                serde_json::json!({"type": "transfer", "target": "2001"}),
            )],
        )
        .await;

        let provider = StepProvider::new(&url, reqwest::Client::new()).with_retry(RetryConfig {
            max_retries: 1,
            timeout_ms: 2000,
            retry_delay_ms: 10,
            fallback_action: None,
        });
        let mut stack = MockCallStack::run(
            Box::new(StepIvrApp::with_provider(Box::new(provider)).with_name("fail-ok")),
            "1001",
            "2000",
        );
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(
                2000,
                "transfer after /fail",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let seen = paths.lock().unwrap().clone();
        assert!(
            seen.iter().any(|p| p == "fail"),
            "expected /fail hit, paths={seen:?}"
        );
    }

    #[tokio::test]
    async fn test_http_e2e_fail_down_jumps_ivr_fallback() {
        let (url, paths) = spawn_mock_provider_with_fail(
            vec![serde_json::json!({"type": "repeat"})],
            vec![Err(503)],
        )
        .await;

        let fb = Arc::new(crate::config::IvrFallbackConfig {
            default: Some("default_ivr".into()),
            rules: vec![crate::config::IvrFallbackRule {
                name: Some("vip".into()),
                priority: 10,
                match_conditions: crate::proxy::routing::MatchConditions {
                    from_user: Some("1001".into()),
                    ..Default::default()
                },
                target: "builtin_vip".into(),
            }],
        });
        let provider = StepProvider::new(&url, reqwest::Client::new())
            .with_retry(RetryConfig {
                max_retries: 1,
                timeout_ms: 500,
                retry_delay_ms: 10,
                fallback_action: None,
            })
            .with_prefer_ivr_fallback(true);
        let mut context = make_test_context();
        context.invocation = Some(crate::call::app::AppInvocationContext {
            app_execution_id: 2,
            callee: "39230".into(),
            sip_headers: HashMap::new(),
            variables: HashMap::from([
                ("caller".into(), "business-caller".into()),
                ("callee".into(), "business-callee".into()),
                ("session_id".into(), "business-session".into()),
            ]),
        });
        let mut stack = MockCallStack::run_with_context(
            Box::new(
                StepIvrApp::with_provider(Box::new(provider))
                    .with_name("fail-fb")
                    .with_ivr_fallback(Some(fb)),
            ),
            context,
        );
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "direct IVR fallback", |c| {
                matches!(
                    c,
                    CallCommand::Transfer { target, .. }
                        if target.starts_with("ivr:builtin_vip")
                )
            })
            .await;

        let seen = paths.lock().unwrap().clone();
        assert!(
            seen.iter().any(|p| p == "fail"),
            "expected /fail before fallback, paths={seen:?}"
        );
    }

    #[tokio::test]
    async fn test_http_e2e_step_down_jumps_default_fallback() {
        use axum::{Router, http::StatusCode, response::IntoResponse, routing::post};

        let app = Router::new().route(
            "/ivr/step",
            post(|| async { StatusCode::SERVICE_UNAVAILABLE.into_response() }),
        )
        .route("/ivr/step/start", post(|| async { StatusCode::OK }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        crate::utils::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let url = format!("http://{}:{}/ivr/step", addr.ip(), addr.port());

        let fb = Arc::new(crate::config::IvrFallbackConfig {
            default: Some("default_ivr".into()),
            rules: vec![],
        });
        let provider = StepProvider::new(&url, reqwest::Client::new())
            .with_retry(RetryConfig {
                max_retries: 1,
                timeout_ms: 200,
                retry_delay_ms: 10,
                fallback_action: Some(ActionNode::new(EntryAction::Hangup {
                    prompt: Some("sounds/error.wav".into()),
                    prompt_text: None,
                    prompt_voice: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                })),
            })
            .with_prefer_ivr_fallback(true);
        let mut stack = MockCallStack::run(
            Box::new(
                StepIvrApp::with_provider(Box::new(provider))
                    .with_name("step-down")
                    .with_ivr_fallback(Some(fb)),
            ),
            "1001",
            "2000",
        );
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        // prefer_ivr_fallback must skip retry.fallback hangup and use direct IVR instead.
        stack
            .assert_cmd(2000, "direct default IVR", |c| {
                matches!(
                    c,
                    CallCommand::Transfer { target, .. }
                        if target.starts_with("ivr:default_ivr")
                )
            })
            .await;
    }

    /// resume_event_mode = "session_start": the executor's `Resume` event is
    /// rewritten to the legacy `session_start` on the wire WITHOUT any probe
    /// or 400 round-trip — the escape hatch for providers that hard-fail on
    /// unknown event types.
    #[tokio::test]
    async fn test_step_provider_session_start_mode_never_sends_resume() {
        use axum::{Router, response::IntoResponse, routing::post};

        let hits = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let hits_for_server = hits.clone();
        let app = Router::new().route(
            "/ivr/step",
            post(move |body: String| {
                let hits = hits_for_server.clone();
                async move {
                    let parsed: serde_json::Value =
                        serde_json::from_str(&body).unwrap_or_default();
                    hits.lock().unwrap().push(parsed);
                    axum::Json(serde_json::json!({
                        "type": "transfer",
                        "target": "2001"
                    }))
                    .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        crate::utils::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let url = format!("http://{}:{}/ivr/step", addr.ip(), addr.port());

        let provider = StepProvider::new(&url, reqwest::Client::new())
            .with_resume_event_mode(ResumeEventMode::SessionStart);
        let ctx = ProviderContext {
            session_id: "wire-mode-test".into(),
            app_execution_id: 2,
            caller: "1001".into(),
            callee: "2000".into(),
            direction: "internal".into(),
            tenant_id: None,
            ivr_id: None,
            variables: HashMap::new(),
            sip_headers: None,
            event: Some(ProviderEvent::Resume {
                resume_from_step_id: Some("1000141102024500020003".into()),
            }),
            route_name: None,
            custom_data: None,
            step_start_time: None,
            step_end_time: None,
            step_duration_ms: None,
            step_index: Some(0),
            transferred_from: None,
        };
        let node = provider.next_action(ctx).await.unwrap();
        assert!(
            matches!(node.action, EntryAction::Transfer { .. }),
            "session_start wire mode must still serve the flow"
        );

        let bodies = hits.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1, "exactly one request, bodies={bodies:?}");
        assert_eq!(
            bodies[0]["event"]["type"], "session_start",
            "session_start wire mode must never emit resume on the wire"
        );
    }

    /// `ResumeEventMode::parse` contract: accepted spellings and rejection.
    #[test]
    fn test_resume_event_mode_parse() {
        assert_eq!(ResumeEventMode::parse("resume"), Some(ResumeEventMode::Resume));
        assert_eq!(
            ResumeEventMode::parse("session_start"),
            Some(ResumeEventMode::SessionStart)
        );
        assert_eq!(
            ResumeEventMode::parse("sessionstart"),
            Some(ResumeEventMode::SessionStart)
        );
        assert_eq!(ResumeEventMode::parse(" BOGUS "), None);
        assert_eq!(ResumeEventMode::parse(""), None);
    }

    /// Auto-downgrade fuse: a legacy `/step` endpoint that rejects the
    /// `resume` event gets the request re-sent as `session_start` (single
    /// probe attempt first — the caller must not pay the full retry budget
    /// of dead air), and the endpoint is downgraded for the process lifetime
    /// so later resumes skip the probe entirely.
    #[tokio::test]
    async fn test_step_provider_downgrades_rejected_resume_event() {
        use axum::{Router, http::StatusCode, response::IntoResponse, routing::post};

        crate::call::app::ivr::provider::reset_resume_downgrades_for_test();

        let hits = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let hits_for_server = hits.clone();
        // Legacy facade: 400 on `type=resume`, transfer on anything else.
        let app = Router::new().route(
            "/ivr/step",
            post(move |body: String| {
                let hits = hits_for_server.clone();
                async move {
                    let parsed: serde_json::Value =
                        serde_json::from_str(&body).unwrap_or_default();
                    hits.lock().unwrap().push(parsed.clone());
                    if parsed["event"]["type"] == "resume" {
                        StatusCode::BAD_REQUEST.into_response()
                    } else {
                        axum::Json(serde_json::json!({
                            "type": "transfer",
                            "target": "2001"
                        }))
                        .into_response()
                    }
                }
            }),
        )
        .route("/ivr/step/start", post(|| async { StatusCode::OK }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        crate::utils::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let url = format!("http://{}:{}/ivr/step", addr.ip(), addr.port());

        let provider = StepProvider::new(&url, reqwest::Client::new()).with_retry(RetryConfig {
            max_retries: 1,
            timeout_ms: 2000,
            retry_delay_ms: 10,
            fallback_action: None,
        });
        let mut stack = MockCallStack::run(
            Box::new(
                StepIvrApp::with_provider(Box::new(provider))
                    .with_name("resume-downgrade")
                    .with_ivr_params(serde_json::json!({ "ivr_resumed": "1" })),
            ),
            "1001",
            "2000",
        );
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(
                2000,
                "transfer after downgrade",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let bodies = hits.lock().unwrap().clone();
        assert!(
            bodies.iter().any(|b| b["event"]["type"] == "resume"),
            "the resume event must be attempted first, bodies={bodies:?}"
        );
        assert!(
            bodies.iter().any(|b| b["event"]["type"] == "session_start"),
            "the rejected resume must be re-sent as session_start, bodies={bodies:?}"
        );

        // Fuse blown for this endpoint: a brand-new provider instance must
        // skip the resume probe entirely.
        let probe_provider = StepProvider::new(&url, reqwest::Client::new());
        let ctx = ProviderContext {
            session_id: "downgrade-probe".into(),
            app_execution_id: 2,
            caller: "1001".into(),
            callee: "2000".into(),
            direction: "internal".into(),
            tenant_id: None,
            ivr_id: None,
            variables: HashMap::new(),
            sip_headers: None,
            event: Some(ProviderEvent::Resume {
                resume_from_step_id: None,
            }),
            route_name: None,
            custom_data: None,
            step_start_time: None,
            step_end_time: None,
            step_duration_ms: None,
            step_index: Some(0),
            transferred_from: None,
        };
        let node = probe_provider.next_action(ctx).await.unwrap();
        assert!(
            matches!(node.action, EntryAction::Transfer { .. }),
            "downgraded endpoint must still serve the flow"
        );
        let bodies = hits.lock().unwrap().clone();
        let last = bodies.last().expect("probe must have hit the endpoint");
        assert_eq!(
            last["event"]["type"], "session_start",
            "downgraded endpoint must not be probed with resume again"
        );
        assert_eq!(
            bodies
                .iter()
                .filter(|b| b["event"]["type"] == "resume")
                .count(),
            1,
            "exactly one resume probe (from the full-flow episode) is expected"
        );
    }

    #[tokio::test]
    async fn test_http_provider_full_flow() {
        // Provider returns: Prompt(with next:Transfer) → ...
        let entry = ActionNode::with_next(
            EntryAction::Prompt {
                file: Some("hello.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: false,
                tts_api_url: None,

                delay_before_ms: 0,
                delay_after_ms: 0,
            },
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );
        let resp = serde_json::to_value(&entry).unwrap();

        let url = spawn_mock_provider(vec![resp]).await;
        let app = StepIvrApp::new(&url, reqwest::Client::new());

        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path }, ..
                    } if path == "hello.wav"
                )
            })
            .await;
        // Audio complete triggers the next chain
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    #[tokio::test]
    async fn test_http_provider_dtmf_flow() {
        // Provider returns DtmfMenu → user presses 1 → provider returns Transfer
        use std::collections::HashMap;

        let mut entries = HashMap::new();
        entries.insert(
            "1".into(),
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );

        let menu_resp = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 5000,
            max_retries: 3,
            entries,
            timeout_action: Some(Box::new(ActionNode::new(EntryAction::Repeat))),
            invalid_action: Some(Box::new(ActionNode::new(EntryAction::Repeat))),
            greeting_api_url: None,
        });

        let url = spawn_mock_provider(vec![serde_json::to_value(&menu_resp).unwrap()]).await;

        let app = StepIvrApp::new(&url, reqwest::Client::new());

        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path }, ..
                    } if path == "menu.wav"
                )
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");

        // DTMF "1" → local entries match → Transfer without provider call
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(100));
        stack.dtmf("1");
        std::thread::sleep(std::time::Duration::from_millis(100));
        let _ = stack.drain_cmds();
        stack
            .assert_cmd(500, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                500,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    #[tokio::test]
    async fn test_http_provider_provider_called_after_menu() {
        // Provider returns DtmfMenu WITHOUT entries → user presses 1
        // → provider should be called with dtmf event
        let menu_resp = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 5000,
            max_retries: 3,
            entries: std::collections::HashMap::new(),
            timeout_action: None,
            invalid_action: None,
            greeting_api_url: None,
        });
        let transfer_resp = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });

        let url = spawn_mock_provider(vec![
            serde_json::to_value(&menu_resp).unwrap(),
            serde_json::to_value(&transfer_resp).unwrap(),
        ])
        .await;

        let app = StepIvrApp::new(&url, reqwest::Client::new());

        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path }, ..
                    } if path == "menu.wav"
                )
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");

        // DTMF "1" → no local entry → provider should be called
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(100));
        stack.dtmf("1");
        std::thread::sleep(std::time::Duration::from_millis(100));
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(100));
        // After provider returns, StopPlayback + Transfer
        stack
            .assert_cmd(500, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                500,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    // ── Early DTMF (awaiting_dtmf flag) tests ───────────────────────────────

    /// DTMF pressed during a non-interruptible Prompt should be silently
    /// ignored — the provider must NOT be called with the digit, and the flow
    /// must continue normally after audio completes.
    #[tokio::test]
    async fn test_early_dtmf_during_prompt_is_ignored() {
        let prompt = ActionNode::new(EntryAction::Prompt {
            file: Some("hello.wav".into()),
            tts_text: None,
            tts_voice: None,
            record_name_list: None,
            interruptible: false,
            tts_api_url: None,

            delay_before_ms: 0,
            delay_after_ms: 0,
        });
        let transfer = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });

        let mut stack =
            MockCallStack::run(Box::new(mock_app(vec![prompt, transfer])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "hello.wav"
                )
            })
            .await;

        // User presses a key WHILE the prompt is still playing.
        // This must be ignored — no extra commands should be generated.
        let _ = stack.drain_cmds();
        stack.dtmf("5");
        // Give the event loop a moment to process the DTMF event.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // No stop/transfer/provider command should have been emitted.
        let cmds = stack.drain_cmds();
        assert!(
            cmds.is_empty(),
            "early DTMF should be ignored, but got commands: {cmds:?}"
        );

        // Now audio completes normally — flow should proceed to Transfer.
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    /// Same as above but the Prompt has `next` chained — verifying that the
    /// chained node fires correctly after audio complete even if a stray DTMF
    /// was received during playback.
    #[tokio::test]
    async fn test_early_dtmf_with_chained_next() {
        let node = ActionNode::with_next(
            EntryAction::Prompt {
                file: Some("intro.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: false,
                tts_api_url: None,

                delay_before_ms: 0,
                delay_after_ms: 0,
            },
            ActionNode::new(EntryAction::Transfer {
                target: "3003".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![node])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "intro.wav"
                )
            })
            .await;

        // Stray DTMF during playback — should be ignored.
        let _ = stack.drain_cmds();
        stack.dtmf("9");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(stack.drain_cmds().is_empty());

        // Audio completes → chained Transfer fires.
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "3003"),
            )
            .await;
    }

    /// Verify that DTMF still works correctly when the IVR IS expecting input
    /// (i.e. after a DtmfMenu greeting finishes).  This is a regression guard
    /// ensuring the `awaiting_dtmf` flag doesn't block legitimate input.
    #[tokio::test]
    async fn test_dtmf_accepted_after_menu_greeting() {
        let mut entries = HashMap::new();
        entries.insert(
            "1".into(),
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );

        let menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 5000,
            max_retries: 3,
            entries,
            timeout_action: Some(Box::new(ActionNode::new(EntryAction::Repeat))),
            invalid_action: Some(Box::new(ActionNode::new(EntryAction::Repeat))),
            greeting_api_url: None,
        });

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![menu])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "menu.wav"
                )
            })
            .await;

        // Greeting finishes → awaiting_dtmf becomes true.
        stack.audio_complete("ivr_menu_greeting");

        // Now DTMF should be accepted (pending_menu is set, so it goes through
        // the local menu lookup path).
        let _ = stack.drain_cmds();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        stack.dtmf("1");

        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    /// Regression (bug): after a valid DTMF resolves a DtmfMenu and moves the
    /// flow to the next node, the old `ivr_dtmf_timeout` (armed when the
    /// greeting finished) must be cancelled. If it is left running it fires
    /// `dtmf_timeout` at the *current* node — e.g. a PROMPT_BREAK step before
    /// the to-agent transfer — which the provider doesn't expect and answers
    /// with hangup, killing the call before the transfer ever starts.
    #[tokio::test]
    async fn test_stale_menu_timeout_after_valid_dtmf_is_ignored() {
        let mut entries = HashMap::new();
        // Matched key → a non-terminal prompt chain (mirrors PROMPT_BREAK →
        // toagent_by_kfb). The stale menu timeout must NOT derail it.
        entries.insert(
            "1".into(),
            ActionNode::with_next(
                EntryAction::Prompt {
                    file: Some("prompt_break.wav".into()),
                    tts_text: None,
                    tts_voice: None,
                    record_name_list: None,
                    interruptible: false,
                    tts_api_url: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                },
                ActionNode::new(EntryAction::Transfer {
                    target: "2001".into(),
                    headers: HashMap::new(),
                    params: HashMap::new(),
                    return_app: None,
                    return_target: None,
                }),
            ),
        );

        let menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 3000,
            max_retries: 3,
            entries,
            timeout_action: None,
            invalid_action: None,
            greeting_api_url: None,
        });

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![menu])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path }, ..
                    } if path == "menu.wav"
                )
            })
            .await;

        // Greeting finishes → menu waits for input and arms ivr_dtmf_timeout.
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // Valid key press → local menu match → next node (prompt_break) runs.
        stack.dtmf("1");
        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "play prompt_break", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path }, ..
                    } if path == "prompt_break.wav"
                )
            })
            .await;

        // The stale 3s menu timeout now fires while prompt_break is playing.
        // It must be ignored — no hangup, provider contact or control commands.
        stack.timeout("ivr_dtmf_timeout");
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let cmds = stack.drain_cmds();
        assert!(
            cmds.iter().all(|command| matches!(command, CallCommand::Trace { event }
                if event.detail.as_ref().is_some_and(|detail|
                    detail["event"] == "ivr.step_completed" && detail["session_id"] == "test-session"))),
            "stale menu timeout must not derail the current node, got: {cmds:?}"
        );

        // The current node chain completes normally → to-agent transfer fires.
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    /// A *legitimate* menu timeout (no DTMF pressed, pending_menu still set)
    /// must keep working: the timeout_action executes and the flow moves on.
    /// Guards against the stale-timeout guard accidentally swallowing real
    /// timeouts.
    #[tokio::test]
    async fn test_local_menu_legit_timeout_fires_timeout_action() {
        let mut entries = HashMap::new();
        entries.insert(
            "1".into(),
            ActionNode::new(EntryAction::Transfer {
                target: "2002".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );

        let menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 3000,
            max_retries: 3,
            entries,
            timeout_action: Some(Box::new(ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }))),
            invalid_action: None,
            greeting_api_url: None,
        });

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![menu])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path }, ..
                    } if path == "menu.wav"
                )
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // No DTMF — the menu genuinely times out → timeout_action (Transfer) runs.
        stack.timeout("ivr_dtmf_timeout");
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    /// Provider-driven DtmfMenu: a DTMF digit is forwarded to the provider and
    /// the flow moves to a non-terminal node. The stale `ivr_dtmf_timeout`
    /// armed while the menu waited must be cancelled so it can't fire
    /// `dtmf_timeout` at the provider-driven node.
    #[tokio::test]
    async fn test_provider_driven_menu_dtmf_no_stale_timeout() {
        // Provider sequence: session_start → provider-driven DtmfMenu (empty
        // entries); dtmf → non-terminal Prompt chained to Transfer.
        let menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 3000,
            max_retries: 3,
            entries: HashMap::new(),
            timeout_action: None,
            invalid_action: None,
            greeting_api_url: None,
        });
        let prompt = ActionNode::with_next(
            EntryAction::Prompt {
                file: Some("prompt_break.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: false,
                tts_api_url: None,

                delay_before_ms: 0,
                delay_after_ms: 0,
            },
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![menu, prompt])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path }, ..
                    } if path == "menu.wav"
                )
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // Digit forwarded to provider → provider returns prompt_break node.
        stack.dtmf("1");
        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "play prompt_break", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path }, ..
                    } if path == "prompt_break.wav"
                )
            })
            .await;

        // Stale menu timeout must be ignored — no commands emitted.
        stack.timeout("ivr_dtmf_timeout");
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let cmds = stack.drain_cmds();
        assert!(
            cmds.is_empty(),
            "stale menu timeout must not derail provider-driven node, got: {cmds:?}"
        );

        // prompt_break chain completes → Transfer fires.
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    /// Local menu with no timeout_action: each timeout must retry silently
    /// (re-arm the timeout and stay in the menu) instead of forwarding
    /// DtmfTimeout to the provider, which would leave stale pending_menu
    /// intercepting future DTMF.
    #[tokio::test]
    async fn test_local_menu_timeout_retry_without_timeout_action() {
        let mut entries = HashMap::new();
        entries.insert(
            "1".into(),
            ActionNode::new(EntryAction::Transfer {
                target: "2002".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );

        let menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 100,
            max_retries: 2,
            entries,
            timeout_action: None,
            invalid_action: None,
            greeting_api_url: None,
        });

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![menu])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path }, ..
                    } if path == "menu.wav"
                )
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // First timeout (retry_count 0→1, not yet >= max_retries=2):
        // must stay in menu, re-arm timeout, no commands emitted.
        stack.timeout("ivr_dtmf_timeout");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let cmds = stack.drain_cmds();
        assert!(
            cmds.is_empty(),
            "timeout retry without timeout_action must not contact provider, got: {cmds:?}"
        );

        // Second timeout (retry_count 1→2, >= max_retries=2):
        // must fall through to Hangup.
        stack.timeout("ivr_dtmf_timeout");
        stack
            .assert_cmd(2000, "hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    /// Regression (bug): pressing a NON-matching key while a DtmfMenu greeting
    /// is still playing must NOT stop the greeting and must NOT be forwarded to
    /// the provider. Previously the unmatched digit fell through to the
    /// provider, which could return a terminal node and silently end the IVR.
    /// Here the provider's fallback node is a `Hangup` to simulate that
    /// scenario — with the fix the flow stays alive and the greeting finishes.
    #[tokio::test]
    async fn test_non_matching_dtmf_during_menu_greeting_keeps_flow_alive() {
        let mut entries = HashMap::new();
        entries.insert(
            "1".into(),
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );

        let menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 5000,
            max_retries: 3,
            entries,
            timeout_action: None,
            invalid_action: None,
            greeting_api_url: None,
        });
        // Fallback provider node — would be executed only if the bug forwarded
        // the stray digit to the provider.
        let hangup = ActionNode::new(EntryAction::hangup_none());

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![menu, hangup])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "menu.wav"
                )
            })
            .await;

        // Press a non-matching key WHILE the greeting is still playing.
        let _ = stack.drain_cmds();
        stack.dtmf("5");
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        // Nothing should have happened: no StopPlayback, no provider call, no
        // Hangup. The greeting must continue uninterrupted.
        let cmds = stack.drain_cmds();
        assert!(
            cmds.iter().all(|command| matches!(command, CallCommand::Trace { event }
                if event.detail.as_ref().is_some_and(|detail|
                    detail["event"] == "ivr.step_completed" && detail["session_id"] == "test-session"))),
            "non-matching DTMF during greeting must not stop playback or contact provider, got: {cmds:?}"
        );

        // Greeting finishes normally → menu enters the waiting state.
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // A subsequent VALID key must still work — proving the flow survived.
        stack.dtmf("1");
        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    /// Regression (bug): a non-matching key pressed while the menu is in its
    /// waiting window (greeting finished) and no `invalid_action` is configured
    /// must be ignored, keeping the flow alive for a subsequent valid key.
    #[tokio::test]
    async fn test_non_matching_dtmf_in_menu_waiting_keeps_flow_alive() {
        let mut entries = HashMap::new();
        entries.insert(
            "1".into(),
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );

        let menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 5000,
            max_retries: 3,
            entries,
            timeout_action: None,
            invalid_action: None,
            greeting_api_url: None,
        });
        let hangup = ActionNode::new(EntryAction::hangup_none());

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![menu, hangup])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "menu.wav"
                )
            })
            .await;
        // Greeting finished → waiting for input.
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // Non-matching key during the waiting window — must NOT be forwarded.
        stack.dtmf("5");
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let cmds = stack.drain_cmds();
        assert!(
            cmds.iter().all(|command| matches!(command, CallCommand::Trace { event }
                if event.detail.as_ref().is_some_and(|detail|
                    detail["event"] == "ivr.step_completed" && detail["session_id"] == "test-session"))),
            "non-matching DTMF in waiting window must not contact provider, got: {cmds:?}"
        );

        // Valid key still works → flow is alive.
        stack.dtmf("1");
        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    /// Regression: DTMF during an *interruptible* Prompt must be forwarded to
    /// the provider.  The `awaiting_dtmf` / `interrupt_on_dtmf` flags should
    /// NOT block legitimate input when the node explicitly allows interruption.
    #[tokio::test]
    async fn test_interruptible_prompt_forwards_dtmf_to_provider() {
        let prompt = ActionNode::new(EntryAction::Prompt {
            file: Some("hello.wav".into()),
            tts_text: None,
            tts_voice: None,
            record_name_list: None,
            interruptible: true,
            tts_api_url: None,

            delay_before_ms: 0,
            delay_after_ms: 0,
        });
        let transfer = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });

        let mut stack =
            MockCallStack::run(Box::new(mock_app(vec![prompt, transfer])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "hello.wav"
                )
            })
            .await;

        // While the interruptible prompt is still playing, inject a DTMF digit.
        // It MUST be forwarded to the provider (not silently ignored).
        let _ = stack.drain_cmds();
        stack.dtmf("5");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // The app should stop the audio first, then ask the provider for
        // the next action (MockProvider returns Transfer("2001")).
        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    // ── interruptible parameter verification tests ─────────────────────────

    /// The Play command emitted for a **non-interruptible** Prompt must carry
    /// `interrupt_on_dtmf: false` in its PlayOptions.
    #[tokio::test]
    async fn test_non_interruptible_prompt_play_cmd_has_flag_false() {
        let node = ActionNode::new(EntryAction::Prompt {
            file: Some("hello.wav".into()),
            tts_text: None,
            tts_voice: None,
            record_name_list: None,
            interruptible: false,
            tts_api_url: None,

            delay_before_ms: 0,
            delay_after_ms: 0,
        });

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![node])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;

        // Grab the Play command and inspect its options.
        let play_cmd = stack.next_cmd(2000).await.expect("expected a Play command");
        match &play_cmd {
            CallCommand::Play { options, .. } => {
                let opts = options.as_ref().expect("PlayOptions must be set");
                assert!(
                    !opts.interrupt_on_dtmf,
                    "non-interruptible Prompt must have interrupt_on_dtmf=false, got true"
                );
            }
            other => panic!("expected Play command, got {other:?}"),
        }
    }

    /// The Play command emitted for an **interruptible** Prompt must carry
    /// `interrupt_on_dtmf: true` in its PlayOptions.
    #[tokio::test]
    async fn test_interruptible_prompt_play_cmd_has_flag_true() {
        let node = ActionNode::new(EntryAction::Prompt {
            file: Some("hello.wav".into()),
            tts_text: None,
            tts_voice: None,
            record_name_list: None,
            interruptible: true,
            tts_api_url: None,

            delay_before_ms: 0,
            delay_after_ms: 0,
        });

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![node])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;

        let play_cmd = stack.next_cmd(2000).await.expect("expected a Play command");
        match &play_cmd {
            CallCommand::Play { options, .. } => {
                let opts = options.as_ref().expect("PlayOptions must be set");
                assert!(
                    opts.interrupt_on_dtmf,
                    "interruptible Prompt must have interrupt_on_dtmf=true, got false"
                );
            }
            other => panic!("expected Play command, got {other:?}"),
        }
    }

    /// After an interruptible Prompt finishes naturally (no DTMF), a chained
    /// non-interruptible Prompt must NOT be interruptible — the
    /// `interrupt_on_dtmf` flag must not leak from the previous node.
    #[tokio::test]
    async fn test_interruptible_then_non_interruptible_no_leak() {
        let node = ActionNode::with_next(
            EntryAction::Prompt {
                file: Some("first.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: true,
                tts_api_url: None,

                delay_before_ms: 0,
                delay_after_ms: 0,
            },
            ActionNode::new(EntryAction::Prompt {
                file: Some("second.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: false,
                tts_api_url: None,

                delay_before_ms: 0,
                delay_after_ms: 0,
            }),
        );

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![node])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        // First prompt (interruptible) starts playing.
        stack
            .assert_cmd(2000, "play first", |c| {
                matches!(c, CallCommand::Play { source, options, .. }
                    if matches!(source, crate::call::domain::MediaSource::File { path } if path == "first.wav")
                    && options.as_ref().map_or(false, |o| o.interrupt_on_dtmf))
            })
            .await;

        // First prompt finishes naturally — no DTMF pressed.
        stack.audio_complete("ivr_prompt");

        // Second prompt (non-interruptible) starts playing.
        stack
            .assert_cmd(2000, "play second", |c| {
                matches!(c, CallCommand::Play { source, options, .. }
                    if matches!(source, crate::call::domain::MediaSource::File { path } if path == "second.wav")
                    && options.as_ref().map_or(false, |o| !o.interrupt_on_dtmf))
            })
            .await;

        // Press a key during the second (non-interruptible) prompt.
        let _ = stack.drain_cmds();
        stack.dtmf("5");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // No stop / transfer / any command should have been emitted.
        let cmds = stack.drain_cmds();
        assert!(
            cmds.is_empty(),
            "DTMF during non-interruptible prompt (after interruptible) should be ignored, got: {cmds:?}"
        );

        // Audio completes normally → provider is asked for next node.
        // MockProvider has no more nodes → fallback plays error.wav then hangup.
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(500, "fallback play", |c| {
                matches!(c, CallCommand::Play { source, .. }
                    if matches!(source, crate::call::domain::MediaSource::File { path } if path.contains("error.wav")))
            })
            .await;
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(500, "fallback hangup", |c| {
                matches!(c, CallCommand::Hangup(_))
            })
            .await;
    }

    /// Multiple DTMF digits pressed during a non-interruptible Prompt must
    /// ALL be silently ignored — none should trigger stop_audio or a provider
    /// call.
    #[tokio::test]
    async fn test_multiple_dtmf_during_non_interruptible_all_ignored() {
        let node = ActionNode::with_next(
            EntryAction::Prompt {
                file: Some("hello.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: false,
                tts_api_url: None,

                delay_before_ms: 0,
                delay_after_ms: 0,
            },
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );

        let mut stack = MockCallStack::run(Box::new(mock_app(vec![node])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| matches!(c, CallCommand::Play { .. }))
            .await;

        // Hammer multiple digits while playback is in progress.
        let _ = stack.drain_cmds();
        for d in &["1", "2", "3", "*", "#"] {
            stack.dtmf(*d);
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let cmds = stack.drain_cmds();
        assert!(
            cmds.is_empty(),
            "all DTMF during non-interruptible prompt should be ignored, got: {cmds:?}"
        );

        // After natural completion, the chained Transfer fires.
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    /// JSON without an explicit `interruptible` field must default to `false`
    /// (non-interruptible) per the `#[serde(default)]` attribute.
    #[test]
    fn test_prompt_json_without_interruptible_defaults_false() {
        let json = r#"{"type":"prompt","file":"hello.wav"}"#;
        let node: ActionNode = serde_json::from_str(json).expect("parse JSON");
        match node.action {
            EntryAction::Prompt { interruptible, .. } => {
                assert!(
                    !interruptible,
                    "missing `interruptible` must default to false"
                );
            }
            other => panic!("expected Prompt action, got {other:?}"),
        }
    }

    /// JSON with `"interruptible": true` must parse correctly.
    #[test]
    fn test_prompt_json_with_interruptible_true() {
        let json = r#"{"type":"prompt","file":"hello.wav","interruptible":true}"#;
        let node: ActionNode = serde_json::from_str(json).expect("parse JSON");
        match node.action {
            EntryAction::Prompt { interruptible, .. } => {
                assert!(interruptible, "interruptible=true must parse");
            }
            other => panic!("expected Prompt action, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ivr_exec_remote_hangup_reports_failed_and_notifies_provider() {
        let provider = Arc::new(MockProvider::new(vec![ActionNode::new(
            EntryAction::Prompt {
                file: Some("hello.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: false,
                tts_api_url: None,

                delay_before_ms: 0,
                delay_after_ms: 0,
            },
        )]));
        let mut app = StepIvrApp::with_provider(Box::new(MockProviderHandle(provider.clone())));
        app.ivr_name = Some("test-ivr".to_string());
        let extensions = crate::proxy::proxy_call::session_hooks::SessionExtensions::new();
        extensions
            .write()
            .insert(crate::proxy::proxy_call::ivr_exec_hook::IvrExecState {
                app_execution_id: Some(4),
                request_id: "request-hangup".into(),
                held_leg: None,
                initiator_leg: crate::call::domain::LegId::from("callee"),
                webhook_url: None,
                app_name: "ivr".into(),
                metadata: serde_json::Value::Null,
            });
        app.session_extensions = Some(extensions.clone());
        app.app_execution_id = Some(4);
        app.sess
            .variables
            .insert("session_id".into(), "test-session".into());

        app.provider_session = Some(SessionContext {
            app_execution_id: 4,
            ..app.build_session_context_from_vars()
        });

        app.on_exit(crate::call::app::ExitReason::RemoteHangup(None))
            .await
            .expect("remote hangup exit should succeed");

        assert!(
            *provider.end_called.lock().unwrap(),
            "caller hangup is a session end — the provider must receive /end (user_hangup)"
        );
        let guard = extensions.read();
        let result = guard
            .get::<crate::proxy::proxy_call::ivr_exec_hook::IvrExecResult>()
            .expect("caller hangup must produce an ivr.exec result");
        assert_eq!(result.status, "failed");
        assert_eq!(result.reason, "remote_hangup");
    }

    #[tokio::test]
    async fn test_session_end_trace_recorded_on_remote_hangup() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let trace = IvrTraceCollector::new();
        let provider = Arc::new(MockProvider::new(vec![ActionNode::new(
            EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            },
        )]));
        let mut app = StepIvrApp::with_provider(Box::new(MockProviderHandle(provider.clone())));
        app.trace = Some(trace.clone());
        app.ivr_name = Some("test-ivr".to_string());
        let mut current_node = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });
        current_node.extra = Some(serde_json::json!({"nodetype": "transfer"}));
        app.current_node = Some(current_node);
        app.extra = Some(serde_json::json!({"nodetype": "previous-node"}));
        app.current_step_id = Some("step-7".to_string());
        app.current_step_start_time = Some("2026-01-01T00:00:00+00:00".to_string());
        app.sess
            .variables
            .insert("session_id".into(), "test-session".into());

        app.provider_session = Some(SessionContext {
            app_execution_id: 1,
            ..app.build_session_context_from_vars()
        });

        app.on_exit(crate::call::app::ExitReason::RemoteHangup(None))
            .await
            .expect("remote hangup exit should succeed");

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let entries = trace.query_by_session("test-session").await;
        let session_end = entries
            .iter()
            .find(|e| e.trigger.r#type == "session_end")
            .expect("remote hangup must record a session_end trace entry");
        assert_eq!(
            session_end.step_start_time.as_deref(),
            Some("2026-01-01T00:00:00+00:00"),
            "session_end trace must carry the in-flight step's start time (duration_ms contract)"
        );
        // Contract: duration_ms is derived from the stamps, not hardcoded 0.
        // The start is a fixed past date, so the derived window is large.
        let expected = crate::call::app::ivr::trace::duration_ms_between(
            session_end.step_start_time.as_deref(),
            session_end
                .step_end_time
                .as_deref()
                .expect("session_end must carry step_end_time"),
        );
        assert_eq!(
            session_end.duration_ms, expected,
            "session_end duration_ms must equal step_end_time - step_start_time"
        );
        assert!(
            session_end.duration_ms > 0,
            "session_end duration must be derived from its stamps, got 0"
        );
        assert_eq!(
            session_end.step_id.as_deref(),
            Some("step-7"),
            "session_end trace must record the last executed node"
        );
        assert_eq!(
            session_end.action_type, "Transfer",
            "session_end trace must carry the last node action type"
        );
        assert_eq!(
            session_end.extra,
            Some(serde_json::json!({"nodetype": "transfer"})),
            "session_end trace must preserve the last node metadata"
        );
        assert_eq!(
            session_end.end_reason,
            Some(crate::call::app::ivr::provider::SessionEndTag::UserHangup),
            "session_end trace must carry the end reason"
        );
        assert_eq!(
            session_end.end,
            Some(true),
            "session_end trace must carry the end marker"
        );
        assert!(
            *provider.end_called.lock().unwrap(),
            "caller hangup is a session end — the provider must receive /end (user_hangup)"
        );
    }

    #[tokio::test]
    async fn test_step_traces_carry_next_pointer_and_end_marker() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let trace = IvrTraceCollector::new();

        // Provider-driven menu (empty entries): every digit forwards to the
        // provider. Step 1 = DtmfMenu, step 2 = Transfer (terminal).
        let menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 5000,
            max_retries: 3,
            entries: HashMap::new(),
            timeout_action: None,
            invalid_action: None,
            greeting_api_url: None,
        });
        let mut transfer = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });
        transfer.step_id = Some("step-transfer".to_string());

        let mut app: StepIvrApp = mock_app(vec![menu, transfer]);
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(c, CallCommand::Play { source: crate::call::domain::MediaSource::File { path }, .. } if path == "menu.wav")
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));

        // The digit forwards to the provider, which returns the terminal
        // Transfer node: the menu step's trace must carry the successor's
        // id as its next pointer.
        stack.dtmf("1");
        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                2000,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let entries = trace.query_by_session("test-session").await;

        let menu_exit = entries
            .iter()
            .find(|e| e.trigger.r#type == "dtmf")
            .expect("menu step trace must be recorded");
        assert_eq!(
            menu_exit.next_step_id.as_deref(),
            Some("step-transfer"),
            "the step's trace must carry the successor's step_id as next_step_id"
        );
        assert_eq!(
            menu_exit.next_node_id.as_deref(),
            Some("step-transfer"),
            "next_node_id mirrors next_step_id in step mode"
        );
        assert_eq!(
            menu_exit.end,
            None,
            "a step the flow continues from must not carry the end marker"
        );

        let transfer_exit = entries
            .iter()
            .find(|e| e.step_id.as_deref() == Some("step-transfer"))
            .expect("terminal transfer step trace must be recorded");
        assert_eq!(
            transfer_exit.end,
            Some(true),
            "a terminal node's trace must carry the end marker"
        );

        let session_end = entries
            .iter()
            .find(|e| e.trigger.r#type == "session_end")
            .expect("session_end trace must be recorded");
        assert_eq!(
            session_end.end,
            Some(true),
            "the session_end trace must carry the end marker"
        );
    }

    /// Consumer contract for the [prompt → hangup] natural-completion flow:
    /// the FULL trace sequence must reach BOTH the CDR collector and the RWI
    /// gateway — prompt step (`session_start`), hangup step (`audio_complete`,
    /// `end=true`), and the `session_end` entry (`end=true`, `end_reason`).
    /// These three are emitted back-to-back in one burst; the webhook's
    /// former same-type same-microsecond dedup collapsed such bursts and
    /// silently dropped the flow's end marker, so the exact COUNT is
    /// asserted here as the regression guard.
    #[tokio::test]
    async fn test_prompt_natural_completion_emits_full_trace_sequence() {
        use crate::call::app::ivr::trace::IvrTraceCollector;
        use crate::rwi::gateway::RwiGateway;

        let trace = IvrTraceCollector::new();
        let gateway = RwiGateway::new();
        let mut rwi_events = gateway.subscribe_events();

        let prompt = ActionNode::new(EntryAction::Prompt {
            file: Some("hello.wav".into()),
            tts_text: None,
            tts_voice: None,
            record_name_list: None,
            interruptible: false,
            tts_api_url: None,
            delay_before_ms: 0,
            delay_after_ms: 0,
        });
        let mut app = mock_app(vec![prompt, ActionNode::new(EntryAction::hangup_none())]);
        app.trace = Some(trace.clone());
        app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gateway)));

        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| play_file_cmd(c, "hello.wav"))
            .await;

        // Prompt finishes naturally → the provider's next node (hangup) runs.
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(2000, "hangup", |c| matches!(c, CallCommand::Hangup { .. }))
            .await;
        // on_exit records the session_end entry; give the spawned collector
        // write a moment to land.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Expected (trigger, end-marker) pairs in emission order.
        let expected: [(&str, Option<bool>); 3] = [
            ("session_start", None),    // prompt step — flow continues
            ("audio_complete", Some(true)), // hangup step — terminal
            ("session_end", Some(true)),    // session close — end_reason carrier
        ];

        // ── CDR collector side ──
        let entries = trace.query_by_session("test-session").await;
        assert_eq!(
            entries.len(),
            3,
            "exactly three trace entries must be recorded, got: {:?}",
            entries.iter().map(|e| e.trigger.r#type.clone()).collect::<Vec<_>>()
        );
        for (entry, (trigger, end)) in entries.iter().zip(expected) {
            assert_eq!(entry.trigger.r#type, trigger, "trace order mismatch");
            assert_eq!(entry.end, end, "end-marker mismatch on trigger={trigger}");
            assert!(
                entry.step_end_time.is_some(),
                "trigger={trigger} must carry step_end_time (completion marker)"
            );
        }
        let session_end = &entries[2];
        assert_eq!(
            session_end.end_reason,
            Some(crate::call::app::ivr::provider::SessionEndTag::Hangup),
            "session_end entry must carry the end reason"
        );

        // ── RWI fan-out side: the same burst must arrive uncollapsed ──
        let mut rwi_traces: Vec<serde_json::Value> = Vec::new();
        while let Ok(ev) = rwi_events.try_recv() {
            if ev.event.event_type == "ivr_step_trace" {
                rwi_traces.push(ev.event.payload);
            }
        }
        assert_eq!(
            rwi_traces.len(),
            3,
            "all three ivr_step_trace events must be fanned out, got: {rwi_traces:?}"
        );
        for (payload, (trigger, end)) in rwi_traces.iter().zip(expected) {
            assert_eq!(payload["trigger"]["type"], trigger, "fan-out order mismatch");
            assert_eq!(
                payload["end"].as_bool(),
                end,
                "fan-out end-marker mismatch on trigger={trigger}"
            );
        }
        assert!(
            rwi_traces[2]["end_reason"].is_string(),
            "fan-out session_end must carry end_reason"
        );
    }

    #[tokio::test]
    async fn test_step_trace_events_are_enqueued_in_record_order() {
        use crate::rwi::gateway::RwiGateway;

        let mut app = mock_app(vec![]);
        app.sess
            .variables
            .insert("session_id".into(), "test-session".into());
        let gateway = RwiGateway::new();
        let mut events = gateway.subscribe_events();
        app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gateway)));

        let entry = |step_id: &str, trigger: crate::rwi::TriggerInfo| IvrTraceEntry {
            session_id: "test-session".into(),
            caller: "1001".into(),
            callee: "2000".into(),
            step_index: 1,
            trigger,
            provider_url: None,
            action_type: "Prompt".into(),
            action_json: None,
            duration_ms: 0,
            error: None,
            step_id: Some(step_id.into()),
            step_name: None,
            step_start_time: None,
            step_end_time: None,
            extra: None,
            end_reason: None,
            end_detail: None,
            next_node_id: None,
            next_step_id: None,
            end: None,
        };

        app.record_trace(entry(
            "step-normal",
            crate::rwi::TriggerInfo::new("audio_complete"),
        ));
        app.record_trace(entry(
            "step-end",
            crate::rwi::TriggerInfo::new("session_end"),
        ));

        let first = events.try_recv().expect("ordinary trace must be enqueued");
        let second = events
            .try_recv()
            .expect("session end trace must be enqueued");
        assert_eq!(first.event.payload["step_id"], "step-normal");
        assert_eq!(second.event.payload["step_id"], "step-end");
    }

    /// Completion contract guard: `record_trace` is the single choke point
    /// every executor step trace passes through. An entry that reaches it
    /// without stamps must be repaired, so an emitted `ivr_step_trace` can
    /// NEVER lack `step_end_time` / `step_start_time` (`duration_ms` is
    /// non-optional by type). Covers the theoretical `None` site directly.
    #[tokio::test]
    async fn test_record_trace_backfills_missing_completion_stamps() {
        use crate::rwi::gateway::RwiGateway;

        let mut app = mock_app(vec![]);
        app.sess
            .variables
            .insert("session_id".into(), "test-session".into());
        let gateway = RwiGateway::new();
        let mut events = gateway.subscribe_events();
        app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gateway)));

        // Worst case: a site leaves BOTH stamps unset.
        app.record_trace(IvrTraceEntry {
            session_id: "test-session".into(),
            caller: "1001".into(),
            callee: "2000".into(),
            step_index: 1,
            trigger: crate::rwi::TriggerInfo::new("ivr_fallback"),
            provider_url: None,
            action_type: "ivr_fallback".into(),
            action_json: None,
            duration_ms: 0,
            error: None,
            step_id: None,
            step_name: None,
            step_start_time: None,
            step_end_time: None,
            extra: None,
            end_reason: None,
            end_detail: None,
            next_node_id: None,
            next_step_id: None,
            end: None,
        });

        let ev = events.try_recv().expect("trace must be enqueued");
        let payload = ev.event.payload;
        let start = payload["step_start_time"]
            .as_str()
            .expect("step_start_time must be backfilled");
        let end = payload["step_end_time"]
            .as_str()
            .expect("step_end_time must be backfilled");
        let start_t = chrono::DateTime::parse_from_rfc3339(start).expect("start RFC3339");
        let end_t = chrono::DateTime::parse_from_rfc3339(end).expect("end RFC3339");
        assert!(
            end_t >= start_t,
            "backfilled start/end must satisfy end >= start: {payload}"
        );
        assert!(
            payload["duration_ms"].is_u64(),
            "duration_ms must be present: {payload}"
        );
    }

    /// Execution-identity contract at the wire choke point: every
    /// executor-emitted trace carries THIS runtime instance's
    /// `app_execution_id`; without one the key is omitted from the payload
    /// entirely (never guessed, never taken from `extra`).
    #[tokio::test]
    async fn test_record_trace_stamps_app_execution_id() {
        use crate::rwi::gateway::RwiGateway;

        let mk_entry = || IvrTraceEntry {
            session_id: "test-session".into(),
            caller: "1001".into(),
            callee: "2000".into(),
            step_index: 1,
            trigger: crate::rwi::TriggerInfo::new("ivr_fallback"),
            provider_url: None,
            action_type: "ivr_fallback".into(),
            action_json: None,
            duration_ms: 0,
            error: None,
            step_id: None,
            step_name: None,
            step_start_time: None,
            step_end_time: None,
            extra: None,
            end_reason: None,
            end_detail: None,
            next_node_id: None,
            next_step_id: None,
            end: None,
        };

        // With an identity → carried verbatim on the wire event.
        let mut app = mock_app(vec![]);
        app.sess
            .variables
            .insert("session_id".into(), "test-session".into());
        app.app_execution_id = Some(4);
        let gateway = RwiGateway::new();
        let mut events = gateway.subscribe_events();
        app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gateway)));
        app.record_trace(mk_entry());
        let ev = events.try_recv().expect("trace must be enqueued");
        assert_eq!(
            ev.event.payload["app_execution_id"], 4,
            "executor-emitted trace must carry the owning execution's identity"
        );

        // Without an identity → the key is omitted entirely.
        let mut app = mock_app(vec![]);
        app.sess
            .variables
            .insert("session_id".into(), "test-session".into());
        let gateway = RwiGateway::new();
        let mut events = gateway.subscribe_events();
        app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gateway)));
        app.record_trace(mk_entry());
        let ev = events.try_recv().expect("trace must be enqueued");
        assert!(
            ev.event.payload.get("app_execution_id").is_none(),
            "unknown identity must be omitted from the payload entirely, got: {}",
            ev.event.payload
        );
    }

    /// Stash helper contract: the SUSPENDED execution's identity is frozen
    /// into shared session vars at resumable hand-off; no identity → no
    /// stash (downstream omits the field).
    #[test]
    fn test_stash_suspended_execution_id() {
        let ctx = make_test_context();

        // With an identity → stashed as a string.
        let mut app = mock_app(vec![]);
        app.runtime_vars = Some(ctx.session_vars.clone());
        app.app_execution_id = Some(3);
        app.stash_suspended_execution_id();
        assert_eq!(
            ctx.get_var(super::IVR_SUSPENDED_EXECUTION_ID_KEY)
                .as_deref(),
            Some("3"),
            "resumable hand-off must freeze the suspended execution's identity"
        );

        // Without an identity → untouched (never guessed).
        let ctx = make_test_context();
        let mut app = mock_app(vec![]);
        app.runtime_vars = Some(ctx.session_vars.clone());
        app.stash_suspended_execution_id();
        assert!(
            ctx.get_var(super::IVR_SUSPENDED_EXECUTION_ID_KEY).is_none(),
            "no identity must leave no stash"
        );
    }

    /// Every step trace emitted by ANY executor flow carries the completion
    /// contract: `step_start_time` + `step_end_time` present, `end >= start`,
    /// `duration_ms` present and equal to the stamp window (±50ms). Driven
    /// through the RWI fan-out (the wire shape consumers see).
    #[tokio::test]
    async fn test_every_emitted_step_trace_carries_completion_stamps() {
        use crate::rwi::gateway::RwiGateway;

        fn assert_stamps(payloads: &[serde_json::Value], flow: &str) {
            assert!(!payloads.is_empty(), "{flow}: no traces captured");
            for (i, p) in payloads.iter().enumerate() {
                let start = p["step_start_time"].as_str().unwrap_or_else(|| {
                    panic!("{flow} trace[{i}] missing step_start_time: {p}")
                });
                let end = p["step_end_time"].as_str().unwrap_or_else(|| {
                    panic!("{flow} trace[{i}] missing step_end_time: {p}")
                });
                let duration = p["duration_ms"].as_u64().unwrap_or_else(|| {
                    panic!("{flow} trace[{i}] missing duration_ms: {p}")
                });
                let start_t = chrono::DateTime::parse_from_rfc3339(start)
                    .unwrap_or_else(|e| panic!("{flow} trace[{i}] start not RFC3339: {e}"));
                let end_t = chrono::DateTime::parse_from_rfc3339(end)
                    .unwrap_or_else(|e| panic!("{flow} trace[{i}] end not RFC3339: {e}"));
                assert!(
                    end_t >= start_t,
                    "{flow} trace[{i}] step_end_time < step_start_time: {p}"
                );
                let expected = (end_t - start_t).num_milliseconds();
                assert!(
                    (duration as i64 - expected).abs() <= 50,
                    "{flow} trace[{i}] duration_ms {duration} != stamp window {expected}ms: {p}"
                );
            }
        }

        fn drain_traces(
            events: &mut tokio::sync::broadcast::Receiver<
                crate::rwi::gateway::EventCacheEntry,
            >,
        ) -> Vec<serde_json::Value> {
            let mut out = Vec::new();
            while let Ok(ev) = events.try_recv() {
                if ev.event.event_type == "ivr_step_trace" {
                    out.push(ev.event.payload);
                }
            }
            out
        }

        fn prompt_node(file: &str, interruptible: bool) -> ActionNode {
            ActionNode::new(EntryAction::Prompt {
                file: Some(file.into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible,
                tts_api_url: None,
                delay_before_ms: 0,
                delay_after_ms: 0,
            })
        }

        let wire_gateway = |app: &mut StepIvrApp| -> tokio::sync::broadcast::Receiver<crate::rwi::gateway::EventCacheEntry> {
            let gateway = RwiGateway::new();
            let rx = gateway.subscribe_events();
            app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gateway)));
            rx
        };

        // ── (a) natural completion: [prompt, hangup] ──
        {
            let mut app = mock_app(vec![
                prompt_node("hello.wav", false),
                ActionNode::new(EntryAction::hangup_none()),
            ]);
            let mut events = wire_gateway(&mut app);
            let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
            stack
                .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
                .await;
            stack
                .assert_cmd(2000, "play", |c| play_file_cmd(c, "hello.wav"))
                .await;
            stack.audio_complete("ivr_prompt");
            stack
                .assert_cmd(2000, "hangup", |c| matches!(c, CallCommand::Hangup { .. }))
                .await;
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert_stamps(&drain_traces(&mut events), "natural completion");
        }

        // ── (b) barge-in on an interruptible prompt ──
        {
            let mut app = mock_app(vec![
                prompt_node("welcome.wav", true),
                ActionNode::new(EntryAction::hangup_none()),
            ]);
            let mut events = wire_gateway(&mut app);
            let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
            stack
                .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
                .await;
            stack
                .assert_cmd(2000, "play", |c| play_file_cmd(c, "welcome.wav"))
                .await;
            stack.dtmf("5");
            stack
                .assert_cmd(2000, "stop", |c| matches!(c, CallCommand::StopPlayback { .. }))
                .await;
            stack
                .assert_cmd(2000, "hangup", |c| matches!(c, CallCommand::Hangup { .. }))
                .await;
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert_stamps(&drain_traces(&mut events), "barge-in");
        }

        // ── (c) caller hangup mid-prompt (the zero-await on_exit burst) ──
        {
            let mut app = mock_app(vec![prompt_node("long.wav", false)]);
            let mut events = wire_gateway(&mut app);
            let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
            stack
                .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
                .await;
            stack
                .assert_cmd(2000, "play", |c| play_file_cmd(c, "long.wav"))
                .await;
            stack.remote_hangup();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert_stamps(&drain_traces(&mut events), "caller hangup mid-prompt");
        }
    }

    // ── Invariant: step_end_time implies step_start_time ──
    //
    // Consumers derive duration_ms as `event timestamp - step_start_time`.
    // An entry that carries step_end_time without step_start_time yields an
    // empty duration. Every finalized entry (ordinary step, pending finalize,
    // dtmf_menu_invalid, ivr_fallback, session_end) must carry both stamps.

    #[tokio::test]
    async fn test_all_step_traces_with_end_time_carry_start_time() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let trace = IvrTraceCollector::new();

        let mut entries = HashMap::new();
        entries.insert(
            "1".into(),
            ActionNode::new(EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            }),
        );
        let menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: Some("menu.wav".into()),
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 5000,
            max_retries: 3,
            entries,
            timeout_action: None,
            invalid_action: None,
            greeting_api_url: None,
        });

        let mut app: StepIvrApp = mock_app(vec![menu]);
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(c, CallCommand::Play { source: crate::call::domain::MediaSource::File { path }, .. } if path == "menu.wav")
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));

        // Rejected key → dtmf_menu_invalid trace; matching key → pending
        // finalize + terminal transfer step trace; the transfer ends the
        // session and on_exit appends the session_end entry.
        stack.dtmf("9");
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        stack.dtmf("1");
        stack
            .assert_cmd(2000, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                200,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let sessions = trace.sessions().await;
        let sess = &sessions[0];
        let entries = trace.query_by_session(&sess.session_id).await;
        assert!(
            entries
                .iter()
                .any(|e| e.trigger.r#type == "dtmf_menu_invalid"),
            "expected a dtmf_menu_invalid entry in the trace"
        );
        assert!(
            entries.iter().any(|e| e.trigger.r#type == "session_end"),
            "expected a session_end entry in the trace"
        );
        for e in &entries {
            assert!(
                !(e.step_end_time.is_some() && e.step_start_time.is_none()),
                "trace entry with trigger '{}' carries step_end_time ({:?}) but no step_start_time — duration_ms would be empty for consumers",
                e.trigger.r#type,
                e.step_end_time
            );
        }
    }

    #[tokio::test]
    async fn test_rwi_step_trace_events_carry_start_time_when_ended() {
        use crate::rwi::gateway::RwiGateway;

        let provider = EventCapturingProvider::new();
        let mut app: StepIvrApp =
            StepIvrApp::with_provider(Box::new(provider)).with_name("start-time-ivr");
        let gateway = RwiGateway::new();
        let mut events = gateway.subscribe_events();
        app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gateway)));
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(c, CallCommand::Play { source: crate::call::domain::MediaSource::File { path }, .. } if path == "menu.wav")
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));

        // Caller hangs up while the menu step is still waiting: on_exit
        // finalizes the pending step trace, then records session_end.
        stack.remote_hangup();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let mut ended = 0;
        while let Ok(ev) = events.try_recv() {
            if ev.event.payload["step_end_time"].is_string() {
                ended += 1;
                assert!(
                    ev.event.payload["step_start_time"].is_string(),
                    "ivr_step_trace event with trigger {:?} carries step_end_time but no step_start_time — duration_ms would be empty for consumers",
                    ev.event.payload["trigger"]
                );
            }
        }
        assert!(
            ended >= 2,
            "expected the finalized menu step and the session_end traces, got {ended}"
        );
    }

    #[tokio::test]
    async fn test_fallback_trace_carries_step_start_time() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let trace = IvrTraceCollector::new();
        let mut app: StepIvrApp = StepIvrApp::with_provider(Box::new(FailThenEscalateProvider));
        app.trace = Some(trace.clone());
        app.sess
            .variables
            .insert("session_id".into(), "test-session".into());
        app.current_step_start_time = Some("2026-01-01T00:00:00+00:00".to_string());

        // No ivr_fallback configured → `not_configured` trace emitted via
        // record_fallback_trace.
        app.enter_ivr_fallback_node("step:test");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let entries = trace.query_by_session("test-session").await;
        let fallback = entries
            .iter()
            .find(|e| e.action_type == "ivr_fallback")
            .expect("fallback decision must be traced");
        assert_eq!(
            fallback.step_start_time.as_deref(),
            Some("2026-01-01T00:00:00+00:00"),
            "ivr_fallback trace must carry step_start_time — duration_ms would be empty for consumers"
        );
        assert!(
            fallback.step_end_time.is_some(),
            "ivr_fallback trace must carry step_end_time"
        );
        // Contract: duration_ms is derived from the stamps, not hardcoded 0.
        let expected = crate::call::app::ivr::trace::duration_ms_between(
            fallback.step_start_time.as_deref(),
            fallback
                .step_end_time
                .as_deref()
                .expect("fallback must carry step_end_time"),
        );
        assert_eq!(
            fallback.duration_ms, expected,
            "ivr_fallback duration_ms must equal step_end_time - step_start_time"
        );
        assert!(
            fallback.duration_ms > 0,
            "ivr_fallback duration must be derived from its stamps, got 0"
        );
    }

    // ── Hangup while a step waits: the step's trigger records WHY it ended ──

    /// Menu waiting for keys + caller hangs up: the menu step's own trace
    /// must carry trigger `user_hangup` (symmetric with dtmf /
    /// dtmf_menu_timeout), while the session_end entry still carries the
    /// session-level end_reason.
    #[tokio::test]
    async fn test_menu_hangup_overwrites_pending_trigger() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let trace = IvrTraceCollector::new();
        let provider = EventCapturingProvider::new();
        let mut app: StepIvrApp =
            StepIvrApp::with_provider(Box::new(provider)).with_name("hangup-trace-ivr");
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(c, CallCommand::Play { source: crate::call::domain::MediaSource::File { path }, .. } if path == "menu.wav")
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));

        // Caller hangs up while the menu is waiting for keys.
        stack.remote_hangup();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let sessions = trace.sessions().await;
        let sess = &sessions[0];
        let entries = trace.query_by_session(&sess.session_id).await;
        let menu_entry = entries
            .iter()
            .find(|e| e.action_type == "DtmfMenu")
            .expect("expected a DtmfMenu trace entry");
        assert_eq!(
            menu_entry.trigger.r#type, "user_hangup",
            "menu step terminated by caller hangup must carry trigger 'user_hangup', got: {:?}",
            menu_entry.trigger
        );
        // Session-level end_reason remains on the final session_end entry only.
        let session_end = entries
            .iter()
            .find(|e| e.trigger.r#type == "session_end")
            .expect("expected a session_end entry");
        assert_eq!(
            session_end.end_reason,
            Some(crate::call::app::ivr::provider::SessionEndTag::UserHangup)
        );
    }

    /// Same contract for system cancellation: the outstanding wait step is
    /// reported with trigger `cancelled`.
    #[tokio::test]
    async fn test_menu_cancel_overwrites_pending_trigger() {
        use crate::call::app::ivr::trace::IvrTraceCollector;

        let trace = IvrTraceCollector::new();
        let provider = EventCapturingProvider::new();
        let mut app: StepIvrApp =
            StepIvrApp::with_provider(Box::new(provider)).with_name("cancel-trace-ivr");
        app.trace = Some(trace.clone());
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(c, CallCommand::Play { source: crate::call::domain::MediaSource::File { path }, .. } if path == "menu.wav")
            })
            .await;
        stack.audio_complete("ivr_menu_greeting");
        let _ = stack.drain_cmds();
        std::thread::sleep(std::time::Duration::from_millis(50));

        stack.cancel();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let sessions = trace.sessions().await;
        let sess = &sessions[0];
        let entries = trace.query_by_session(&sess.session_id).await;
        let menu_entry = entries
            .iter()
            .find(|e| e.action_type == "DtmfMenu")
            .expect("expected a DtmfMenu trace entry");
        assert_eq!(
            menu_entry.trigger.r#type, "cancelled",
            "menu step terminated by cancellation must carry trigger 'cancelled', got: {:?}",
            menu_entry.trigger
        );
    }

    #[tokio::test]
    async fn test_remote_hangup_emits_step_trace_event() {
        use crate::rwi::gateway::EventCacheEntry;

        let provider = Arc::new(MockProvider::new(vec![ActionNode::new(
            EntryAction::Transfer {
                target: "2001".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                return_app: None,
                return_target: None,
            },
        )]));
        let mut app = StepIvrApp::with_provider(Box::new(MockProviderHandle(provider.clone())));
        app.ivr_name = Some("test-ivr".to_string());
        app.current_node = Some(ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        }));
        app.current_step_id = Some("step-9".to_string());
        app.sess
            .variables
            .insert("session_id".into(), "test-session".into());
        app.sess.variables.insert("caller".into(), "1001".into());
        app.sess.variables.insert("callee".into(), "2000".into());

        let mut gw = crate::rwi::gateway::RwiGateway::new();
        let (tx, mut rx) = tokio::sync::broadcast::channel::<EventCacheEntry>(16);
        gw.set_webhook_tx(tx);
        app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gw)));

        app.on_exit(crate::call::app::ExitReason::Cancelled)
            .await
            .expect("cancel exit should succeed");

        let mut saw_trace = false;
        let mut saw_end_reason = false;
        for _ in 0..20 {
            while let Ok(entry) = rx.try_recv() {
                if entry.event.event_type == "ivr_step_trace" {
                    saw_trace = true;
                    if entry.event.payload["end_reason"]
                        .as_str()
                        .map(|r| r == "hangup")
                        .unwrap_or(false)
                    {
                        saw_end_reason = true;
                    }
                }
            }
            if saw_trace && saw_end_reason {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(saw_trace, "cancel must emit an ivr_step_trace event");
        assert!(
            saw_end_reason,
            "cancel-emitted step trace must carry end_reason"
        );
        assert!(
            !*provider.end_called.lock().unwrap(),
            "cancel must skip provider session end"
        );
    }

    #[tokio::test]
    async fn test_cancel_during_provider_next_skips_session_end() {
        let entered_next = Arc::new(Notify::new());
        let release_next = Arc::new(Notify::new());
        let end_called = Arc::new(AtomicBool::new(false));

        let provider = BlockingProvider {
            entered_next: entered_next.clone(),
            release_next: release_next.clone(),
            end_called: end_called.clone(),
        };
        let ctx = make_test_context();
        let mut stack = MockCallStack::run_with_context(
            Box::new(StepIvrApp::with_provider(Box::new(provider)).with_name("blocking-step-ivr")),
            ctx.clone(),
        );

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;

        tokio::time::timeout(Duration::from_secs(1), entered_next.notified())
            .await
            .expect("provider next_action should start");

        stack.cancel();
        stack.join().await.expect("cancel should stop app");

        assert!(!end_called.load(Ordering::SeqCst), "cancel must skip /end");
        assert_eq!(ctx.get_var(IVR_STATUS_KEY).as_deref(), Some("cancelled"));
        assert_eq!(
            ctx.get_var(IVR_END_REASON_KEY).as_deref(),
            Some("cancelled")
        );

        release_next.notify_waiters();
    }

    #[tokio::test]
    async fn test_startup_failure_sets_runtime_status() {
        let ctx = make_test_context();
        let mut stack = MockCallStack::run_with_context(
            Box::new(StepIvrApp::with_provider(Box::new(FailingProvider)).with_name("failing-ivr")),
            ctx.clone(),
        );

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;

        stack
            .assert_cmd(500, "play fallback", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        assert_eq!(
            ctx.get_var(IVR_LAST_ERROR_KEY).as_deref(),
            Some("provider bootstrap failed")
        );
        let status_before_exit = ctx.get_var(IVR_STATUS_KEY);
        assert!(
            matches!(
                status_before_exit.as_deref(),
                Some("startup_error") | Some("active")
            ),
            "unexpected startup status before fallback exit: {status_before_exit:?}"
        );
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(500, "hangup fallback", |c| {
                matches!(c, CallCommand::Hangup(_))
            })
            .await;
        stack
            .join()
            .await
            .expect("fallback path should exit cleanly");

        assert_eq!(ctx.get_var(IVR_STATUS_KEY).as_deref(), Some("hangup"));
        assert_eq!(ctx.get_var(IVR_NAME_KEY).as_deref(), Some("failing-ivr"));
        assert_eq!(ctx.get_var(IVR_END_REASON_KEY).as_deref(), Some("hangup"));
    }

    #[tokio::test]
    async fn test_http_provider_remote_hangup_reports_one_end_webhook() {
        use axum::{Json, Router, extract::State, routing::post};

        #[derive(Default)]
        struct ProviderState {
            start_calls: tokio::sync::Mutex<Vec<serde_json::Value>>,
            step_calls: tokio::sync::Mutex<Vec<serde_json::Value>>,
            end_calls: tokio::sync::Mutex<Vec<serde_json::Value>>,
            step_entered: Notify,
            release_step: Notify,
        }

        async fn start_handler(
            State(state): State<Arc<ProviderState>>,
            Json(body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            state.start_calls.lock().await.push(body);
            Json(serde_json::json!({ "ok": true }))
        }

        async fn step_handler(
            State(state): State<Arc<ProviderState>>,
            Json(body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            state.step_calls.lock().await.push(body);
            state.step_entered.notify_waiters();
            state.release_step.notified().await;
            Json(
                serde_json::to_value(ActionNode::new(EntryAction::Transfer {
                    target: "2001".into(),
                    headers: HashMap::new(),
                    params: HashMap::new(),
                    return_app: None,
                    return_target: None,
                }))
                .unwrap(),
            )
        }

        async fn end_handler(
            State(state): State<Arc<ProviderState>>,
            Json(body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            state.end_calls.lock().await.push(body);
            Json(serde_json::json!({ "ok": true }))
        }

        let state = Arc::new(ProviderState::default());
        let app = Router::new()
            .route("/ivr/step/start", post(start_handler))
            .route("/ivr/step", post(step_handler))
            .route("/ivr/step/end", post(end_handler))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        crate::utils::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let provider = StepProvider::new(format!("http://{addr}/ivr/step"), reqwest::Client::new())
            .with_retry(RetryConfig {
                max_retries: 1,
                timeout_ms: 15_000,
                retry_delay_ms: 100,
                fallback_action: None,
            });
        let ctx = make_test_context();
        let mut stack = MockCallStack::run_with_context(
            Box::new(StepIvrApp::with_provider(Box::new(provider)).with_name("http-ivr")),
            ctx,
        );

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;

        tokio::time::timeout(Duration::from_secs(2), state.step_entered.notified())
            .await
            .expect("step provider should receive first /step request");

        // The step handler blocks until released below. A queued remote hangup
        // must terminate the application with one user_hangup /end notification;
        // the event loop owns on_exit and must not emit a second fallback /end.
        stack.remote_hangup();
        stack
            .join()
            .await
            .expect("timeout fallback should stop app");

        assert_eq!(state.start_calls.lock().await.len(), 1);
        assert_eq!(state.step_calls.lock().await.len(), 1);
        let end_calls = state.end_calls.lock().await;
        assert_eq!(end_calls.len(), 1, "remote hangup must emit exactly one /end");
        assert_eq!(end_calls[0]["reason"], "user_hangup");

        state.release_step.notify_waiters();
    }

    // ── Bug 6: Provider-driven menu timeout forwards to provider ──────────

    #[tokio::test]
    async fn test_provider_driven_menu_timeout_forwards_to_provider() {
        let menu = ActionNode::new(EntryAction::DtmfMenu {
            greeting: None,
            greeting_text: None,
            greeting_record_list: None,
            greeting_voice: None,
            timeout_ms: 3000,
            max_retries: 1,
            entries: HashMap::new(),
            timeout_action: None,
            invalid_action: None,
            greeting_api_url: None,
        });
        let followup = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });

        let mut stack =
            MockCallStack::run(Box::new(mock_app(vec![menu, followup])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;

        // Menu has no greeting → NoAudio path → timeout set, app waiting
        tokio::time::sleep(Duration::from_millis(50)).await;
        stack.timeout("ivr_dtmf_timeout");

        // With fix: provider called with DtmfMenuTimeout → returns Transfer
        stack
            .assert_cmd(
                500,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    // ── Bug 7: InputPhone forwards collected digits to provider ───────────

    #[tokio::test]
    async fn input_phone_emits_completion_before_followup() {
        use crate::rwi::gateway::RwiGateway;

        let mut input_phone = ActionNode::new(EntryAction::InputPhone {
            prompt: Some("enter_phone.wav".into()),
            prompt_text: None,
            prompt_voice: None,
            min_digits: 11,
            max_digits: 11,
            timeout_ms: 10_000,
            inter_digit_timeout_ms: 3_000,
            terminator: "#".into(),
        });
        input_phone.step_id = Some("input-phone-step".into());
        let followup = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });
        let gateway = RwiGateway::new();
        let mut events = gateway.subscribe_events();
        let mut app = mock_app(vec![input_phone, followup]);
        app.rwi_gateway = Some(Arc::new(parking_lot::RwLock::new(gateway)));

        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        options: Some(options),
                        ..
                    } if path == "enter_phone.wav" && options.interrupt_on_dtmf
                )
            })
            .await;

        // Inject DTMF digits while collect_dtmf is waiting
        stack.dtmf("12345678901");

        // With fix: provider called with PhoneCollected → returns Transfer
        stack
            .assert_cmd(
                500,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        // Single finalized trace: original phone_collected trigger, end time
        // filled, no wait_finalized duplicate.
        let finalized = events
            .try_recv()
            .expect("input phone trace must be enqueued");
        assert_eq!(finalized.event.payload["step_id"], "input-phone-step");
        assert_eq!(
            finalized.event.payload["trigger"]["type"],
            "phone_collected"
        );
        assert_eq!(
            finalized.event.payload["trigger"]["detail"]["number"],
            "12345678901"
        );
        assert!(finalized.event.payload["step_end_time"].is_string());
        // Subsequent events are legitimate (transfer step trace, session_end) —
        // none may be a wait_finalized duplicate.
        while let Ok(ev) = events.try_recv() {
            assert_ne!(
                ev.event.payload["trigger"]["type"], "wait_finalized",
                "input phone completion must not emit a wait_finalized duplicate"
            );
        }
    }

    #[tokio::test]
    async fn typed_result_discards_stale_buffered_dtmf() {
        let provider = EventCapturingProvider::new();
        provider.first_call.store(true, Ordering::SeqCst);
        let events = provider.captured_events.clone();
        let mut app = StepIvrApp::with_provider(Box::new(provider));
        app.pending_dtmf.push_back("1".to_string());

        app.request_next(Some(ProviderEvent::PhoneCollected {
            number: "10000000000".to_string(),
        }))
        .await
        .unwrap();

        assert!(app.pending_dtmf.is_empty());
        assert!(matches!(
            events.lock().unwrap().as_slice(),
            [Some(ProviderEvent::PhoneCollected { number })] if number == "10000000000"
        ));
    }

    // ── Bug 8: Torecord forwards recording complete to provider ──────────

    #[tokio::test]
    async fn test_torecord_recording_complete_forwards_to_provider() {
        let torecord = ActionNode::new(EntryAction::Torecord {
            prompt: Some("record.wav".into()),
            beep: true,
            max_duration_secs: Some(5),
        });
        let followup = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });

        let mut stack =
            MockCallStack::run(Box::new(mock_app(vec![torecord, followup])), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path }, ..
                    } if path == "record.wav"
                )
            })
            .await;
        stack
            .assert_cmd(2000, "start_record", |c| {
                matches!(c, CallCommand::StartRecording { .. })
            })
            .await;

        // Inject recording complete
        tokio::time::sleep(Duration::from_millis(50)).await;
        stack.record_complete("recordings/test.wav", Duration::from_secs(3), 12345);

        // With fix: provider called with RecordingComplete → returns Transfer
        stack
            .assert_cmd(
                500,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    // ── Mid-call record_start / record_stop ──────────────────────────────

    #[tokio::test]
    async fn test_record_start_stop_continues_without_waiting() {
        let start = ActionNode::new(EntryAction::RecordStart {
            segment_type: Some("ivr".into()),
            id: Some("seg1".into()),
            beep: false,
            max_duration_secs: None,
        });
        let stop = ActionNode::new(EntryAction::RecordStop {
            reason: Some("before_transfer".into()),
        });
        let followup = ActionNode::new(EntryAction::Transfer {
            target: "2001".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            return_app: None,
            return_target: None,
        });

        let mut stack = MockCallStack::run(
            Box::new(mock_app(vec![start, stop, followup])),
            "1001",
            "2000",
        );
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "start_record", |c| {
                matches!(
                    c,
                    CallCommand::StartRecording { config }
                        if config.segment_type.as_deref() == Some("ivr")
                            && config.segment_id.as_deref() == Some("seg1")
                            && config.notify_app == Some(false)
                            && config.path.is_empty()
                )
            })
            .await;
        stack
            .assert_cmd(2000, "stop_record", |c| {
                matches!(c, CallCommand::StopRecording)
            })
            .await;
        stack
            .assert_cmd(
                500,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;
    }

    #[tokio::test]
    async fn test_api_response_advances_flow_without_stalling_vendor_review_regression() {
        // Acceptance §3.2.1.1 api row: the HTTP call executes synchronously
        // inside execute_action, so the ApiResponse wait event must advance
        // immediately — no ControllerEvent ever carries it (RED: the flow
        // stalled forever after api/ApiResponse and the successor command
        // never arrived). The unreachable URL keeps the test deterministic:
        // the transport-failure arm still yields ApiResponse{status: 0}.
        let mut api = ActionNode::new(EntryAction::Api {
            url: "http://127.0.0.1:1/unreachable".into(),
            method: None,
            headers: HashMap::new(),
            variables: None,
            timeout: 1,
            get_dynamic_tree: None,
        });
        api.step_id = Some("api-step".into());
        api.extra = Some(serde_json::json!({"node": "api"}));
        let mut hangup = ActionNode::new(EntryAction::hangup_none());
        hangup.step_id = Some("end-step".into());
        hangup.extra = Some(serde_json::json!({"node": "end"}));
        let trace = IvrTraceCollector::new();
        let app = mock_app(vec![api, hangup]).with_trace(Some(trace.clone()));
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        // The successor must follow the api step without waiting for an
        // ApiResponse controller event that never comes.
        stack
            .assert_cmd(8000, "hangup", |c| matches!(c, CallCommand::Hangup { .. }))
            .await;
        let entries = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let entries = trace.query_by_session("test-session").await;
                if entries
                    .iter()
                    .any(|entry| entry.step_id.as_deref() == Some("api-step"))
                {
                    break entries;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let api_trace = entries
            .iter()
            .find(|entry| entry.step_id.as_deref() == Some("api-step"))
            .unwrap();
        assert_eq!(
            api_trace.step_index, 1,
            "API trace must retain its own index"
        );
        assert_eq!(api_trace.extra, Some(serde_json::json!({"node": "api"})));
        assert_eq!(api_trace.next_step_id.as_deref(), Some("end-step"));
        let start = chrono::DateTime::parse_from_rfc3339(api_trace.step_start_time.as_deref().unwrap())
            .unwrap();
        let end =
            chrono::DateTime::parse_from_rfc3339(api_trace.step_end_time.as_deref().unwrap()).unwrap();
        assert!(start <= end, "API trace must not start after it ends");
    }

    #[tokio::test]
    async fn test_segment_recording_complete_does_not_hijack_flow() {
        // record_start then prompt; a late RecordingComplete must not replace
        // the prompt with a provider RecordingComplete branch.
        let start = ActionNode::new(EntryAction::RecordStart {
            segment_type: Some("ivr".into()),
            id: Some("s1".into()),
            beep: false,
            max_duration_secs: None,
        });
        let prompt = ActionNode::new(EntryAction::Prompt {
            file: Some("hello.wav".into()),
            tts_text: None,
            tts_voice: None,
            record_name_list: None,
            interruptible: false,
            tts_api_url: None,

            delay_before_ms: 0,
            delay_after_ms: 0,
        });
        let hangup = ActionNode::new(EntryAction::hangup_none());

        let mut stack = MockCallStack::run(
            Box::new(mock_app(vec![start, prompt, hangup])),
            "1001",
            "2000",
        );
        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "start_record", |c| {
                matches!(c, CallCommand::StartRecording { .. })
            })
            .await;
        stack
            .assert_cmd(2000, "play", |c| {
                matches!(
                    c,
                    CallCommand::Play {
                        source: crate::call::domain::MediaSource::File { path },
                        ..
                    } if path == "hello.wav"
                )
            })
            .await;

        // Spurious RecordingComplete while waiting for audio — must be ignored
        // (pending action is Prompt, not Torecord).
        stack.record_complete("/tmp/seg.wav", Duration::from_secs(1), 100);
        tokio::time::sleep(Duration::from_millis(30)).await;

        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(500, "hangup", |c| matches!(c, CallCommand::Hangup(_)))
            .await;
    }

    // ── StepProvider ↔ HTTP contract test ────────────────────────────────
    //
    // Exercises the StepProvider HTTP client end-to-end against an in-process
    // mock provider (no external Python/example dependency): request bodies are
    // POSTed to /ivr/step, responses parsed into ActionNodes, and
    // session_start/end notifications are delivered.

    /// Minimal in-process step provider. Accepts keep-alive HTTP/1.1
    /// connections and answers `/ivr/step` based on the event type — mirroring
    /// what a real step provider (e.g. `examples/unified_ivr_provider.py`)
    /// returns.
    struct MockStepProviderServer {
        url: String,
        requests: Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
        _listener: std::net::TcpListener,
    }

    fn start_mock_step_provider(start_action: &'static [u8]) -> MockStepProviderServer {
        start_mock_step_provider_with_start_failures(start_action, Vec::new())
    }

    enum StartFailure {
        Disconnect,
        Reject(u16),
        Delay(Duration),
    }

    fn start_mock_step_provider_with_start_failures(
        start_action: &'static [u8],
        failures: Vec<StartFailure>,
    ) -> MockStepProviderServer {
        let failures = Arc::new(std::sync::Mutex::new(
            std::collections::VecDeque::from(failures),
        ));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock step provider");
        let url = format!(
            "http://{}/ivr/step",
            listener.local_addr().expect("mock provider addr")
        );
        let accept_listener = listener.try_clone().expect("clone mock provider listener");
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded_requests = requests.clone();
        std::thread::spawn(move || {
            for stream in accept_listener.incoming() {
                let Ok(stream) = stream else { continue };
                let connection_requests = recorded_requests.clone();
                let failures = failures.clone();
                std::thread::spawn(move || {
                    let _ = serve_connection(stream, connection_requests, start_action, failures);
                });
            }
        });
        MockStepProviderServer {
            url,
            requests,
            _listener: listener,
        }
    }

    fn serve_connection(
        mut stream: std::net::TcpStream,
        requests: Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
        start_action: &[u8],
        failures: Arc<std::sync::Mutex<std::collections::VecDeque<StartFailure>>>,
    ) -> std::io::Result<()> {
        use std::io::{BufRead, BufReader, Read, Write};

        stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
        // The response head and body are two writes. With Nagle on, the second
        // small segment waits for the client's delayed ACK (~40 ms on Linux) —
        // longer than a test's per-request budget — and the client reads a 200
        // with an empty body. A real HTTP server disables Nagle.
        stream.set_nodelay(true)?;
        let mut reader = BufReader::new(stream.try_clone()?);
        loop {
            // Request line: `POST /ivr/step HTTP/1.1`
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
            // Headers
            let mut content_length = 0usize;
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header)? == 0 {
                    return Ok(());
                }
                if header.trim().is_empty() {
                    break;
                }
                // HTTP header names are case-insensitive; reqwest sends
                // `content-length:` lowercase. A case-sensitive match here
                // mis-reads every request body and desyncs the keep-alive
                // connection (bodies leak into the next request line).
                let h = header.trim_start();
                if h.len() >= 15 && h[..15].eq_ignore_ascii_case("content-length:") {
                    content_length = h[15..].trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_length];
            reader.read_exact(&mut body)?;
            if let Ok(value) = serde_json::from_slice(&body) {
                requests.lock().unwrap().push((path.clone(), value));
            }
            if path == "/ivr/step/start" {
                let failure = failures.lock().unwrap().pop_front();
                match failure {
                    Some(StartFailure::Disconnect) => return Ok(()),
                    Some(StartFailure::Reject(status)) => {
                        write!(stream, "HTTP/1.1 {status} Rejected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
                        stream.flush()?;
                        return Ok(());
                    }
                    Some(StartFailure::Delay(delay)) => std::thread::sleep(delay),
                    None => {}
                }
            }
            let payload = mock_step_response(&path, &body, start_action);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                payload.len()
            );
            stream.write_all(head.as_bytes())?;
            stream.write_all(&payload)?;
            stream.flush()?;
        }
    }

    fn mock_step_response(path: &str, body: &[u8], start_action: &[u8]) -> Vec<u8> {
        if path != "/ivr/step" {
            // Lifecycle endpoints acknowledge without an action node.
            return br#"{"status":"ok"}"#.to_vec();
        }
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
            let event_type = value["event"]["type"].as_str().unwrap_or("");
            if event_type == "session_start" {
                return start_action.to_vec();
            }
            if event_type == "dtmf" && value["event"]["digit"].as_str() == Some("2") {
                return br#"{"type":"queue","target":"sales"}"#.to_vec();
            }
        }
        br#"{"type":"hangup"}"#.to_vec()
    }

    async fn finish_startup_fallback(mut stack: MockCallStack) {
        stack
            .assert_cmd(500, "answer before startup fallback", |c| {
                matches!(c, CallCommand::Answer { .. })
            })
            .await;
        stack
            .assert_cmd(500, "startup fallback prompt", |c| {
                matches!(c, CallCommand::Play { .. })
            })
            .await;
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(500, "startup fallback hangup", |c| {
                matches!(c, CallCommand::Hangup(_))
            })
            .await;
        stack
            .join()
            .await
            .expect("startup fallback must finish cleanly");
    }

    #[tokio::test]
    async fn test_step_provider_start_failure_never_requests_step() {
        use crate::call::app::ivr::provider::{RetryConfig, StepProvider};

        let server = start_mock_step_provider_with_start_failures(
            br#"{"type":"hangup"}"#,
            vec![StartFailure::Reject(410)],
        );
        let provider =
            StepProvider::new(&server.url, reqwest::Client::new()).with_retry(RetryConfig {
                max_retries: 3,
                timeout_ms: 100,
                retry_delay_ms: 1,
                fallback_action: None,
            });
        let context = make_test_context();
        let stack = MockCallStack::run_with_context(
            Box::new(StepIvrApp::with_provider(Box::new(provider))),
            context.clone(),
        );
        tokio::time::timeout(Duration::from_secs(2), finish_startup_fallback(stack))
            .await
            .expect("startup rejection must finish within the request budget");
        let requests = server.requests.lock().unwrap();
        assert!(
            requests.iter().all(|(path, _)| path != "/ivr/step"),
            "uninitialized session must never request a step: {requests:?}"
        );
        assert_eq!(
            requests
                .iter()
                .filter(|(path, _)| path == "/ivr/step/start")
                .count(),
            1,
            "terminal 410 must fail immediately"
        );
        assert_eq!(requests.last().unwrap().0, "/ivr/step/end");
        assert_eq!(context.get_var(IVR_STATUS_KEY).as_deref(), Some("hangup"));
        assert!(context.get_var(IVR_LAST_ERROR_KEY).unwrap().contains("410"));
    }

    #[tokio::test]
    async fn test_step_provider_start_transport_recovers_before_first_step() {
        let server = start_mock_step_provider_with_start_failures(
            br#"{"type":"hangup"}"#,
            vec![StartFailure::Disconnect],
        );
        let provider =
            StepProvider::new(&server.url, reqwest::Client::new()).with_retry(RetryConfig {
                max_retries: 3,
                timeout_ms: 20,
                retry_delay_ms: 1,
                fallback_action: None,
            });
        let stack = MockCallStack::run(
            Box::new(StepIvrApp::with_provider(Box::new(provider))),
            "1001",
            "2000",
        );
        tokio::time::timeout(Duration::from_secs(2), stack.join())
            .await
            .expect("startup recovery must be bounded")
            .unwrap();
        let requests = server.requests.lock().unwrap();
        let paths: Vec<_> = requests.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/ivr/step/start",
                "/ivr/step/start",
                "/ivr/step",
                "/ivr/step/end"
            ]
        );
        assert_eq!(
            requests[0].1, requests[1].1,
            "retry must retain the same invocation body"
        );
        assert_eq!(requests[2].1["session_id"], requests[0].1["session_id"]);
        assert_eq!(
            requests[2].1["app_execution_id"],
            requests[0].1["app_execution_id"]
        );
    }

    #[tokio::test]
    async fn test_step_provider_start_transport_budget_never_requests_step() {
        let server = start_mock_step_provider_with_start_failures(
            br#"{"type":"hangup"}"#,
            vec![
                StartFailure::Disconnect,
                StartFailure::Disconnect,
                StartFailure::Disconnect,
            ],
        );
        let provider =
            StepProvider::new(&server.url, reqwest::Client::new()).with_retry(RetryConfig {
                max_retries: 3,
                timeout_ms: 20,
                retry_delay_ms: 1,
                fallback_action: None,
            });
        let context = make_test_context();
        let stack = MockCallStack::run_with_context(
            Box::new(StepIvrApp::with_provider(Box::new(provider))),
            context.clone(),
        );
        tokio::time::timeout(Duration::from_secs(2), finish_startup_fallback(stack))
            .await
            .expect("startup attempts must be bounded");
        assert_eq!(context.get_var(IVR_STATUS_KEY).as_deref(), Some("hangup"));
        let requests = server.requests.lock().unwrap();
        let starts: Vec<_> = requests
            .iter()
            .filter(|(path, _)| path == "/ivr/step/start")
            .collect();
        assert_eq!(
            starts.len(),
            3,
            "exactly the configured attempts must be made"
        );
        assert!(starts.iter().all(|(_, body)| body == &starts[0].1));
        assert!(!requests.iter().any(|(path, _)| path == "/ivr/step"));
        assert_eq!(requests.last().unwrap().0, "/ivr/step/end");
    }

    #[tokio::test]
    async fn test_step_provider_start_keeps_existing_initialization_budget() {
        let server = start_mock_step_provider_with_start_failures(
            br#"{"type":"hangup"}"#,
            vec![StartFailure::Delay(Duration::from_millis(200))],
        );
        let provider =
            StepProvider::new(&server.url, reqwest::Client::new()).with_retry(RetryConfig {
                timeout_ms: 100,
                ..RetryConfig::default()
            });
        let stack = MockCallStack::run(
            Box::new(StepIvrApp::with_provider(Box::new(provider))),
            "1001",
            "2000",
        );
        // Initialization has always had a 10s budget, independent of /step's timeout.
        tokio::time::timeout(Duration::from_secs(2), stack.join())
            .await
            .expect("slow initialization must still complete")
            .unwrap();
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests[0].0, "/ivr/step/start");
        assert_eq!(requests[1].0, "/ivr/step");
    }

    #[tokio::test]
    async fn test_step_provider_start_total_deadline_stops_without_step() {
        let _clock = crate::utils::test_time_lock();
        let entered = Arc::new(Notify::new());
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let handler_entered = entered.clone();
        let handler_requests = requests.clone();
        let other_requests = requests.clone();
        let app = axum::Router::new()
            .route(
                "/ivr/step/start",
                axum::routing::post(move || {
                    let entered = handler_entered.clone();
                    let requests = handler_requests.clone();
                    async move {
                        requests.lock().unwrap().push("/ivr/step/start".to_string());
                        entered.notify_one();
                        std::future::pending::<axum::http::StatusCode>().await
                    }
                }),
            )
            .fallback(axum::routing::post(move |uri: axum::http::Uri| {
                other_requests.lock().unwrap().push(uri.path().to_string());
                async { axum::Json(serde_json::json!({"type": "hangup"})) }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/ivr/step", listener.local_addr().unwrap());
        let server = crate::utils::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let provider = StepProvider::new(url, reqwest::Client::new()).with_retry(RetryConfig {
            retry_delay_ms: 1,
            ..RetryConfig::default()
        });
        let context = make_test_context();
        let stack = MockCallStack::run_with_context(
            Box::new(StepIvrApp::with_provider(Box::new(provider))),
            context.clone(),
        );
        // Bound real network admission before pausing this runtime's clock.
        tokio::time::timeout(Duration::from_secs(30), entered.notified())
            .await
            .unwrap();
        // Pause only after real network admission; advancing before it would race I/O.
        tokio::time::pause();
        let paused_at = tokio::time::Instant::now();
        // Sleep drives expired timers in order; advance() only moves the clock.
        tokio::time::sleep(Duration::from_secs(10)).await;
        // Wait for the app to publish its error rather than assuming a fixed
        // number of scheduler yields is enough. Keep simulated time fixed here.
        let wait_started = std::time::Instant::now();
        while context.get_var(IVR_LAST_ERROR_KEY).is_none() {
            assert!(
                wait_started.elapsed() < Duration::from_secs(5),
                "startup timeout did not publish an IVR error at the ten-second deadline"
            );
            tokio::task::yield_now().await;
        }
        assert!(
            context
                .get_var(IVR_LAST_ERROR_KEY)
                .unwrap()
                .contains("timed out")
        );
        // Tokio rounds timer deadlines up to the next millisecond.
        assert!(
            tokio::time::Instant::now() - paused_at
                <= Duration::from_secs(10) + Duration::from_millis(1)
        );
        tokio::time::resume();
        finish_startup_fallback(stack).await;
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            ["/ivr/step/start", "/ivr/step/end"]
        );
        server.abort();
    }

    #[tokio::test]
    async fn test_step_provider_http_contract() {
        use crate::call::app::ivr::provider::StepProvider;

        let provider = start_mock_step_provider(
            br#"{"type":"prompt","tts_text":"IVR step announcement.","interruptible":false,"ignore_prompt_dtmf":true}"#,
        );
        let step_provider = StepProvider::new(&provider.url, reqwest::Client::new());

        let session = SessionContext {
            session_id: "test-session".to_string(),
            root_session_id: None,
            app_execution_id: 2,
            caller: "1001".to_string(),
            callee: "2000".to_string(),
            direction: "inbound".to_string(),
            tenant_id: None,
            ivr_id: None,
            variables: HashMap::from([("order_id".to_string(), "order-001".to_string())]),
            sip_headers: Some(HashMap::from([(
                "X-Business-Type".to_string(),
                "34".to_string(),
            )])),
            route_name: None,
            custom_data: None,
            transferred_from: None,
        };
        step_provider.on_session_start(&session).await.unwrap();

        let ctx = ProviderContext {
            session_id: session.session_id.clone(),
            app_execution_id: session.app_execution_id,
            caller: session.caller.clone(),
            callee: session.callee.clone(),
            direction: session.direction.clone(),
            tenant_id: None,
            ivr_id: None,
            variables: HashMap::new(),
            sip_headers: None,
            event: Some(ProviderEvent::SessionStart),
            route_name: None,
            custom_data: None,
            step_start_time: None,
            step_end_time: None,
            step_duration_ms: None,
            step_index: None,
            transferred_from: None,
        };
        let prompt = step_provider.next_action(ctx).await.unwrap();
        assert!(
            matches!(prompt.action, EntryAction::Prompt { ref tts_text, interruptible: false, .. }
                if tts_text.as_deref().is_some_and(|text| text.contains("IVR step")))
        );
        assert!(prompt.ignore_prompt_dtmf);

        let ctx = ProviderContext {
            event: Some(ProviderEvent::Dtmf {
                digit: "2".to_string(),
            }),
            ..ProviderContext {
                session_id: session.session_id.clone(),
                app_execution_id: session.app_execution_id,
                caller: session.caller.clone(),
                callee: session.callee.clone(),
                direction: session.direction.clone(),
                tenant_id: None,
                ivr_id: None,
                variables: HashMap::new(),
                sip_headers: None,
                event: None,
                route_name: None,
                custom_data: None,
                step_start_time: None,
                step_end_time: None,
                step_duration_ms: None,
                step_index: None,
                transferred_from: None,
            }
        };
        let action = step_provider.next_action(ctx).await.unwrap();
        // The mock maps DTMF "2" → queue "sales", matching the documented
        // step-provider menu flow (see examples/unified_ivr_provider.py).
        assert!(
            matches!(action.action, EntryAction::Queue { ref target, .. } if target == "sales")
        );

        step_provider
            .on_session_end_context(
                &SessionEndReason {
                    reason: SessionEndTag::Normal,
                    detail: None,
                },
                &session,
            )
            .await
            .unwrap();

        let requests = provider.requests.lock().unwrap();
        let start = requests
            .iter()
            .find(|(path, _)| path == "/ivr/step/start")
            .map(|(_, body)| body)
            .expect("start request");
        assert_eq!(start["session_id"], "test-session");
        assert_eq!(start["app_execution_id"], 2);
        assert_eq!(start["variables"]["order_id"], "order-001");
        assert_eq!(start["sip_headers"]["X-Business-Type"], "34");

        let step_requests = requests
            .iter()
            .filter(|(path, _)| path == "/ivr/step")
            .map(|(_, body)| body)
            .collect::<Vec<_>>();
        assert_eq!(step_requests.len(), 2);
        assert!(
            step_requests.iter().all(|body| {
                body["session_id"] == "test-session" && body["app_execution_id"] == 2
            })
        );

        let end = requests
            .iter()
            .find(|(path, _)| path == "/ivr/step/end")
            .map(|(_, body)| body)
            .expect("end request");
        assert_eq!(end["session_id"], "test-session");
        assert_eq!(end["app_execution_id"], 2);
    }

    #[tokio::test]
    async fn runtime_stop_preserves_provider_hangup_notification() {
        use crate::call::app::ivr::provider::StepProvider;
        use crate::call::runtime::{AppFactory, AppRuntime, AppRuntimeConfig, DefaultAppRuntime};
        use crate::proxy::proxy_call::sip_session::SipSessionHandle;

        struct Factory(String);
        #[async_trait]
        impl AppFactory for Factory {
            async fn create_app(
                &self,
                _name: &str,
                _params: Option<serde_json::Value>,
                _context: &ApplicationContext,
            ) -> Result<Option<Box<dyn CallApp>>, anyhow::Error> {
                Ok(Some(Box::new(StepIvrApp::with_provider(Box::new(
                    StepProvider::new(&self.0, reqwest::Client::new()),
                )))))
            }
        }

        let mut failures = Vec::new();
        let scenarios = [
            ("caller_hangup", true),
            ("shutdown", true),
            ("text_hangup", true),
        ]
        .into_iter()
        .chain(std::iter::repeat_n(("early_hangup", false), 16));
        for (reason, ready) in scenarios {
            let server = start_mock_step_provider(
                br#"{"type":"prompt","file":"hello.wav","interruptible":false}"#,
            );
            let (tx, mut rx) = tokio::sync::mpsc::channel(64);
            let runtime = DefaultAppRuntime::new(AppRuntimeConfig {
                session_id: "test-session".into(),
                handle: SipSessionHandle::new_for_test("test-session", tx),
                context: Arc::new(make_test_context()),
            })
            .with_factory(Arc::new(Factory(server.url.clone())));
            runtime.start_app("ivr", None, false).await.unwrap();
            // Immediate cancellation exercises startup before the spawned app is polled.
            // Ready scenarios retain the real provider-start/play boundary.
            while ready {
                let command = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .expect("IVR must become ready")
                    .expect("command channel must remain open");
                if matches!(command, CallCommand::FromApplication { ref command }
                    if matches!(command.as_ref(), CallCommand::Play { .. }))
                {
                    break;
                }
            }
            let stop_reason = if reason == "text_hangup" || reason == "early_hangup" {
                "caller_hangup"
            } else {
                reason
            };
            if reason == "caller_hangup" || reason == "early_hangup" {
                runtime
                    .stop_app_with_exit_reason(
                        Some(stop_reason.into()),
                        crate::call::app::ExitReason::RemoteHangup(None),
                    )
                    .await
                    .unwrap();
            } else {
                runtime.stop_app(Some(stop_reason.into())).await.unwrap();
            }
            loop {
                let command = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .expect("IVR must exit")
                    .expect("command channel must remain open");
                if matches!(command, CallCommand::AppExited { .. }) {
                    break;
                }
            }
            let requests = server.requests.lock().unwrap();
            let ends: Vec<_> = requests
                .iter()
                .filter(|(path, _)| path == "/ivr/step/end")
                .collect();
            if reason == "early_hangup" {
                for (_, end) in &ends {
                    if end["session_id"] != "test-session" || end["app_execution_id"] != 1 {
                        failures.push(format!(
                            "startup cancellation sent an unidentified end: {end}"
                        ));
                    }
                }
            } else if reason == "text_hangup" {
                if !ends.is_empty() {
                    failures.push("public stop text must not become a user hangup".into());
                }
            } else if reason == "caller_hangup" {
                assert_eq!(
                    ends.len(),
                    1,
                    "caller BYE must finalize the provider session exactly once"
                );
                assert_eq!(ends[0].1["session_id"], "test-session");
                assert_eq!(ends[0].1["app_execution_id"], 1);
                assert_eq!(ends[0].1["reason"], "user_hangup");
            } else {
                assert!(
                    ends.is_empty(),
                    "system shutdown must retain cancellation semantics"
                );
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    // ── DTMF delivery in step-provider mode ──────────────────────────────
    //
    // DTMF delivery must preserve the current prompt's interruption contract.

    fn event_label(ev: &Option<ProviderEvent>) -> String {
        match ev {
            Some(ProviderEvent::SessionStart) => "session_start".to_string(),
            Some(ProviderEvent::AudioComplete { .. }) => "audio_complete".to_string(),
            Some(ProviderEvent::Dtmf { digit }) => format!("dtmf:{digit}"),
            Some(ProviderEvent::DtmfMenuTimeout) => "dtmf_menu_timeout".to_string(),
            Some(ProviderEvent::Error { .. }) => "error".to_string(),
            _ => "other".to_string(),
        }
    }

    /// Provider that records every event it is called with, and answers:
    /// session_start → interruptible welcome; audio_complete → non-interruptible
    /// announcement; dtmf "2" → transfer to 2001; anything else → hangup.
    struct ScriptedProvider {
        log: Arc<std::sync::Mutex<Vec<String>>>,
        ignore_prompt_dtmf: bool,
    }

    #[async_trait]
    impl ActionProvider for ScriptedProvider {
        async fn next_action(&self, ctx: ProviderContext) -> anyhow::Result<ActionNode> {
            self.log.lock().unwrap().push(event_label(&ctx.event));
            match &ctx.event {
                Some(ProviderEvent::SessionStart) => Ok(ActionNode::new(EntryAction::Prompt {
                    file: Some("welcome.wav".into()),
                    tts_text: None,
                    tts_voice: None,
                    record_name_list: None,
                    interruptible: true,
                    tts_api_url: None,

                    delay_before_ms: 0,
                    delay_after_ms: 0,
                })),
                Some(ProviderEvent::AudioComplete { .. }) => {
                    let mut node = ActionNode::new(EntryAction::Prompt {
                        file: Some("announce.wav".into()),
                        tts_text: None,
                        tts_voice: None,
                        record_name_list: None,
                        interruptible: false,
                        tts_api_url: None,

                        delay_before_ms: 0,
                        delay_after_ms: 0,
                    });
                    node.ignore_prompt_dtmf = self.ignore_prompt_dtmf;
                    Ok(node)
                }
                Some(ProviderEvent::Dtmf { digit }) if digit == "2" => {
                    Ok(ActionNode::new(EntryAction::Transfer {
                        target: "2001".into(),
                        headers: HashMap::new(),
                        params: HashMap::new(),
                        return_app: None,
                        return_target: None,
                    }))
                }
                _ => Ok(ActionNode::new(EntryAction::hangup_none())),
            }
        }

        async fn on_session_start(&self, _ctx: &SessionContext) -> anyhow::Result<()> {
            Ok(())
        }

        async fn on_session_end(
            &self,
            _reason: &SessionEndReason,
            _session_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn play_file_cmd(cmd: &CallCommand, path: &str) -> bool {
        matches!(
            cmd,
            CallCommand::Play {
                source: crate::call::domain::MediaSource::File { path: p }, ..
            } if p == path
        )
    }

    #[tokio::test]
    async fn test_step_provider_buffers_dtmf_by_default_during_non_interruptible_prompt() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = StepIvrApp::with_provider(Box::new(ScriptedProvider {
            log: log.clone(),
            ignore_prompt_dtmf: false,
        }));
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(500, "play-welcome", |c| play_file_cmd(c, "welcome.wav"))
            .await;
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(500, "play-announce", |c| play_file_cmd(c, "announce.wav"))
            .await;

        stack.dtmf("2");
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(
                500,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let log = log.lock().unwrap();
        assert_eq!(
            log.as_slice(),
            ["session_start", "audio_complete", "dtmf:2"]
        );
    }

    #[tokio::test]
    async fn test_step_provider_ignores_dtmf_during_non_interruptible_prompt() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = StepIvrApp::with_provider(Box::new(ScriptedProvider {
            log: log.clone(),
            ignore_prompt_dtmf: true,
        }));
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(500, "play-welcome", |c| play_file_cmd(c, "welcome.wav"))
            .await;

        // welcome (interruptible) completes → announcement (non-interruptible).
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(500, "play-announce", |c| play_file_cmd(c, "announce.wav"))
            .await;

        // Press 2 during the non-interruptible announcement. The announcement
        // must finish naturally without forwarding the digit to the provider.
        stack.dtmf("2");

        // Announcement completion remains an audio_complete event, so the
        // provider returns its next announcement instead of the DTMF transfer.
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(500, "play-next-announce", |c| {
                play_file_cmd(c, "announce.wav")
            })
            .await;

        let log = log.lock().unwrap();
        assert_eq!(
            log.as_slice(),
            ["session_start", "audio_complete", "audio_complete"]
        );
    }

    #[tokio::test]
    async fn test_step_provider_barges_in_interruptible_prompt() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = StepIvrApp::with_provider(Box::new(ScriptedProvider {
            log: log.clone(),
            ignore_prompt_dtmf: false,
        }));
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(500, "play-welcome", |c| play_file_cmd(c, "welcome.wav"))
            .await;

        // Press 2 during the interruptible welcome → immediate barge-in.
        stack.dtmf("2");
        stack
            .assert_cmd(500, "stop", |c| {
                matches!(c, CallCommand::StopPlayback { .. })
            })
            .await;
        stack
            .assert_cmd(
                500,
                "transfer",
                |c| matches!(c, CallCommand::Transfer { target, .. } if target == "2001"),
            )
            .await;

        let log = log.lock().unwrap();
        assert!(
            log.iter().any(|e| e == "dtmf:2"),
            "provider never received dtmf:2 — got {log:?}"
        );
    }

    // ── Runaway-loop guard ────────────────────────────────────────────────

    /// Provider that answers every event with the same interruptible prompt,
    /// simulating a broken/looping provider that never terminates.
    struct LoopingProvider;

    #[async_trait]
    impl ActionProvider for LoopingProvider {
        async fn next_action(&self, _ctx: ProviderContext) -> anyhow::Result<ActionNode> {
            Ok(ActionNode::new(EntryAction::Prompt {
                file: Some("menu.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: true,
                tts_api_url: None,

                delay_before_ms: 0,
                delay_after_ms: 0,
            }))
        }

        async fn on_session_start(&self, _ctx: &SessionContext) -> anyhow::Result<()> {
            Ok(())
        }

        async fn on_session_end(
            &self,
            _reason: &SessionEndReason,
            _session_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_step_provider_runaway_loop_guard_hangs_up() {
        let app = StepIvrApp::with_provider(Box::new(LoopingProvider)).with_max_repeat_prompts(2);
        let mut stack = MockCallStack::run(Box::new(app), "1001", "2000");

        stack
            .assert_cmd(2000, "accept", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(500, "play-menu", |c| play_file_cmd(c, "menu.wav"))
            .await;

        // Cycle 1..2: no input → still re-offered by the provider.
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(500, "play-menu-2", |c| play_file_cmd(c, "menu.wav"))
            .await;
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(500, "play-menu-3", |c| play_file_cmd(c, "menu.wav"))
            .await;

        // Cycle 3: probe with DtmfMenuTimeout; a looping provider ignores it.
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(500, "play-menu-4", |c| play_file_cmd(c, "menu.wav"))
            .await;

        // Cycle 4: probe already ignored → hang up.
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(500, "hangup", |c| matches!(c, CallCommand::Hangup { .. }))
            .await;
    }

    struct FailRecoveryProvider {
        fail_called: Arc<std::sync::Mutex<u32>>,
    }

    #[async_trait]
    impl ActionProvider for FailRecoveryProvider {
        async fn next_action(&self, _ctx: ProviderContext) -> anyhow::Result<ActionNode> {
            Ok(ActionNode::new(EntryAction::Prompt {
                file: Some("welcome.wav".into()),
                tts_text: None,
                tts_voice: None,
                record_name_list: None,
                interruptible: false,
                tts_api_url: None,

                delay_before_ms: 0,
                delay_after_ms: 0,
            }))
        }

        async fn fail_action(&self, ctx: ProviderContext) -> anyhow::Result<ActionNode> {
            *self.fail_called.lock().unwrap() += 1;
            assert!(
                matches!(ctx.event, Some(ProviderEvent::Fail { .. })),
                "fail_action must receive Fail event"
            );
            Ok(ActionNode::new(EntryAction::Hangup {
                prompt: Some("sounds/recovered.wav".into()),
                prompt_text: None,
                prompt_voice: None,

                delay_before_ms: 0,
                delay_after_ms: 0,
            }))
        }
    }

    #[tokio::test]
    async fn test_execute_failure_calls_fail_then_continues() {
        let fail_called = Arc::new(std::sync::Mutex::new(0u32));
        let mut app = StepIvrApp::with_provider(Box::new(FailRecoveryProvider {
            fail_called: fail_called.clone(),
        }));
        app.sess.variables.insert("session_id".into(), "s1".into());
        app.sess.variables.insert("caller".into(), "1001".into());
        app.sess.variables.insert("callee".into(), "4000".into());

        let node = app
            .recover_from_execute_failure(anyhow::anyhow!("transfer start failed"))
            .await
            .expect("fail recovery");
        assert_eq!(*fail_called.lock().unwrap(), 1);
        match node.action {
            EntryAction::Hangup {
                prompt: Some(p), ..
            } => assert_eq!(p, "sounds/recovered.wav"),
            other => panic!("expected recovered hangup, got {other:?}"),
        }
    }

    struct FailThenEscalateProvider;

    #[async_trait]
    impl ActionProvider for FailThenEscalateProvider {
        async fn next_action(&self, _ctx: ProviderContext) -> anyhow::Result<ActionNode> {
            Err(anyhow::anyhow!("step unreachable"))
        }

        async fn fail_action(&self, _ctx: ProviderContext) -> anyhow::Result<ActionNode> {
            Err(anyhow::anyhow!("fail unreachable"))
        }
    }

    #[tokio::test]
    async fn test_step_fail_with_ivr_fallback_jumps_to_target() {
        let fb = Arc::new(crate::config::IvrFallbackConfig {
            default: Some("default_ivr".into()),
            rules: vec![crate::config::IvrFallbackRule {
                name: Some("vip".into()),
                priority: 10,
                match_conditions: crate::proxy::routing::MatchConditions {
                    from_user: Some("1001".into()),
                    ..Default::default()
                },
                target: "builtin_vip".into(),
            }],
        });
        let mut app = StepIvrApp::with_provider(Box::new(FailThenEscalateProvider))
            .with_ivr_fallback(Some(fb));
        app.sess.variables.insert("session_id".into(), "s1".into());
        app.sess.variables.insert("caller".into(), "1001".into());
        app.sess.variables.insert("callee".into(), "4000".into());

        let node = app
            .request_next(Some(ProviderEvent::SessionStart))
            .await
            .expect("fallback node");
        match node.action {
            EntryAction::Transfer { target, params, .. } => {
                assert_eq!(target, "ivr:builtin_vip");
                assert_eq!(
                    params
                        .get(crate::call::app::ivr::fallback::IVR_FALLBACK_USED_KEY)
                        .map(String::as_str),
                    Some("1")
                );
            }
            other => panic!("expected direct IVR fallback, got {other:?}"),
        }
        assert!(app.fallback_already_used());
    }

    #[tokio::test]
    async fn test_ivr_fallback_uses_default_when_no_rule() {
        let fb = Arc::new(crate::config::IvrFallbackConfig {
            default: Some("default_ivr".into()),
            rules: vec![crate::config::IvrFallbackRule {
                name: Some("vip".into()),
                priority: 10,
                match_conditions: crate::proxy::routing::MatchConditions {
                    from_user: Some("^9".into()),
                    ..Default::default()
                },
                target: "vip_ivr".into(),
            }],
        });
        let mut app = StepIvrApp::with_provider(Box::new(FailThenEscalateProvider))
            .with_ivr_fallback(Some(fb));
        app.sess.variables.insert("caller".into(), "1001".into());
        app.sess.variables.insert("callee".into(), "4000".into());

        let node = app.enter_ivr_fallback_node("step:test");
        match node.action {
            EntryAction::Transfer { target, .. } => assert_eq!(target, "ivr:default_ivr"),
            other => panic!("expected default direct IVR transfer, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_ivr_fallback_rejected_when_already_used() {
        let fb = Arc::new(crate::config::IvrFallbackConfig {
            default: Some("default_ivr".into()),
            rules: vec![],
        });
        let mut app = StepIvrApp::with_provider(Box::new(FailThenEscalateProvider))
            .with_ivr_fallback(Some(fb));
        app.mark_fallback_used();
        let node = app.enter_ivr_fallback_node("again");
        match node.action {
            EntryAction::Prompt { file: Some(f), .. } => assert_eq!(f, "sounds/error.wav"),
            other => panic!("expected error hangup chain, got {other:?}"),
        }
    }

    // ── Re-entry loop guard ──────────────────────────────────────────────────

    fn reentry_app(name: &str, max_restarts: u32) -> StepIvrApp {
        StepIvrApp::with_provider(Box::new(MockProvider::new(vec![])))
            .with_name(name)
            .with_max_flow_restarts(max_restarts)
    }

    #[tokio::test]
    async fn test_step_ivr_reentry_guard_triggers_after_threshold() {
        let ctx = make_test_context();
        let mut app = reentry_app("main", 3);
        for cycle in 1..=3 {
            assert!(
                app.check_reentry_loop(&ctx, false).is_none(),
                "entry {cycle} within the threshold must pass"
            );
        }
        let node = app
            .check_reentry_loop(&ctx, false)
            .expect("entry beyond the threshold must trigger the guard");
        // No ivr_fallback configured → error-tone + hangup chain.
        match node.action {
            EntryAction::Prompt { file: Some(f), .. } => assert_eq!(f, "sounds/error.wav"),
            other => panic!("expected error-tone hangup chain, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_step_ivr_reentry_guard_resets_outside_window() {
        let ctx = make_test_context();
        let mut app = reentry_app("main", 3);
        for _ in 0..3 {
            assert!(app.check_reentry_loop(&ctx, false).is_none());
        }
        // Backdate the last entry beyond the window — the next entry is a
        // fresh, legitimate one (counter resets to 1).
        let backdated = serde_json::json!({
            "main": {
                "count": 3,
                "ts": (chrono::Utc::now() - chrono::Duration::seconds(120)).to_rfc3339(),
            }
        });
        ctx.session_vars
            .insert(IVR_REENTRY_STATE_KEY.to_string(), backdated.to_string());
        assert!(
            app.check_reentry_loop(&ctx, false).is_none(),
            "an entry outside the window must reset the counter"
        );
        assert!(app.check_reentry_loop(&ctx, false).is_none());
        assert!(app.check_reentry_loop(&ctx, false).is_none());
        assert!(
            app.check_reentry_loop(&ctx, false).is_some(),
            "guard must trigger again after another run of in-window entries"
        );
    }

    #[tokio::test]
    async fn test_step_ivr_reentry_guard_counts_per_ivr_identity() {
        let ctx = make_test_context();
        let mut a = reentry_app("ivr-a", 3);
        let mut b = reentry_app("ivr-b", 3);
        for _ in 0..3 {
            assert!(a.check_reentry_loop(&ctx, false).is_none());
        }
        // A different flow is not affected by ivr-a's counter.
        assert!(b.check_reentry_loop(&ctx, false).is_none());
        assert!(
            a.check_reentry_loop(&ctx, false).is_some(),
            "ivr-a must trigger on its own threshold breach"
        );
    }

    #[tokio::test]
    async fn test_step_ivr_reentry_guard_disabled_with_zero() {
        let ctx = make_test_context();
        let mut app = reentry_app("main", 0);
        for _ in 0..10 {
            assert!(
                app.check_reentry_loop(&ctx, false).is_none(),
                "max_flow_restarts=0 must disable the guard"
            );
        }
        assert!(ctx.session_vars.get(IVR_REENTRY_STATE_KEY).is_none());
    }

    #[tokio::test]
    async fn test_step_ivr_reentry_guard_cleared_by_dtmf() {
        let ctx = make_test_context();
        let mut app = reentry_app("main", 3);
        assert!(app.check_reentry_loop(&ctx, false).is_none());
        assert!(app.check_reentry_loop(&ctx, false).is_none());
        // Real caller input proves the flow is progressing — the guard resets.
        app.clear_reentry_state(&ctx);
        assert!(ctx.session_vars.get(IVR_REENTRY_STATE_KEY).is_none());
        assert!(app.check_reentry_loop(&ctx, false).is_none());
    }

    #[tokio::test]
    async fn test_step_ivr_reentry_guard_diverts_to_ivr_fallback_once() {
        let ctx = make_test_context();
        let mk_fb = || {
            Arc::new(crate::config::IvrFallbackConfig {
                default: Some("default_ivr".into()),
                rules: vec![],
            })
        };
        let mut app = StepIvrApp::with_provider(Box::new(MockProvider::new(vec![])))
            .with_name("main")
            .with_max_flow_restarts(1)
            .with_ivr_fallback(Some(mk_fb()));
        // on_enter shares the session-vars map with the app instance.
        app.runtime_vars = Some(ctx.session_vars.clone());

        assert!(app.check_reentry_loop(&ctx, false).is_none());
        let node = app
            .check_reentry_loop(&ctx, false)
            .expect("entry beyond the threshold must trigger the guard");
        match node.action {
            EntryAction::Transfer { target, .. } => assert_eq!(target, "ivr:default_ivr"),
            other => panic!("expected direct IVR fallback transfer, got {other:?}"),
        }

        // One-shot: the NEXT restart's guard sees the fallback marker (shared
        // via session vars) and hangs up instead of transferring again.
        let mut restart = StepIvrApp::with_provider(Box::new(MockProvider::new(vec![])))
            .with_name("main")
            .with_max_flow_restarts(1)
            .with_ivr_fallback(Some(mk_fb()));
        restart.runtime_vars = Some(ctx.session_vars.clone());
        let node = restart
            .check_reentry_loop(&ctx, false)
            .expect("guard must trigger again after the restart");
        match node.action {
            EntryAction::Prompt { file: Some(f), .. } => assert_eq!(f, "sounds/error.wav"),
            other => {
                panic!("expected error-tone hangup chain after one-shot fallback, got {other:?}")
            }
        }
    }

    #[tokio::test]
    async fn test_step_ivr_reentry_state_not_forwarded_to_provider() {
        let ctx = make_test_context();

        // Cycle 1 writes the guard state into shared session vars.
        {
            let provider = Arc::new(MockProvider::new(vec![ActionNode::new(EntryAction::Exit)]));
            let app = StepIvrApp::with_provider(Box::new(MockProviderHandle(provider.clone())))
                .with_name("loop-ivr")
                .with_max_flow_restarts(5);
            let mut stack = MockCallStack::run_with_context(Box::new(app), ctx.clone());
            stack
                .assert_cmd(2000, "answer", |c| matches!(c, CallCommand::Answer { .. }))
                .await;
            stack.join().await.unwrap();
        }
        assert!(
            ctx.session_vars.contains_key(IVR_REENTRY_STATE_KEY),
            "guard state must persist in shared session vars"
        );

        // Cycle 2 must NOT leak the guard state into ProviderContext.variables.
        let provider = Arc::new(MockProvider::new(vec![ActionNode::new(EntryAction::Exit)]));
        let app = StepIvrApp::with_provider(Box::new(MockProviderHandle(provider.clone())))
            .with_name("loop-ivr")
            .with_max_flow_restarts(5);
        let mut stack = MockCallStack::run_with_context(Box::new(app), ctx.clone());
        stack
            .assert_cmd(2000, "answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack.join().await.unwrap();

        let contexts = provider.contexts.lock().unwrap();
        assert!(!contexts.is_empty(), "cycle 2 must have called /step");
        for ctx in contexts.iter() {
            assert!(
                !ctx.variables.contains_key(IVR_REENTRY_STATE_KEY),
                "guard bookkeeping must never reach the provider payload"
            );
        }
    }

    /// The reported bug: a provider flow whose last node never terminates the
    /// call (`exit` here — same class as queue/transfer back into this IVR)
    /// makes the session restart the IVR forever. Each restart is a fresh
    /// start→step→end cycle. The guard must break the cycle on the entry
    /// after the threshold WITHOUT reaching the provider.
    #[tokio::test]
    async fn test_step_ivr_reentry_loop_hangs_up_without_provider_start() {
        let ctx = make_test_context();

        // Cycles 1-3: each restart runs a full flow (start → step → exit/end).
        for cycle in 1..=3 {
            let provider = Arc::new(MockProvider::new(vec![ActionNode::new(EntryAction::Exit)]));
            let app = StepIvrApp::with_provider(Box::new(MockProviderHandle(provider.clone())))
                .with_name("loop-ivr")
                .with_max_flow_restarts(3);
            let mut stack = MockCallStack::run_with_context(Box::new(app), ctx.clone());
            stack
                .assert_cmd(2000, "answer", |c| matches!(c, CallCommand::Answer { .. }))
                .await;
            stack.join().await.expect("cycle must complete cleanly");
            assert!(
                *provider.start_called.lock().unwrap(),
                "cycle {cycle} must reach /start"
            );
        }

        // Cycle 4: the guard fires BEFORE /start — error tone + hangup.
        let provider = Arc::new(MockProvider::new(vec![]));
        let app = StepIvrApp::with_provider(Box::new(MockProviderHandle(provider.clone())))
            .with_name("loop-ivr")
            .with_max_flow_restarts(3);
        let mut stack = MockCallStack::run_with_context(Box::new(app), ctx.clone());
        stack
            .assert_cmd(2000, "answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .assert_cmd(2000, "error-tone", |c| play_file_cmd(c, "sounds/error.wav"))
            .await;
        stack.audio_complete("ivr_prompt");
        stack
            .assert_cmd(2000, "hangup", |c| matches!(c, CallCommand::Hangup { .. }))
            .await;
        stack.join().await.unwrap();
        assert!(
            !*provider.start_called.lock().unwrap(),
            "guard must block the provider /start on the looping entry"
        );
        assert!(
            provider.contexts.lock().unwrap().is_empty(),
            "guard must also block the first /step"
        );
    }

    /// Regression for the c32571e0 guard misfiring on the per-node bridge
    /// progression: each node's resumable bridge hand-off returns to the app
    /// and re-enters the IVR with `ivr_resumed=1`, so the NEXT node is served
    /// on a fresh /start. Every resumed entry serves a DIFFERENT node — flow
    /// progress, never a restart — so with `max_flow_restarts=3` the guard
    /// must stay silent across all 6 nodes (entry → prompt_tts →
    /// prompt_ttsbreak → prompt_tts_api → menu_tts → syshangup) instead of
    /// silently killing the call at node 4.
    #[tokio::test]
    async fn test_step_ivr_reentry_guard_allows_resumed_node_progression() {
        let ctx = make_test_context();
        let nodes = [
            "entry",
            "prompt_tts",
            "prompt_ttsbreak",
            "prompt_tts_api",
            "menu_tts",
            "syshangup",
        ];
        for (i, step_id) in nodes.iter().enumerate() {
            let mut node = ActionNode::new(EntryAction::Exit);
            node.step_id = Some((*step_id).to_string());
            let provider = Arc::new(MockProvider::new(vec![node]));
            let mut app = StepIvrApp::with_provider(Box::new(MockProviderHandle(provider.clone())))
                .with_name("main")
                .with_max_flow_restarts(3);
            if i > 0 {
                // Bridge disconnect → return-app re-entry marks the flow as
                // resumed (`ivr_resumed=1`), the per-node progression path.
                app = app.with_ivr_params(serde_json::json!({ "ivr_resumed": "1" }));
            }
            let mut stack = MockCallStack::run_with_context(Box::new(app), ctx.clone());
            stack
                .assert_cmd(2000, "answer", |c| matches!(c, CallCommand::Answer { .. }))
                .await;
            stack.join().await.expect("cycle must complete cleanly");
            assert!(
                *provider.start_called.lock().unwrap(),
                "node {step_id} (cycle {}) must reach /start — node progress must never trip the guard",
                i + 1
            );
        }
    }

    /// The guard's original target stays protected under resumed entries: a
    /// provider serving the SAME node again on every bridge/queue return
    /// (stateless flow, no DTMF) is a real loop. Cycles 2-3 pass (within the
    /// threshold); on cycle 4 the repeated-node count passes 3 and the call
    /// is diverted — the node itself never executes.
    #[tokio::test]
    async fn test_step_ivr_reentry_guard_blocks_resumed_same_node_loop() {
        let ctx = make_test_context();

        // Cycle 1 (fresh entry): the flow serves node "q", which hands the
        // call to a queue that later returns to this IVR.
        {
            let mut node = ActionNode::new(EntryAction::Exit);
            node.step_id = Some("q".into());
            let provider = Arc::new(MockProvider::new(vec![node]));
            let app = StepIvrApp::with_provider(Box::new(MockProviderHandle(provider.clone())))
                .with_name("main")
                .with_max_flow_restarts(3);
            let mut stack = MockCallStack::run_with_context(Box::new(app), ctx.clone());
            stack
                .assert_cmd(2000, "answer", |c| matches!(c, CallCommand::Answer { .. }))
                .await;
            stack.join().await.unwrap();
        }

        // Cycles 2-4 (resumed entries): the provider serves "q" again.
        for cycle in 2..=4 {
            let mut node = ActionNode::new(EntryAction::Exit);
            node.step_id = Some("q".into());
            let provider = Arc::new(MockProvider::new(vec![node]));
            let app = StepIvrApp::with_provider(Box::new(MockProviderHandle(provider.clone())))
                .with_name("main")
                .with_max_flow_restarts(3)
                .with_ivr_params(serde_json::json!({ "ivr_resumed": "1" }));
            let mut stack = MockCallStack::run_with_context(Box::new(app), ctx.clone());
            stack
                .assert_cmd(2000, "answer", |c| matches!(c, CallCommand::Answer { .. }))
                .await;
            if cycle < 4 {
                stack
                    .join()
                    .await
                    .expect("repeated-node cycle within the threshold must complete");
            } else {
                // Repeated-node count passes the threshold → divert: error
                // tone + hangup, the looping node is never executed.
                stack
                    .assert_cmd(2000, "error-tone", |c| play_file_cmd(c, "sounds/error.wav"))
                    .await;
                stack.audio_complete("ivr_prompt");
                stack
                    .assert_cmd(2000, "hangup", |c| matches!(c, CallCommand::Hangup { .. }))
                    .await;
                stack.join().await.unwrap();
                assert!(
                    *provider.start_called.lock().unwrap(),
                    "the post-`/step` phase diverts after the provider round-trip"
                );
            }
        }
    }

    /// Buffered bridge DTMF (resume path) is real caller input: it must clear
    /// the guard in `on_enter` BEFORE the pre-`/start` check, or a
    /// loop-tainted counter would divert a legitimate resume with digits.
    #[tokio::test]
    async fn test_step_ivr_reentry_guard_cleared_by_buffered_bridge_digits() {
        let ctx = make_test_context();
        // Taint the counter past the threshold.
        let tainted = serde_json::json!({
            "main": { "count": 9, "ts": chrono::Utc::now().to_rfc3339() }
        });
        ctx.session_vars
            .insert(IVR_REENTRY_STATE_KEY.to_string(), tainted.to_string());

        let provider = Arc::new(MockProvider::new(vec![ActionNode::new(EntryAction::Exit)]));
        let app = StepIvrApp::with_provider(Box::new(MockProviderHandle(provider.clone())))
            .with_name("main")
            .with_max_flow_restarts(3)
            .with_ivr_params(serde_json::json!({
                "ivr_resumed": "1",
                "bridge_dtmf_digits": "5",
            }));
        let mut stack = MockCallStack::run_with_context(Box::new(app), ctx.clone());
        stack
            .assert_cmd(2000, "answer", |c| matches!(c, CallCommand::Answer { .. }))
            .await;
        stack
            .join()
            .await
            .expect("real caller input must clear the guard — the resume must run");
        assert!(
            *provider.start_called.lock().unwrap(),
            "must reach /start — buffered digits prove progress"
        );
    }
}
