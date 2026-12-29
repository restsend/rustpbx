use super::app_context::ApplicationContext;
use super::controller::ControllerEvent;
use super::{AppAction, AppEvent, CallApp, CallController, ExitCause, ExitReason};
use parking_lot::Mutex;
use std::future::Future;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

/// The main event loop driving a [`CallApp`].
/// A `CallApp` is primarily reactive: it responds to events dispatched by this loop.
pub struct AppEventLoop {
    app: Box<dyn CallApp>,
    controller: CallController,
    context: ApplicationContext,
    cancel_token: CancellationToken,
    /// Lifecycle cause the runtime recorded before cancelling this invocation
    /// (`stop_app_with_exit_reason[_at]`): reason plus business time, `None`
    /// while nothing was recorded. The error-exit flush in [`Self::run`] hands
    /// the recorded cause to `on_exit_at` — a caller hangup racing a command
    /// error keeps its `RemoteHangup(ByCaller)` (and WHEN it happened)
    /// instead of degrading to a bare `Error`.
    cancel_reason: Arc<Mutex<Option<ExitCause>>>,
    /// Receives timer IDs fired by `CallController::set_timeout`.
    fired_timer_rx: mpsc::UnboundedReceiver<String>,
    exit_reason: Option<ExitReason>,
    /// Set immediately before an `on_exit` is issued, so the error-exit flush
    /// in [`Self::run`] never issues it twice.
    exited: bool,
}

impl AppEventLoop {
    async fn await_or_cancel<F>(
        cancel_token: &CancellationToken,
        future: F,
    ) -> WaitResult<F::Output>
    where
        F: Future,
    {
        tokio::select! {
            res = future => WaitResult::Completed(res),
            _ = cancel_token.cancelled() => WaitResult::Cancelled,
        }
    }

    pub fn new(
        app: Box<dyn CallApp>,
        controller: CallController,
        context: ApplicationContext,
        cancel_token: CancellationToken,
        fired_timer_rx: mpsc::UnboundedReceiver<String>,
    ) -> Self {
        Self {
            app,
            controller,
            context,
            cancel_token,
            cancel_reason: Arc::new(Mutex::new(None)),
            fired_timer_rx,
            exit_reason: None,
            exited: false,
        }
    }

    pub(crate) fn with_cancel_reason(mut self, reason: Arc<Mutex<Option<ExitCause>>>) -> Self {
        self.cancel_reason = reason;
        self
    }

    /// Run the application until it exits or the call ends.
    ///
    /// `on_exit` runs exactly once on EVERY exit, error exits included: a
    /// dead session channel under a caller-hangup race can fail `on_enter`
    /// or any mid-loop command, and apps flush their terminal state in
    /// `on_exit` (the queue emits the abandoned `queue_left` terminal and
    /// releases phantom agent reservations there — without this flush the
    /// terminal never reaches consumers and agents stay reserved until the
    /// stale sweep). The flush reason is the cause the runtime RECORDED
    /// (`stop_app_with_exit_reason`) when there is one — a caller hangup
    /// racing the command error keeps `RemoteHangup(ByCaller)`, so apps can
    /// tell a real abandonment from a bare system error — and `Error(err)`
    /// only when nothing was recorded. The ORIGINAL error stays
    /// authoritative; an `on_exit` failure is logged, never masks it.
    pub async fn run(mut self) -> anyhow::Result<()> {
        let result = self.run_inner().await;
        if let Err(e) = &result {
            if self.exited {
                // The app installed at error time already had on_exit issued
                // (its own issue failed, or the error came after exit):
                // nothing owed, the caller logs the error.
                tracing::debug!(
                    session_id = %self.context.call_info.session_id,
                    error = %e,
                    "app loop failed after on_exit was already issued; no terminal flush owed"
                );
            } else {
                let recorded = self.cancel_reason.lock().clone();
                let cause = recorded.clone().unwrap_or_else(|| {
                    ExitCause {
                        reason: ExitReason::Error(e.to_string()),
                        occurred_at: None,
                    }
                });
                // Logged BEFORE the flush so the intent is on record even if
                // the flush itself fails or hangs. The decision to flush is
                // structural (on_exit never ran), never error-kind based.
                tracing::warn!(
                    session_id = %self.context.call_info.session_id,
                    error = %e,
                    exit_reason = %cause.reason,
                    occurred_at = ?cause.occurred_at,
                    "app loop failed; issuing on_exit terminal flush"
                );
                if let Err(exit_err) = self.app.on_exit_at(cause.reason, cause.occurred_at).await {
                    tracing::warn!(
                        session_id = %self.context.call_info.session_id,
                        exit_error = %exit_err,
                        "on_exit failed after app loop error; original error preserved"
                    );
                }
            }
        }
        result
    }

    /// The single sanctioned `on_exit` issue point: marks `exited` so the
    /// error-exit flush in [`Self::run`] never re-issues it. Every loop exit
    /// arm (and `exit_cancelled`) must go through here — an exit path that
    /// calls `self.app.on_exit` directly would skip the flag and let the
    /// flush double-run. `exited` tracks the CURRENTLY INSTALLED app; the
    /// Chain arm re-arms it for the successor.
    async fn issue_exit(&mut self, cause: ExitCause) -> anyhow::Result<()> {
        self.exited = true;
        self.app
            .on_exit_at(cause.reason, cause.occurred_at)
            .await
    }

    async fn run_inner(&mut self) -> anyhow::Result<()> {
        // Initial entry point
        let mut action = match Self::await_or_cancel(
            &self.cancel_token,
            self.app.on_enter(&mut self.controller, &self.context),
        )
        .await
        {
            WaitResult::Completed(res) => res?,
            WaitResult::Cancelled => {
                self.exit_cancelled().await?;
                return Ok(());
            }
        };

        loop {
            // Check cancellation token first
            if self.cancel_token.is_cancelled() {
                self.exit_cancelled().await?;
                return Ok(());
            }

            match action {
                AppAction::Continue => {
                    // Wait for next event
                    action = self.handle_next_event().await?;
                }
                AppAction::Exit => {
                    // The app asked for a plain exit (no transfer/hangup).
                    // on_exit MUST still run: it is where apps flush their
                    // final state — e.g. a tree IVR started via ivr.exec
                    // writes the IvrExecResult (collected digits) there.
                    // Skipping it left those results unwritten and the
                    // ivr.exec hook fell back to an empty default payload.
                    let reason = self.exit_reason.take().unwrap_or(ExitReason::Normal);
                    self.issue_exit(ExitCause::nowless(reason)).await?;
                    break;
                }
                AppAction::Hangup { reason, code } => {
                    // Send hangup command
                    self.controller.hangup(reason.clone(), code).await?;
                    self.issue_exit(ExitCause::nowless(ExitReason::Hangup)).await?;
                    break;
                }
                AppAction::Transfer(target) => {
                    self.controller.transfer(target).await?;
                    self.issue_exit(ExitCause::nowless(ExitReason::Transferred)).await?;
                    break;
                }
                AppAction::Chain(next_app) => {
                    // Exit current app
                    self.issue_exit(ExitCause::nowless(ExitReason::Chained)).await?;
                    // Re-arm the flush for the SUCCESSOR: `exited` tracks the
                    // currently installed app, so the predecessor's mark must
                    // not suppress the successor's owed flush when its
                    // `on_enter` fails mid-flight (e.g. after it already
                    // emitted its own join event).
                    self.exited = false;
                    // Switch to new app
                    self.app = next_app;
                    // Re-enter with new app
                    action = self
                        .app
                        .on_enter(&mut self.controller, &self.context)
                        .await?;
                }
                AppAction::Sleep(duration) => {
                    sleep(duration).await;
                    action = AppAction::Continue;
                }
            }
        }

        Ok(())
    }

    async fn exit_cancelled(&mut self) -> anyhow::Result<()> {
        let cause = self
            .cancel_reason
            .lock()
            .clone()
            .unwrap_or_else(|| ExitCause::nowless(ExitReason::Cancelled));
        self.issue_exit(cause).await
    }

    async fn handle_next_event(&mut self) -> anyhow::Result<AppAction> {
        tokio::select! {
            event = self.controller.wait_event() => {
                match event {
            Some(ControllerEvent::DtmfReceived(digit)) => {
                        match Self::await_or_cancel(&self.cancel_token, self.app.on_dtmf(digit, &mut self.controller, &self.context)).await {
                            WaitResult::Completed(res) => res,
                            WaitResult::Cancelled => {
                                self.exit_reason = Some(ExitReason::Cancelled);
                                Ok(AppAction::Exit)
                            }
                        }
                    }
                    Some(ControllerEvent::AudioComplete { track_id, interrupted }) => {
                        if interrupted {
                            Ok(AppAction::Continue)
                        } else {
                            match Self::await_or_cancel(&self.cancel_token, self.app.on_audio_complete(track_id, &mut self.controller, &self.context)).await {
                                WaitResult::Completed(res) => res,
                                WaitResult::Cancelled => {
                                    self.exit_reason = Some(ExitReason::Cancelled);
                                    Ok(AppAction::Exit)
                                }
                            }
                        }
                    }
                    Some(ControllerEvent::RecordingComplete(info)) => {
                        match Self::await_or_cancel(&self.cancel_token, self.app.on_record_complete(info, &mut self.controller, &self.context)).await {
                            WaitResult::Completed(res) => res,
                            WaitResult::Cancelled => {
                                self.exit_reason = Some(ExitReason::Cancelled);
                                Ok(AppAction::Exit)
                            }
                        }
                    }
                    Some(ControllerEvent::Hangup(reason)) => {
                        self.exit_reason = Some(ExitReason::RemoteHangup(reason));
                        Ok(AppAction::Exit)
                    }
                    Some(ControllerEvent::Timeout(id)) => {
                        match Self::await_or_cancel(&self.cancel_token, self.app.on_timeout(id, &mut self.controller, &self.context)).await {
                            WaitResult::Completed(res) => res,
                            WaitResult::Cancelled => {
                                self.exit_reason = Some(ExitReason::Cancelled);
                                Ok(AppAction::Exit)
                            }
                        }
                    }
                    Some(ControllerEvent::TransferResult(outcome)) => {
                        match Self::await_or_cancel(&self.cancel_token, self.app.on_external_event(
                            AppEvent::TransferResult { outcome },
                            &mut self.controller,
                            &self.context
                        )).await {
                            WaitResult::Completed(res) => res,
                            WaitResult::Cancelled => {
                                self.exit_reason = Some(ExitReason::Cancelled);
                                Ok(AppAction::Exit)
                            }
                        }
                    }
                    Some(ControllerEvent::QueueDiagnostic(request)) => {
                        match Self::await_or_cancel(&self.cancel_token,
                            self.app.on_queue_diagnostic(&request, &mut self.controller)).await {
                            WaitResult::Completed(result) => result,
                            WaitResult::Cancelled => {
                                tracing::info!(session_id = %self.context.call_info.session_id,
                                    request_id = %request.request_id,
                                    "Queue: live diagnostic canceled with call lifecycle");
                                request.respond(Err("call_ended_or_canceled".into()));
                                self.exit_reason = Some(ExitReason::Cancelled);
                                Ok(AppAction::Exit)
                            }
                        }
                    }
                    Some(ControllerEvent::Custom(name, data)) => {
                        match Self::await_or_cancel(&self.cancel_token, self.app.on_external_event(
                            AppEvent::Custom { name, data },
                            &mut self.controller,
                            &self.context
                        )).await {
                            WaitResult::Completed(res) => res,
                            WaitResult::Cancelled => {
                                self.exit_reason = Some(ExitReason::Cancelled);
                                Ok(AppAction::Exit)
                            }
                        }
                    }
                    None => {
                        self.exit_reason = Some(ExitReason::Normal);
                        Ok(AppAction::Exit)
                    }
                }
            }
            Some(timer_id) = self.fired_timer_rx.recv() => {
                self.controller.record_timer_consumed(&timer_id);
                match Self::await_or_cancel(&self.cancel_token, self.app.on_timeout(timer_id, &mut self.controller, &self.context)).await {
                    WaitResult::Completed(res) => res,
                    WaitResult::Cancelled => {
                        self.exit_reason = Some(ExitReason::Cancelled);
                        Ok(AppAction::Exit)
                    }
                }
            }
            _ = self.cancel_token.cancelled() => {
                self.exit_reason = Some(ExitReason::Cancelled);
                Ok(AppAction::Exit)
            }
        }
    }
}
enum WaitResult<T> {
    Completed(T),
    Cancelled,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::app::{CallAppType, testing::MockCallStack};
    use std::sync::{Arc, Mutex};

    struct ExitCaptureApp {
        exits: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl CallApp for ExitCaptureApp {
        fn app_type(&self) -> CallAppType {
            CallAppType::Custom
        }

        fn name(&self) -> &str {
            "exit-capture"
        }

        async fn on_enter(
            &mut self,
            _controller: &mut CallController,
            _context: &ApplicationContext,
        ) -> anyhow::Result<AppAction> {
            Ok(AppAction::Continue)
        }

        async fn on_exit(&mut self, reason: ExitReason) -> anyhow::Result<()> {
            self.exits.lock().unwrap().push(reason.to_string());
            Ok(())
        }
    }

    #[tokio::test]
    async fn remote_hangup_exits_once_with_original_reason() {
        let exits = Arc::new(Mutex::new(Vec::new()));
        let stack = MockCallStack::run(
            Box::new(ExitCaptureApp {
                exits: exits.clone(),
            }),
            "caller",
            "callee",
        );

        stack.remote_hangup();
        stack.join().await.expect("event loop should exit cleanly");

        assert_eq!(exits.lock().unwrap().as_slice(), ["remote_hangup(None)"]);
    }

    struct ErrorOnEnterApp {
        exits: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl CallApp for ErrorOnEnterApp {
        fn app_type(&self) -> CallAppType {
            CallAppType::Custom
        }

        fn name(&self) -> &str {
            "error-on-enter"
        }

        async fn on_enter(
            &mut self,
            _controller: &mut CallController,
            _context: &ApplicationContext,
        ) -> anyhow::Result<AppAction> {
            Err(anyhow::anyhow!("command channel closed"))
        }

        async fn on_exit(&mut self, reason: ExitReason) -> anyhow::Result<()> {
            self.exits.lock().unwrap().push(reason.to_string());
            Ok(())
        }
    }

    /// `on_enter` failing (production 2026-12-28: the caller's BYE tore the
    /// session command channel down mid-initialization, so the hold-music
    /// Play failed with "command channel closed") must still flush `on_exit`
    /// exactly once — apps emit their terminal state there — and the ORIGINAL
    /// error must stay authoritative for the caller.
    #[tokio::test]
    async fn on_enter_error_still_flushes_on_exit_once() {
        let exits = Arc::new(Mutex::new(Vec::new()));
        let stack = MockCallStack::run(
            Box::new(ErrorOnEnterApp {
                exits: exits.clone(),
            }),
            "caller",
            "callee",
        );

        let err = stack
            .join()
            .await
            .expect_err("on_enter error must propagate");
        assert!(
            err.to_string().contains("command channel closed"),
            "original error must propagate, got: {err}"
        );
        assert_eq!(
            exits.lock().unwrap().as_slice(),
            ["error: command channel closed"]
        );
    }

    /// Chain: the successor installed by `AppAction::Chain` owes its own
    /// terminal flush — the predecessor's `exited` mark must not suppress it
    /// when the successor's `on_enter` fails mid-flight (a chain successor
    /// DOES run `on_enter`; "never entered" is not the invariant, "the
    /// installed app already had on_exit issued" is).
    struct ChainToErrorApp {
        exits: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl CallApp for ChainToErrorApp {
        fn app_type(&self) -> CallAppType {
            CallAppType::Custom
        }

        fn name(&self) -> &str {
            "chain-to-error"
        }

        async fn on_enter(
            &mut self,
            _controller: &mut CallController,
            _context: &ApplicationContext,
        ) -> anyhow::Result<AppAction> {
            Ok(AppAction::Chain(Box::new(ErrorOnEnterApp {
                exits: self.exits.clone(),
            })))
        }

        async fn on_exit(&mut self, reason: ExitReason) -> anyhow::Result<()> {
            self.exits.lock().unwrap().push(reason.to_string());
            Ok(())
        }
    }

    #[tokio::test]
    async fn chain_successor_enter_error_still_flushes_the_successor_once() {
        let exits = Arc::new(Mutex::new(Vec::new()));
        let stack = MockCallStack::run(
            Box::new(ChainToErrorApp {
                exits: exits.clone(),
            }),
            "caller",
            "callee",
        );

        let err = stack
            .join()
            .await
            .expect_err("successor on_enter error must propagate");
        assert!(
            err.to_string().contains("command channel closed"),
            "original error must propagate, got: {err}"
        );
        // Predecessor flushed as Chained, THEN the successor's own error flush.
        assert_eq!(
            exits.lock().unwrap().as_slice(),
            ["chained", "error: command channel closed"]
        );
    }

    /// Cancel and the on_enter error are ready in the SAME poll: whichever
    /// `tokio::select!` branch wins, `on_exit` must receive the hangup
    /// reason the runtime RECORDED (`RemoteHangup(ByCaller)`), never a bare
    /// `Error` — the queue decides "caller abandoned" from it (vendor
    /// 2026-12-28: 100/100 rounds lost ByCaller on the error branch). The
    /// branch choice is tokio's random select order, so every round must
    /// produce the same recorded reason.
    #[tokio::test]
    async fn cancel_racing_enter_error_preserves_the_recorded_hangup_reason() {
        use crate::call::app::{AppEventLoop, CallController, CallInfo, ApplicationContext, ExitCause};
        use crate::callrecord::CallRecordHangupReason;
        use crate::config::Config;
        use crate::proxy::proxy_call::sip_session::SipSessionHandle;
        use chrono::Utc;

        for _ in 0..64 {
            let exits = Arc::new(Mutex::new(Vec::new()));
            let (cmd_tx, _cmd_rx_gone) = tokio::sync::mpsc::channel(16);
            drop(_cmd_rx_gone);
            let handle = SipSessionHandle::new_for_test("test-session", cmd_tx);
            let (_event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
            let (controller, timer_rx) = CallController::new(handle, event_rx);
            let cancel = tokio_util::sync::CancellationToken::new();
            // `stop_app_with_exit_reason` records the cause, then cancels:
            // both are already in effect before the loop's first poll.
            cancel.cancel();
            let ctx = ApplicationContext::new(
                sea_orm::DatabaseConnection::default(),
                CallInfo {
                    session_id: "test-session".into(),
                    caller: "caller".into(),
                    callee: "callee".into(),
                    direction: "inbound".into(),
                    started_at: Utc::now(),
                    sip_headers: Default::default(),
                    route_name: None,
                },
                Arc::new(Config::default()),
                reqwest::Client::new(),
            );
            let event_loop = AppEventLoop::new(
                Box::new(ErrorOnEnterApp {
                    exits: exits.clone(),
                }),
                controller,
                ctx,
                cancel,
                timer_rx,
            )
            .with_cancel_reason(Arc::new(parking_lot::Mutex::new(Some(
                ExitCause::nowless(ExitReason::RemoteHangup(Some(
                    CallRecordHangupReason::ByCaller,
                ))),
            ))));
            // Branch-dependent (Cancelled → Ok, on_enter Err → Err).
            let _ = crate::utils::spawn(event_loop.run()).await;

            assert_eq!(
                exits.lock().unwrap().as_slice(),
                ["remote_hangup(Some(ByCaller))"],
                "the recorded hangup reason must survive both select orders"
            );
        }
    }

    /// The recorded business time must reach the app: whatever branch wins
    /// the first poll, `on_exit_at` receives the cause's `occurred_at`
    /// (the caller's BYE instant) together with its reason, so the queue
    /// can stamp its abandoned terminal with WHEN the hangup happened — not
    /// with the emission time after a slow cleanup (vendor review
    /// 2026-12-28, RP59 ordering).
    struct CauseCaptureApp {
        causes: Arc<Mutex<Vec<(String, Option<chrono::DateTime<chrono::Utc>>)>>>,
    }

    #[async_trait::async_trait]
    impl CallApp for CauseCaptureApp {
        fn app_type(&self) -> CallAppType {
            CallAppType::Custom
        }

        fn name(&self) -> &str {
            "cause-capture"
        }

        async fn on_enter(
            &mut self,
            _controller: &mut CallController,
            _context: &ApplicationContext,
        ) -> anyhow::Result<AppAction> {
            Err(anyhow::anyhow!("command channel closed"))
        }

        async fn on_exit(&mut self, reason: ExitReason) -> anyhow::Result<()> {
            unreachable!("on_exit_at must be used when a cause is recorded")
        }

        async fn on_exit_at(
            &mut self,
            reason: ExitReason,
            occurred_at: Option<chrono::DateTime<chrono::Utc>>,
        ) -> anyhow::Result<()> {
            self.causes
                .lock()
                .unwrap()
                .push((reason.to_string(), occurred_at));
            Ok(())
        }
    }

    #[tokio::test]
    async fn recorded_cause_hands_its_business_time_to_on_exit_in_both_select_orders() {
        use crate::call::app::{AppEventLoop, CallController, CallInfo, ApplicationContext, ExitCause};
        use crate::callrecord::CallRecordHangupReason;
        use crate::config::Config;
        use crate::proxy::proxy_call::sip_session::SipSessionHandle;
        use chrono::Utc;

        let hungup_at = Utc::now() - chrono::Duration::milliseconds(250);
        for _ in 0..64 {
            let causes = Arc::new(Mutex::new(Vec::new()));
            let (cmd_tx, _cmd_rx_gone) = tokio::sync::mpsc::channel(16);
            drop(_cmd_rx_gone);
            let handle = SipSessionHandle::new_for_test("test-session", cmd_tx);
            let (_event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
            let (controller, timer_rx) = CallController::new(handle, event_rx);
            let cancel = tokio_util::sync::CancellationToken::new();
            cancel.cancel();
            let ctx = ApplicationContext::new(
                sea_orm::DatabaseConnection::default(),
                CallInfo {
                    session_id: "test-session".into(),
                    caller: "caller".into(),
                    callee: "callee".into(),
                    direction: "inbound".into(),
                    started_at: Utc::now(),
                    sip_headers: Default::default(),
                    route_name: None,
                },
                Arc::new(Config::default()),
                reqwest::Client::new(),
            );
            let event_loop = AppEventLoop::new(
                Box::new(CauseCaptureApp {
                    causes: causes.clone(),
                }),
                controller,
                ctx,
                cancel,
                timer_rx,
            )
            .with_cancel_reason(Arc::new(parking_lot::Mutex::new(Some(ExitCause {
                reason: ExitReason::RemoteHangup(Some(CallRecordHangupReason::ByCaller)),
                occurred_at: Some(hungup_at),
            }))));
            // Branch-dependent (Cancelled → Ok, on_enter Err → Err).
            let _ = crate::utils::spawn(event_loop.run()).await;

            let causes = causes.lock().unwrap().clone();
            assert_eq!(
                causes,
                [(
                    "remote_hangup(Some(ByCaller))".to_string(),
                    Some(hungup_at)
                )],
                "both select orders must hand the recorded reason AND business time to on_exit_at"
            );
        }
    }

    struct ErrorOnDtmfApp {
        exits: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl CallApp for ErrorOnDtmfApp {
        fn app_type(&self) -> CallAppType {
            CallAppType::Custom
        }

        fn name(&self) -> &str {
            "error-on-dtmf"
        }

        async fn on_enter(
            &mut self,
            _controller: &mut CallController,
            _context: &ApplicationContext,
        ) -> anyhow::Result<AppAction> {
            Ok(AppAction::Continue)
        }

        async fn on_dtmf(
            &mut self,
            _digit: String,
            _controller: &mut CallController,
            _context: &ApplicationContext,
        ) -> anyhow::Result<AppAction> {
            Err(anyhow::anyhow!("dtmf handler failed"))
        }

        async fn on_exit(&mut self, reason: ExitReason) -> anyhow::Result<()> {
            self.exits.lock().unwrap().push(reason.to_string());
            Ok(())
        }
    }

    /// Same contract for a handler error mid-loop: the app was already
    /// entered, so its `on_exit` must still run exactly once before the
    /// error propagates.
    #[tokio::test]
    async fn handler_error_still_flushes_on_exit_once() {
        let exits = Arc::new(Mutex::new(Vec::new()));
        let stack = MockCallStack::run(
            Box::new(ErrorOnDtmfApp {
                exits: exits.clone(),
            }),
            "caller",
            "callee",
        );
        stack.dtmf("1");

        let err = stack
            .join()
            .await
            .expect_err("handler error must propagate");
        assert!(
            err.to_string().contains("dtmf handler failed"),
            "original error must propagate, got: {err}"
        );
        assert_eq!(
            exits.lock().unwrap().as_slice(),
            ["error: dtmf handler failed"]
        );
    }
}
