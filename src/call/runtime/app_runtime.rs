//! AppRuntime - Abstract application runtime interface
//!
//! This module provides the `AppRuntime` trait that abstracts the application
//! lifecycle management (IVR, Voicemail, Queue, etc.) from the session layer.

use async_trait::async_trait;

/// Application runtime error types
#[derive(Debug, thiserror::Error)]
pub enum AppRuntimeError {
    #[error("application not running")]
    NotRunning,

    #[error("application already running: {0}")]
    AlreadyRunning(String),

    #[error("unknown application: {0}")]
    UnknownApp(String),

    /// Application is known but could not start because of a configuration
    /// problem (e.g. a missing or parse-invalid IVR config file). Carries the
    /// detailed, operator-actionable reason.
    #[error("application configuration error: {0}")]
    ConfigError(String),

    #[error("failed to start application: {0}")]
    StartFailed(String),

    #[error("failed to inject event: {0}")]
    InjectFailed(String),

    #[error("application error: {0}")]
    AppError(#[from] anyhow::Error),
}

/// Result type for AppRuntime operations
pub type AppResult<T> = Result<T, AppRuntimeError>;

/// Application runtime trait
///
/// This trait abstracts the application lifecycle management from the session layer.
/// Implementations manage the actual app instance and event routing.
#[async_trait]
pub trait AppRuntime: Send + Sync {
    /// Access the shared application context (variables, pending app state).
    /// Returns `None` for runtimes without a context; consumers fall back to
    /// their default behavior instead of downcasting.
    fn app_context(&self) -> Option<&std::sync::Arc<crate::call::app::ApplicationContext>> {
        None
    }

    /// Start an application
    ///
    /// # Arguments
    /// * `app_name` - Name of the application to start
    /// * `params` - Optional parameters for the application
    /// * `auto_answer` - Whether to automatically answer the call
    ///
    /// # Returns
    /// * `Ok(())` - Application started successfully
    /// * `Err(AppRuntimeError)` - Start failed
    async fn start_app(
        &self,
        app_name: &str,
        params: Option<serde_json::Value>,
        auto_answer: bool,
    ) -> AppResult<()>;

    /// Start an application with invocation-local route metadata.
    async fn start_app_with_route_context(
        &self,
        app_name: &str,
        params: Option<serde_json::Value>,
        auto_answer: bool,
        route_context: crate::call::app::AppRouteContext,
    ) -> AppResult<()> {
        let _ = route_context;
        self.start_app(app_name, params, auto_answer).await
    }

    /// Return the immutable metadata for the currently installed generation.
    async fn current_app_invocation(&self) -> Option<crate::call::app::AppInvocationContext> {
        None
    }

    /// Stop the current application
    ///
    /// # Arguments
    /// * `reason` - Optional reason for stopping
    ///
    /// # Returns
    /// * `Ok(())` - Application stopped successfully
    /// * `Err(AppRuntimeError)` - Stop failed
    async fn stop_app(&self, reason: Option<String>) -> AppResult<()>;

    /// Stop with a trusted exit cause from the session lifecycle.
    /// Runtimes without application exit callbacks retain their ordinary stop behavior.
    async fn stop_app_with_exit_reason(
        &self,
        reason: Option<String>,
        _exit_reason: crate::call::app::ExitReason,
    ) -> AppResult<()> {
        self.stop_app(reason).await
    }

    /// `stop_app_with_exit_reason` with the BUSINESS TIME of the cause (the
    /// caller's BYE instant for a hangup). The runtime records it next to the
    /// reason so the app's `on_exit_at` can stamp its terminal events with it.
    /// Runtimes that cannot carry it keep the two-argument behavior.
    async fn stop_app_with_exit_reason_at(
        &self,
        reason: Option<String>,
        exit_reason: crate::call::app::ExitReason,
        _occurred_at: chrono::DateTime<chrono::Utc>,
    ) -> AppResult<()> {
        self.stop_app_with_exit_reason(reason, exit_reason).await
    }

    /// Inject an event into the running application
    ///
    /// # Arguments
    /// * `event` - The event to inject (as JSON for flexibility)
    ///
    /// # Returns
    /// * `Ok(())` - Event injected successfully
    /// * `Err(AppRuntimeError)` - Injection failed (e.g., no app running)
    fn inject_event(&self, event: serde_json::Value) -> AppResult<()>;

    /// Check if an application is currently running
    fn is_running(&self) -> bool;

    /// `is_running` that waits for the runtime's bookkeeping lock instead of
    /// sampling it. The synchronous form is a best-effort probe (it reports
    /// `false` while a writer holds the lock); decisions that pick between
    /// "stop the app" and "the app is already gone" must use this one.
    async fn is_running_async(&self) -> bool {
        self.is_running()
    }

    /// Get the name of the currently running application (if any)
    fn current_app(&self) -> Option<String>;

    /// Whether any application has ever successfully started on this session
    /// (not just currently running — IVR/queue apps that already exited count).
    ///
    /// App-answered sessions legitimately emit zero `call_answered` events
    /// when the caller never reaches an agent (the session-level-only policy
    /// skips the caller-leg answer for app sessions); the session cleanup
    /// safety net uses this to exclude those shapes. Default `false`
    /// (conservative: runtimes without app tracking stay subject to the net).
    fn has_started_app(&self) -> bool {
        false
    }

    /// Synchronous best-effort cancellation of the running app's event loop.
    ///
    /// Used by `SipSession::drop` (which cannot `.await`) so an orphaned app
    /// loop cannot outlive the session on abnormal teardown (task abort/panic).
    /// Default no-op for runtimes that don't support sync cancellation.
    fn cancel_sync(&self) {}
}
