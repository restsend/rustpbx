//! # Call Application Framework
//!
//! A unified framework for building telephony applications (Voicemail, IVR,
//! Conference, Queue, Fax, etc.) on top of the RustPBX proxy call layer.
//!
//! ## Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────┐
//! │ Application Layer                                    │
//! │  VoicemailApp │ IvrApp │ ConferenceApp │ CustomApp  │
//! │                    ↑ implements CallApp trait         │
//! └─────────────────────────────────────────────────────┘
//!                          ▲
//! ┌─────────────────────────────────────────────────────┐
//! │ Call Application Framework                           │
//! │  CallController ─ high-level call control API        │
//! │  ApplicationContext ─ shared resources                │
//! │  AppEventLoop ─ event dispatch loop                   │
//! └─────────────────────────────────────────────────────┘
//!                          ▲ sends CallCommand
//! ┌─────────────────────────────────────────────────────┐
//! │ Proxy Call Layer                                     │
//! │  SipSession │ MediaBridge │ rustpbx-media            │
//! └─────────────────────────────────────────────────────┘
//! ```
//!
//! ## Quick Start
//!
//! ```rust,ignore
//! use rustpbx::call::app::*;
//! use async_trait::async_trait;
//!
//! struct MyApp {
//!     state: MyState,
//! }
//!
//! #[async_trait]
//! impl CallApp for MyApp {
//!     fn app_type(&self) -> CallAppType { CallAppType::Custom }
//!     fn name(&self) -> &str { "my-app" }
//!
//!     async fn on_enter(
//!         &mut self,
//!         ctrl: &mut CallController,
//!         ctx: &ApplicationContext,
//!     ) -> anyhow::Result<AppAction> {
//!         ctrl.answer().await?;
//!         ctrl.play_audio("sounds/welcome.wav", false).await?;
//!         Ok(AppAction::Continue)
//!     }
//!
//!     async fn on_dtmf(
//!         &mut self, digit: String,
//!         ctrl: &mut CallController,
//!         ctx: &ApplicationContext,
//!     ) -> anyhow::Result<AppAction> {
//!         match digit.as_str() {
//!             "1" => Ok(AppAction::Transfer("sip:sales@local".to_string())),
//!             "#" => Ok(AppAction::Hangup { reason: None, code: None }),
//!             _   => Ok(AppAction::Continue),
//!         }
//!     }
//! }
//! ```
//!
//! ## Lifecycle
//!
//! 1. Call is routed to an application via `RouteResult::Application`
//! 2. `AppEventLoop` calls `on_enter()` — the app answers and starts its flow
//! 3. Events (DTMF, audio complete, recording complete, timeout) are dispatched
//!    to the corresponding `on_*` handler
//! 4. Each handler returns an `AppAction` directing the loop what to do next
//! 5. When `AppAction::Exit` or `AppAction::Hangup` is returned, `on_exit()` is called

use crate::call::domain::TransferOutcome;
use crate::callrecord::CallRecordHangupReason;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::Duration;

mod app_context;
mod controller;
mod event_loop;

pub mod agent_registry;
pub mod conference;
pub mod error_catalog;
pub mod ivr;
pub mod ivr_config;
pub mod queue;
pub mod realtime;
pub mod rwi;
pub mod voicemail;

/// Test helpers: build a mock call stack without a real SIP session.
/// Only compiled in test builds.
#[cfg(test)]
pub mod testing;

#[cfg(test)]
mod app_test;

#[cfg(test)]
mod ivr_test;

#[cfg(test)]
pub(crate) mod queue_test;

#[cfg(test)]
mod queue_recovery_test;

pub use app_context::{
    AppInvocationContext, AppRouteContext, ApplicationContext, CallInfo, PendingQueuePlan,
    QueueOverflowOverrides, extract_sip_headers, is_sip_transport_header, merge_sip_headers,
    sip_headers_from,
};
pub use controller::{
    CallController, ControllerEvent, DtmfCollectConfig, HangupDuringCollection, PlaybackToken,
    RecordingInfo,
};
pub use event_loop::AppEventLoop;
pub use queue::{QueueDiagnosticRequest, QueueDispatchDiagnostic};

// ─── CallApp Trait ──────────────────────────────────────────────────────────

/// The type of call application.
///
/// Used for logging, metrics, and routing decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallAppType {
    Voicemail,
    Ivr,
    Conference,
    Queue,
    /// Realtime (AI voice) WebSocket bridge.
    Realtime,
    Custom,
}

impl fmt::Display for CallAppType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallAppType::Voicemail => write!(f, "voicemail"),
            CallAppType::Ivr => write!(f, "ivr"),
            CallAppType::Conference => write!(f, "conference"),
            CallAppType::Queue => write!(f, "queue"),
            CallAppType::Realtime => write!(f, "realtime"),
            CallAppType::Custom => write!(f, "custom"),
        }
    }
}

/// Action returned by [`CallApp`] event handlers to control the event loop.
///
/// # Examples
///
/// ```rust,ignore
/// // Continue waiting for next event
/// Ok(AppAction::Continue)
///
/// // Exit the app cleanly, proceeding to next route stage
/// Ok(AppAction::Exit)
///
/// // Hang up the call
/// Ok(AppAction::Hangup { reason: None, code: None })
///
/// // Transfer to another destination
/// Ok(AppAction::Transfer("sip:1002@local".to_string()))
///
/// // Chain to another application (e.g., IVR → Voicemail)
/// Ok(AppAction::Chain(Box::new(VoicemailApp::new("1001"))))
/// ```
#[derive(Debug)]
pub enum AppAction {
    /// Continue the event loop, waiting for the next event.
    Continue,

    /// Exit the application gracefully.
    Exit,

    /// Transfer the call to the given SIP URI string.
    Transfer(String),

    /// Chain to another CallApp (the current app exits, the next starts).
    Chain(Box<dyn CallApp>),

    /// Hang up the call.
    Hangup {
        reason: Option<CallRecordHangupReason>,
        /// Optional SIP status code to send (e.g. 486, 603). None → 200.
        code: Option<u16>,
    },

    /// Sleep for a duration, then re-enter the application.
    Sleep(Duration),
}

/// Reason for application exit, passed to [`CallApp::on_exit`].
#[derive(Debug, Clone)]
pub enum ExitReason {
    /// Normal completion — app returned `AppAction::Exit`.
    Normal,
    /// Local hangup — app returned `AppAction::Hangup`.
    Hangup,
    /// Remote party hung up.
    RemoteHangup(Option<CallRecordHangupReason>),
    /// Transferred to another destination.
    Transferred,
    /// Chained to another application.
    Chained,
    /// Cancelled by system (e.g., shutdown).
    Cancelled,
    /// Error during execution.
    Error(String),
}

impl fmt::Display for ExitReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExitReason::Normal => write!(f, "normal"),
            ExitReason::Hangup => write!(f, "hangup"),
            ExitReason::RemoteHangup(r) => write!(f, "remote_hangup({:?})", r),
            ExitReason::Transferred => write!(f, "transferred"),
            ExitReason::Chained => write!(f, "chained"),
            ExitReason::Cancelled => write!(f, "cancelled"),
            ExitReason::Error(e) => write!(f, "error: {}", e),
        }
    }
}

/// A lifecycle cause the runtime recorded before cancelling an invocation:
/// the exit reason plus the business time it happened (the caller's BYE
/// instant for a hangup). `occurred_at` lets terminal events report WHEN the
/// fact happened instead of when the cleanup got around to emitting them
/// (vendor review 2026-12-28: a late-stamped abandonment lost the downstream
/// routing-point terminal).
#[derive(Debug, Clone)]
pub struct ExitCause {
    pub reason: ExitReason,
    pub occurred_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl ExitCause {
    /// A cause without a business time (plain app-driven exits).
    pub fn nowless(reason: ExitReason) -> Self {
        Self {
            reason,
            occurred_at: None,
        }
    }
}

/// External events that can be delivered to a [`CallApp`].
///
/// These are events originating from outside the call session itself,
/// such as HTTP callbacks, timer events, or conference state changes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppEvent {
    /// A transfer retained by this application reached a terminal outcome.
    TransferResult { outcome: TransferOutcome },
    /// Custom event with arbitrary JSON data
    Custom {
        name: String,
        data: serde_json::Value,
    },
}

/// The core trait that all call applications must implement.
///
/// Each method receives a mutable reference to [`CallController`] for
/// call-control operations, and an [`ApplicationContext`] for shared
/// resources (database, storage, config). See the module docs for a
/// complete example.
///
/// # Event Handlers
///
/// | Method | Triggered When |
/// |--------|---------------|
/// | `on_enter` | Call is routed to this app |
/// | `on_dtmf` | DTMF digit received from caller |
/// | `on_audio_complete` | Audio playback finished |
/// | `on_record_complete` | Recording finished |
/// | `on_external_event` | External event (HTTP, conference, custom) |
/// | `on_timeout` | A named timeout expired |
/// | `on_exit` | App is exiting (cleanup) |
#[async_trait]
pub trait CallApp: Send + Sync {
    async fn on_queue_diagnostic(
        &mut self,
        request: &QueueDiagnosticRequest,
        _controller: &mut CallController,
    ) -> anyhow::Result<AppAction> {
        request.respond(Err("not_queue".into()));
        Ok(AppAction::Continue)
    }

    /// Returns the application type identifier.
    fn app_type(&self) -> CallAppType;

    /// Returns the application name (used in logs and metrics).
    fn name(&self) -> &str;

    /// Called when the call is first routed to this application.
    ///
    /// Typical actions: answer the call, play a greeting, start recording.
    async fn on_enter(
        &mut self,
        controller: &mut CallController,
        context: &ApplicationContext,
    ) -> anyhow::Result<AppAction>;

    /// Called when a DTMF digit is received from the caller.
    ///
    /// The `digit` parameter is a single character: `0`-`9`, `*`, `#`, `A`-`D`.
    async fn on_dtmf(
        &mut self,
        digit: String,
        controller: &mut CallController,
        context: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        let _ = (digit, controller, context);
        Ok(AppAction::Continue)
    }

    /// Called when an audio playback completes.
    async fn on_audio_complete(
        &mut self,
        track_id: String,
        controller: &mut CallController,
        context: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        let _ = (track_id, controller, context);
        Ok(AppAction::Continue)
    }

    /// Called when a recording completes (by max duration, silence, or DTMF stop).
    async fn on_record_complete(
        &mut self,
        info: RecordingInfo,
        controller: &mut CallController,
        context: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        let _ = (info, controller, context);
        Ok(AppAction::Continue)
    }

    /// Called when an external event is received (HTTP callback, conference event, etc.).
    async fn on_external_event(
        &mut self,
        event: AppEvent,
        controller: &mut CallController,
        context: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        let _ = (event, controller, context);
        Ok(AppAction::Continue)
    }

    /// Called when a named timeout expires.
    async fn on_timeout(
        &mut self,
        timeout_id: String,
        controller: &mut CallController,
        context: &ApplicationContext,
    ) -> anyhow::Result<AppAction> {
        let _ = (timeout_id, controller, context);
        Ok(AppAction::Continue)
    }

    /// Called when the application exits. Use for cleanup.
    async fn on_exit(&mut self, reason: ExitReason) -> anyhow::Result<()> {
        let _ = reason;
        Ok(())
    }

    /// `on_exit` together with the BUSINESS TIME of the lifecycle cause —
    /// the instant the cause happened (a caller's BYE for `RemoteHangup`),
    /// as recorded by the runtime before cancelling. Apps that emit terminal
    /// events stamp them with it (see [`crate::rwi::RwiGateway::broadcast_at`])
    /// so a terminal emitted after a slow cleanup still carries when the
    /// fact happened. `None` when no cause was recorded (plain exits, bare
    /// errors). Defaults to [`Self::on_exit`].
    async fn on_exit_at(
        &mut self,
        reason: ExitReason,
        occurred_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> anyhow::Result<()> {
        let _ = occurred_at;
        self.on_exit(reason).await
    }
}

impl fmt::Debug for dyn CallApp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallApp")
            .field("type", &self.app_type())
            .field("name", &self.name())
            .finish()
    }
}
