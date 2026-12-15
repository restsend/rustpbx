// Compiled both under cfg(test) (imports used by the test bodies) and as
// part of the test-support feature surface for downstream crates (cc's
// #[path] consumers), where some imports go unused.
#[cfg_attr(not(test), allow(unused_imports))]
use super::common::{
    create_test_request, create_test_server, create_test_server_with_config,
    create_test_server_with_config_and_sipflow_backend, create_test_server_with_rwi_gateway,
    create_test_server_with_session_hooks, create_transaction,
};
#[cfg_attr(not(test), allow(unused_imports))]
use crate::call::app::{AppInvocationContext, ApplicationContext, CallInfo};
#[cfg_attr(not(test), allow(unused_imports))]
use crate::call::domain::{CallCommand, Leg, LegId, LegState, MediaPathMode, ReturnAppSpec};
use crate::call::runtime::{AppRuntime, AppRuntimeError, BridgeConfig};
#[cfg_attr(not(test), allow(unused_imports))]
use crate::call::{
    DialDirection, DialStrategy, Dialplan, FailureAction, MediaConfig, QueueFallbackAction,
    QueuePlan, TransactionCookie,
};
use crate::config::{MediaProxyMode, ProxyConfig};
use crate::proxy::proxy_call::session_hooks::CallSessionContext;
use crate::proxy::proxy_call::sip_session::SipSession;
use crate::proxy::proxy_call::state::CallContext;
use crate::proxy::routing::{
    RouteQueueConfig, RouteQueueFallbackConfig, RouteQueueStrategyConfig, RouteQueueTargetConfig,
};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct CountingSipflowBackend {
    rtp_records: AtomicUsize,
}

#[async_trait]
impl crate::sipflow::SipFlowBackend for CountingSipflowBackend {
    fn record(
        &self,
        _call_id: std::borrow::Cow<'_, str>,
        item: crate::sipflow::SipFlowItem,
    ) -> anyhow::Result<()> {
        if item.msg_type == crate::sipflow::SipFlowMsgType::Rtp {
            self.rtp_records.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    async fn query_flow(
        &self,
        _call_id: &str,
        _start_time: chrono::DateTime<chrono::Local>,
        _end_time: chrono::DateTime<chrono::Local>,
    ) -> anyhow::Result<Vec<crate::sipflow::SipFlowItem>> {
        Ok(Vec::new())
    }

    async fn query_media_stats(
        &self,
        _call_id: &str,
        _start_time: chrono::DateTime<chrono::Local>,
        _end_time: chrono::DateTime<chrono::Local>,
    ) -> anyhow::Result<Vec<crate::sipflow::SipFlowMediaStats>> {
        Ok(Vec::new())
    }

    async fn query_media(
        &self,
        _call_id: &str,
        _start_time: chrono::DateTime<chrono::Local>,
        _end_time: chrono::DateTime<chrono::Local>,
    ) -> anyhow::Result<Vec<u8>> {
        Ok(Vec::new())
    }
}

struct AlreadyRunningThenOkRuntime {
    start_calls: AtomicUsize,
    stop_calls: AtomicUsize,
    stop_returns_not_running: bool,
    second_start_should_fail: bool,
}

impl AlreadyRunningThenOkRuntime {
    fn new() -> Self {
        Self {
            start_calls: AtomicUsize::new(0),
            stop_calls: AtomicUsize::new(0),
            stop_returns_not_running: false,
            second_start_should_fail: false,
        }
    }

    fn with_stop_not_running(mut self) -> Self {
        self.stop_returns_not_running = true;
        self
    }

    fn with_second_start_error(mut self) -> Self {
        self.second_start_should_fail = true;
        self
    }
}

#[async_trait]
impl AppRuntime for AlreadyRunningThenOkRuntime {
    async fn start_app(
        &self,
        app_name: &str,
        _params: Option<serde_json::Value>,
        _auto_answer: bool,
    ) -> crate::call::runtime::AppResult<()> {
        let idx = self.start_calls.fetch_add(1, Ordering::SeqCst);
        if idx == 0 {
            return Err(AppRuntimeError::AlreadyRunning(app_name.to_string()));
        }
        if self.second_start_should_fail {
            return Err(AppRuntimeError::UnknownApp(app_name.to_string()));
        }
        Ok(())
    }

    async fn stop_app(&self, _reason: Option<String>) -> crate::call::runtime::AppResult<()> {
        self.stop_calls.fetch_add(1, Ordering::SeqCst);
        if self.stop_returns_not_running {
            return Err(AppRuntimeError::NotRunning);
        }
        Ok(())
    }

    fn inject_event(&self, _event: serde_json::Value) -> crate::call::runtime::AppResult<()> {
        Ok(())
    }

    fn is_running(&self) -> bool {
        false
    }

    fn current_app(&self) -> Option<String> {
        None
    }
}

struct AlwaysFailStartRuntime;

struct StartOnlyRuntime {
    start_calls: AtomicUsize,
}

struct BridgeReturnRuntime {
    running: AtomicBool,
    inject_calls: AtomicUsize,
    started_params: std::sync::Mutex<Vec<Option<serde_json::Value>>>,
}

impl BridgeReturnRuntime {
    fn new() -> Self {
        Self {
            running: AtomicBool::new(true),
            inject_calls: AtomicUsize::new(0),
            started_params: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl StartOnlyRuntime {
    fn new() -> Self {
        Self {
            start_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl AppRuntime for AlwaysFailStartRuntime {
    async fn start_app(
        &self,
        app_name: &str,
        _params: Option<serde_json::Value>,
        _auto_answer: bool,
    ) -> crate::call::runtime::AppResult<()> {
        Err(AppRuntimeError::UnknownApp(app_name.to_string()))
    }

    async fn stop_app(&self, _reason: Option<String>) -> crate::call::runtime::AppResult<()> {
        Ok(())
    }

    fn inject_event(&self, _event: serde_json::Value) -> crate::call::runtime::AppResult<()> {
        Ok(())
    }

    fn is_running(&self) -> bool {
        false
    }

    fn current_app(&self) -> Option<String> {
        None
    }
}

#[async_trait]
impl AppRuntime for StartOnlyRuntime {
    async fn start_app(
        &self,
        _app_name: &str,
        _params: Option<serde_json::Value>,
        _auto_answer: bool,
    ) -> crate::call::runtime::AppResult<()> {
        self.start_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn stop_app(&self, _reason: Option<String>) -> crate::call::runtime::AppResult<()> {
        Ok(())
    }

    fn inject_event(&self, _event: serde_json::Value) -> crate::call::runtime::AppResult<()> {
        Ok(())
    }

    fn is_running(&self) -> bool {
        false
    }

    fn current_app(&self) -> Option<String> {
        None
    }
}

/// Records every event injected into the app runtime so tests can assert the
/// session's post-start kicks (`dial_next_agent`, ...).
struct RecordingInjectRuntime {
    injected: std::sync::Mutex<Vec<serde_json::Value>>,
}

impl RecordingInjectRuntime {
    fn new() -> Self {
        Self {
            injected: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Injected event names, in delivery order.
    fn injected_names(&self) -> Vec<String> {
        self.injected
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| e.get("name").and_then(|v| v.as_str()).map(str::to_string))
            .collect()
    }
}

#[async_trait]
impl AppRuntime for RecordingInjectRuntime {
    async fn start_app(
        &self,
        _app_name: &str,
        _params: Option<serde_json::Value>,
        _auto_answer: bool,
    ) -> crate::call::runtime::AppResult<()> {
        Ok(())
    }

    async fn stop_app(&self, _reason: Option<String>) -> crate::call::runtime::AppResult<()> {
        Ok(())
    }

    fn inject_event(&self, event: serde_json::Value) -> crate::call::runtime::AppResult<()> {
        self.injected.lock().unwrap().push(event);
        Ok(())
    }

    fn is_running(&self) -> bool {
        false
    }

    fn current_app(&self) -> Option<String> {
        None
    }
}

#[async_trait]
impl AppRuntime for BridgeReturnRuntime {
    async fn start_app(
        &self,
        app_name: &str,
        params: Option<serde_json::Value>,
        _auto_answer: bool,
    ) -> crate::call::runtime::AppResult<()> {
        if self.running.swap(true, Ordering::SeqCst) {
            return Err(AppRuntimeError::AlreadyRunning(app_name.to_string()));
        }
        self.started_params.lock().unwrap().push(params);
        Ok(())
    }

    async fn stop_app(&self, _reason: Option<String>) -> crate::call::runtime::AppResult<()> {
        self.running.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn inject_event(&self, _event: serde_json::Value) -> crate::call::runtime::AppResult<()> {
        self.inject_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    fn current_app(&self) -> Option<String> {
        self.is_running().then(|| "ivr".to_string())
    }
}

/// Test runtime that records the name of every app started, so tests can
/// assert which app (e.g. "ivr" vs "queue") a fallback path launched.
struct NameCapturingRuntime {
    started_apps: std::sync::Mutex<Vec<String>>,
}

struct RoutePointRuntime {
    started_apps: std::sync::Mutex<Vec<(String, Option<serde_json::Value>)>>,
    route_variables: std::sync::Mutex<Vec<HashMap<String, String>>>,
    route_sip_headers: std::sync::Mutex<Vec<HashMap<String, String>>>,
    current_app: std::sync::Mutex<Option<String>>,
    failed_apps: Vec<String>,
    invocation: Option<AppInvocationContext>,
    context: Option<Arc<ApplicationContext>>,
}

impl RoutePointRuntime {
    fn new(failed_apps: &[&str]) -> Self {
        Self {
            started_apps: std::sync::Mutex::new(Vec::new()),
            route_variables: std::sync::Mutex::new(Vec::new()),
            route_sip_headers: std::sync::Mutex::new(Vec::new()),
            current_app: std::sync::Mutex::new(None),
            failed_apps: failed_apps.iter().map(|name| name.to_string()).collect(),
            invocation: None,
            context: None,
        }
    }

    fn started_apps(&self) -> Vec<(String, Option<serde_json::Value>)> {
        self.started_apps.lock().unwrap().clone()
    }

    fn route_variables(&self) -> Vec<HashMap<String, String>> {
        self.route_variables.lock().unwrap().clone()
    }

    fn route_sip_headers(&self) -> Vec<HashMap<String, String>> {
        self.route_sip_headers.lock().unwrap().clone()
    }

    fn with_current_app(self, app_name: &str) -> Self {
        *self.current_app.lock().unwrap() = Some(app_name.to_string());
        self
    }
}

#[async_trait]
impl AppRuntime for RoutePointRuntime {
    fn app_context(&self) -> Option<&Arc<ApplicationContext>> {
        self.context.as_ref()
    }

    async fn start_app(
        &self,
        app_name: &str,
        params: Option<serde_json::Value>,
        _auto_answer: bool,
    ) -> crate::call::runtime::AppResult<()> {
        self.started_apps
            .lock()
            .unwrap()
            .push((app_name.to_string(), params));
        if self.failed_apps.iter().any(|name| name == app_name) {
            return Err(AppRuntimeError::UnknownApp(app_name.to_string()));
        }
        *self.current_app.lock().unwrap() = Some(app_name.to_string());
        Ok(())
    }

    async fn start_app_with_route_context(
        &self,
        app_name: &str,
        params: Option<serde_json::Value>,
        auto_answer: bool,
        route_context: crate::call::app::AppRouteContext,
    ) -> crate::call::runtime::AppResult<()> {
        self.route_variables
            .lock()
            .unwrap()
            .push(route_context.variables);
        self.route_sip_headers
            .lock()
            .unwrap()
            .push(route_context.sip_headers);
        self.start_app(app_name, params, auto_answer).await
    }

    async fn current_app_invocation(&self) -> Option<AppInvocationContext> {
        self.invocation.clone()
    }

    async fn stop_app(&self, _reason: Option<String>) -> crate::call::runtime::AppResult<()> {
        *self.current_app.lock().unwrap() = None;
        Ok(())
    }

    fn inject_event(&self, _event: serde_json::Value) -> crate::call::runtime::AppResult<()> {
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.current_app.lock().unwrap().is_some()
    }

    fn current_app(&self) -> Option<String> {
        self.current_app.lock().unwrap().clone()
    }
}

impl NameCapturingRuntime {
    fn new() -> Self {
        Self {
            started_apps: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn started_apps(&self) -> Vec<String> {
        self.started_apps.lock().unwrap().clone()
    }
}

#[async_trait]
impl AppRuntime for NameCapturingRuntime {
    async fn start_app(
        &self,
        app_name: &str,
        _params: Option<serde_json::Value>,
        _auto_answer: bool,
    ) -> crate::call::runtime::AppResult<()> {
        self.started_apps.lock().unwrap().push(app_name.to_string());
        Ok(())
    }

    async fn stop_app(&self, _reason: Option<String>) -> crate::call::runtime::AppResult<()> {
        Ok(())
    }

    fn inject_event(&self, _event: serde_json::Value) -> crate::call::runtime::AppResult<()> {
        Ok(())
    }

    fn is_running(&self) -> bool {
        false
    }

    fn current_app(&self) -> Option<String> {
        None
    }
}

#[tokio::test]
async fn incoming_call_created_reaches_context_subscribers_before_attach() {
    use crate::rwi::{RwiGateway, RwiIdentity};

    let gateway = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));
    let mut subscribers = Vec::new();
    let mut other_context;
    {
        let mut gw = gateway.write();
        for context in ["default", "default", "other"] {
            let sid = gw
                .create_session(RwiIdentity {
                    token: "test".into(),
                    scopes: vec!["call.control".into()],
                                description: None,
                })
                .read()
                .id
                .clone();
            let (tx, rx) = mpsc::unbounded_channel();
            gw.set_session_event_sender(&sid, tx);
            gw.subscribe(&sid, vec![context.into()], None);
            subscribers.push(rx);
        }
        other_context = subscribers.pop().unwrap();
    }
    let (server, _) =
        create_test_server_with_rwi_gateway(ProxyConfig::default(), gateway.clone()).await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "alice",
        None,
        "rustpbx.com",
        None,
    );
    let (mut tx, _transport) = create_transaction(request).await;
    let context = CallContext {
        session_id: "incoming-fanout".into(),
        dialplan: Arc::new(build_dialplan_with_mode(MediaProxyMode::None)),
        cookie: TransactionCookie::default(),
        start_time: Instant::now(),
        original_caller: "sip:alice@rustpbx.com".into(),
        original_callee: "sip:ivr@rustpbx.com".into(),
        max_forwards: 70,
        created_at: chrono::Utc::now().to_rfc3339(),
        metadata: None,
    };
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    // Exercise real incoming-session creation, without claiming any owner or
    // injecting a synthetic event directly into the gateway.
    let serving_cancel = cancel.clone();
    let serving = tokio::spawn(async move {
        let _transport = _transport;
        SipSession::serve(server, context, &mut tx, serving_cancel, None).await
    });
    for rx in &mut subscribers {
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let event = rx.recv().await.expect("subscriber channel open");
                if event["event_type"] == "call_created" {
                    break event;
                }
            }
        })
        .await
        .expect("incoming event must reach subscribers before attach");
        assert_eq!(event["call_id"], "incoming-fanout");
        assert_eq!(event["context"], "default");
        assert_eq!(event["caller"], "sip:alice@rustpbx.com");
    }
    assert!(
        other_context.try_recv().is_err(),
        "other contexts must not receive the event"
    );
    cancel.cancel();
    serving.abort();
    let _ = serving.await;
}

async fn build_session(dialplan: Dialplan) -> SipSession {
    let (server, _) = create_test_server().await;
    build_session_on_server(server, dialplan).await
}

async fn build_session_with_config(dialplan: Dialplan, config: ProxyConfig) -> SipSession {
    let (server, _) = create_test_server_with_config(config).await;
    build_session_on_server(server, dialplan).await
}

async fn build_session_on_server(
    server: Arc<crate::proxy::server::SipServerInner>,
    dialplan: Dialplan,
) -> SipSession {
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "alice",
        None,
        "rustpbx.com",
        None,
    );
    let (tx, _) = create_transaction(request).await;
    let (state_tx, _state_rx) = mpsc::unbounded_channel();
    let server_dialog = server
        .dialog_layer
        .get_or_create_server_invite(&tx, state_tx, None, None)
        .expect("failed to create server dialog");

    let context = CallContext {
        session_id: "test-session".to_string(),
        dialplan: Arc::new(dialplan),
        cookie: TransactionCookie::default(),
        start_time: Instant::now(),
        original_caller: "sip:alice@rustpbx.com".to_string(),
        original_callee: "sip:ivr@rustpbx.com".to_string(),
        max_forwards: 70,
        created_at: chrono::Utc::now().to_rfc3339(),
        metadata: None,
    };

    let use_media_proxy =
        SipSession::check_media_proxy(&context, &context.dialplan.media.proxy_mode);
    let (session, _handle, _cmd_rx) = SipSession::new(
        server,
        CancellationToken::new(),
        None,
        context,
        server_dialog,
        use_media_proxy,
    );
    session
}

fn recording_test_offer() -> String {
    "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string()
}

pub async fn setup_recording_test_media(session: &mut SipSession) {
    session.media.caller_offer = Some(recording_test_offer());
    session
        .create_callee_track(false)
        .await
        .expect("create recording test media");
}

fn build_dialplan_with_mode(mode: MediaProxyMode) -> Dialplan {
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "alice",
        None,
        "rustpbx.com",
        None,
    );
    Dialplan::new("test-session".to_string(), request, DialDirection::Inbound)
        .with_media(MediaConfig::new().with_proxy_mode(mode))
}

fn make_queue_hangup_config(queue_name: &str) -> ProxyConfig {
    let mut config = ProxyConfig::default();
    config.queues.insert(
        queue_name.to_string(),
        RouteQueueConfig {
            name: Some(queue_name.to_string()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "skill-group:missing".to_string(),
                    label: Some("missing-skill-group".to_string()),
                }],
                ..Default::default()
            },
            fallback: Some(RouteQueueFallbackConfig {
                failure_code: Some(486),
                failure_reason: Some("All agents unavailable".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    config
}

#[tokio::test]
async fn test_media_proxy_auto_anchors_application_flow() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );

    let session = build_session(dialplan).await;
    assert_eq!(session.media_profile.path, MediaPathMode::Anchored);
}

#[tokio::test]
async fn test_media_proxy_auto_anchors_queue_flow() {
    let queue_plan = QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    };
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(queue_plan);

    let session = build_session(dialplan).await;
    assert_eq!(session.media_profile.path, MediaPathMode::Anchored);
}

#[tokio::test]
async fn test_connected_dynamic_leg_ended_hangs_up_caller() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session(dialplan).await;
    let caller_leg = LegId::from("caller");
    let agent_leg = LegId::from("queue-agent");
    let mut leg = Leg::new(agent_leg.clone());
    leg.state = LegState::Connected;
    session.legs.insert(agent_leg.clone(), leg);
    session.bridge = BridgeConfig::bridge(caller_leg, agent_leg.clone());

    let caller_dialog_id = session
        .caller_dialog
        .as_ref()
        .map(|d| d.id())
        .expect("caller dialog present");
    let result = session
        .execute_command(
            CallCommand::LegEnded {
                leg_id: agent_leg,
                reason: "Remote hung up".to_string(),
            },
            None,
        )
        .await;
    assert!(result.success, "normal BYE must succeed: {:?}", result.message);

    assert!(session.pending_hangup.contains(&caller_dialog_id));
}

#[tokio::test]
async fn test_connected_dynamic_leg_ended_hangs_up_caller_even_without_bridge() {
    // Production 2026-09-17 (node 10.193.244.54): the media bridge was never
    // activated (TTS voip bridge poisoning regression), so when the connected
    // agent leg hung up, `LegFailed` skipped the post-disconnect handler and
    // the trunk caller stayed on the dead call in silence for 15s until the
    // PSTN side gave up. A connected dynamic leg must trigger the
    // post-disconnect flow (return app / hangup) regardless of bridge state.
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session(dialplan).await;
    let agent_leg = LegId::from("queue-agent");
    let mut leg = Leg::new(agent_leg.clone());
    leg.state = LegState::Connected;
    session.legs.insert(agent_leg.clone(), leg);
    // NOTE: no `session.bridge = ...` — exactly the broken production state
    // (media bridge never established).
    assert!(!session.bridge.active);

    let caller_dialog_id = session
        .caller_dialog
        .as_ref()
        .map(|d| d.id())
        .expect("caller dialog present");
    let result = session
        .execute_command(
            CallCommand::LegEnded {
                leg_id: agent_leg,
                reason: "Remote hung up".to_string(),
            },
            None,
        )
        .await;
    assert!(result.success, "normal BYE must succeed: {:?}", result.message);

    assert!(
        session.pending_hangup.contains(&caller_dialog_id),
        "a connected agent leg hanging up must release the caller even when the media bridge was never established"
    );
}

// ── Leg-scoped call_hangup attribution contract ─────────────────────────
// `leg_role == "agent"` is the analytics / CTI filter surface: the leg event
// must be complete (hangup_by + duration_secs) and exact (never attribute a
// setup failure to the agent, never mislabel a local BYE), and teardown-
// cascade leg exits must not race the session event with a contradictory
// duplicate. 2026-10 customer regression: the event advertised
// leg_role "agent" while shipping hangup_by null and no duration_secs.

async fn build_rwi_session(
    dialplan: Dialplan,
) -> (
    SipSession,
    tokio::sync::broadcast::Receiver<crate::rwi::gateway::EventCacheEntry>,
) {
    use crate::rwi::gateway::RwiGateway;
    use parking_lot::RwLock as PlRwLock;

    let gateway = Arc::new(PlRwLock::new(RwiGateway::new()));
    let events = gateway.read().subscribe_events();
    let (server, _config) =
        create_test_server_with_rwi_gateway(ProxyConfig::default(), gateway.clone()).await;
    let session = build_session_on_server(server, dialplan).await;
    (session, events)
}

fn leg_hangup_events(
    events: &mut tokio::sync::broadcast::Receiver<crate::rwi::gateway::EventCacheEntry>,
) -> Vec<serde_json::Value> {
    let mut found = Vec::new();
    while let Ok(entry) = events.try_recv() {
        if entry.event.event_type == "call_hangup" {
            found.push(entry.event.payload.clone());
        }
    }
    found
}

fn connected_agent_leg(id: &str) -> Leg {
    let mut leg = Leg::new(LegId::from(id));
    leg.state = LegState::Connected;
    leg.agent_id = Some("489218".into());
    leg
}

#[tokio::test]
async fn test_agent_leg_remote_bye_carries_complete_attribution() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let (mut session, mut events) = build_rwi_session(dialplan).await;
    let agent_leg = LegId::from("queue-agent");
    session.legs.insert(agent_leg.clone(), connected_agent_leg("queue-agent"));
    session.meta.queue_name = Some("support".into());
    session.meta.answer_time = Some(Instant::now());

    let result = session
        .execute_command(
            CallCommand::LegEnded { leg_id: agent_leg, reason: "UasBye".to_string() },
            None,
        )
        .await;
    assert!(result.success, "{:?}", result.message);

    let hangups = leg_hangup_events(&mut events);
    let leg_event = hangups
        .iter()
        .find(|e| e["leg_id"] == "queue-agent")
        .expect("agent leg remote BYE must emit the leg-scoped call_hangup");
    assert_eq!(leg_event["leg_role"], "agent");
    assert_eq!(leg_event["reason"], "UasBye");
    assert_eq!(
        leg_event["hangup_by"],
        "agent",
        "CC-normalized exactly like the session-scoped event"
    );
    assert!(
        leg_event["duration_secs"].is_u64(),
        "established dialog must carry talk time, got {leg_event}"
    );
}

#[tokio::test]
async fn test_plain_call_leg_remote_bye_downgrades_to_callee() {
    // Without queue/agent context the same remote BYE must normalize to
    // "callee", matching the session-scoped downgrade contract.
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let (mut session, mut events) = build_rwi_session(dialplan).await;
    let agent_leg = LegId::from("queue-agent");
    // No agent_id on the leg: outside CC the role is the positional fallback.
    let mut leg = Leg::new(agent_leg.clone());
    leg.state = LegState::Connected;
    session.legs.insert(agent_leg.clone(), leg);
    session.meta.answer_time = Some(Instant::now());

    session
        .execute_command(
            CallCommand::LegEnded { leg_id: agent_leg, reason: "UasBye".to_string() },
            None,
        )
        .await;

    let hangups = leg_hangup_events(&mut events);
    let leg_event = hangups
        .iter()
        .find(|e| e["leg_id"] == "queue-agent")
        .expect("remote BYE must emit the leg-scoped call_hangup");
    assert_eq!(leg_event["hangup_by"], "callee", "no CC context → no agent attribution");
    assert_eq!(leg_event["leg_role"], "callee", "positional fallback without agent_id");
    assert!(leg_event["duration_secs"].is_u64());
}

#[tokio::test]
async fn test_consult_leg_remote_bye_is_not_attributed_to_agent() {
    // A consult leg to an EXTERNAL target has a non-agent remote: when that
    // party hangs up (UasBye on the dial leg), the initiator is the remote
    // party ("callee") — never "agent", even though the SESSION carries full
    // CC context (queue + resolved agent). Leg-local identity decides.
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let (mut session, mut events) = build_rwi_session(dialplan).await;
    let consult_leg = LegId::from("consult-1");
    let mut consult = Leg::new(consult_leg.clone());
    consult.state = LegState::Connected;
    consult.purpose = Some(crate::call::domain::LegPurpose::Consult);
    // External expert: NOT a registered agent → no agent_id → leg_role "consult".
    session.legs.insert(consult_leg.clone(), consult);
    session.meta.queue_name = Some("support".into());
    session.meta.answer_time = Some(Instant::now());
    session
        .extensions
        .write()
        .insert(std::collections::HashMap::from([(
            "resolved_agent_id".to_string(),
            "489218".to_string(),
        )]));

    session
        .execute_command(
            CallCommand::LegEnded { leg_id: consult_leg, reason: "UasBye".to_string() },
            None,
        )
        .await;

    let hangups = leg_hangup_events(&mut events);
    let leg_event = hangups
        .iter()
        .find(|e| e["leg_id"] == "consult-1")
        .expect("consult leg remote BYE must emit the leg-scoped call_hangup");
    assert_eq!(leg_event["leg_role"], "consult");
    assert_eq!(
        leg_event["hangup_by"],
        "callee",
        "external consult target hung up — CC context must not mislabel it as the agent, got {leg_event}"
    );
    assert!(leg_event["duration_secs"].is_u64());
}

#[tokio::test]
async fn test_local_leg_bye_attributed_to_system() {
    // On a dial leg WE are the UAC: a UAC-side BYE is our own teardown, never
    // the remote party's — it must report "system", not "agent"/"callee".
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let (mut session, mut events) = build_rwi_session(dialplan).await;
    let agent_leg = LegId::from("queue-agent");
    session.legs.insert(agent_leg.clone(), connected_agent_leg("queue-agent"));
    session.meta.queue_name = Some("support".into());
    session.meta.answer_time = Some(Instant::now());

    session
        .execute_command(
            CallCommand::LegEnded { leg_id: agent_leg, reason: "UacBye".to_string() },
            None,
        )
        .await;

    let hangups = leg_hangup_events(&mut events);
    let leg_event = hangups
        .iter()
        .find(|e| e["leg_id"] == "queue-agent")
        .expect("local BYE must emit the leg-scoped call_hangup");
    assert_eq!(leg_event["hangup_by"], "system");
    assert_eq!(leg_event["leg_role"], "agent");
    assert!(leg_event["duration_secs"].is_u64());
}

#[tokio::test]
async fn test_setup_failure_leg_hangup_claims_no_initiator() {
    // A never-connected dial must claim NO initiator and NO talk time —
    // labeling it "agent hung up" would corrupt hangup-initiator analytics;
    // queue_agent_no_answer/rejected already describe failures.
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let (mut session, mut events) = build_rwi_session(dialplan).await;
    let agent_leg = LegId::from("queue-agent");
    let mut leg = connected_agent_leg("queue-agent");
    leg.state = LegState::Ringing;
    session.legs.insert(agent_leg.clone(), leg);
    session.meta.queue_name = Some("support".into());
    session.meta.answer_time = Some(Instant::now());

    session
        .execute_command(
            CallCommand::LegFailed {
                leg_id: agent_leg,
                reason: "Rejected with 486".to_string(),
            },
            None,
        )
        .await;

    let hangups = leg_hangup_events(&mut events);
    let leg_event = hangups
        .iter()
        .find(|e| e["leg_id"] == "queue-agent")
        .expect("setup failure must still emit the leg lifecycle event");
    assert_eq!(leg_event["sip_status"], 486);
    assert!(
        leg_event["hangup_by"].is_null(),
        "failed dial must not claim an initiator, got {leg_event}"
    );
    assert!(
        leg_event["duration_secs"].is_null(),
        "never-connected leg must not inherit the session answer time"
    );
}

#[tokio::test]
async fn test_teardown_cascade_suppresses_leg_hangup_events() {
    // Legs ended by the session teardown cascade are covered by the
    // session-scoped call_hangup; a per-leg duplicate with null attribution
    // racing it is exactly the 2026-10 regression. Cancelled session → no
    // leg-scoped hangup AT THIS COMMAND PATH (the cancel gate in
    // `emit_rwi_leg_hangup`). Established CC-role legs still registered when
    // the session actually tears down get their attributed leg-level event
    // from `cleanup()` instead — see
    // `teardown_emits_leg_scoped_hangup_for_connected_cc_legs`.
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let (mut session, mut events) = build_rwi_session(dialplan).await;
    let agent_leg = LegId::from("queue-agent");
    session.legs.insert(agent_leg.clone(), connected_agent_leg("queue-agent"));
    session.cancel_token.cancel();

    session
        .execute_command(
            CallCommand::LegEnded { leg_id: agent_leg, reason: "UasBye".to_string() },
            None,
        )
        .await;

    let hangups = leg_hangup_events(&mut events);
    assert!(
        !hangups.iter().any(|e| e["leg_id"] == "queue-agent"),
        "teardown-cascade leg exit must not emit a leg-scoped call_hangup, got {hangups:?}"
    );
}

// A RINGING agent leg failing must NOT release the caller (queue keeps dialing).
#[tokio::test]
async fn test_ringing_dynamic_leg_failure_does_not_hang_up_caller() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session(dialplan).await;
    let agent_leg = LegId::from("queue-agent");
    let mut leg = Leg::new(agent_leg.clone());
    leg.state = LegState::Ringing;
    session.legs.insert(agent_leg.clone(), leg);
    assert!(!session.bridge.active);

    let caller_dialog_id = session
        .caller_dialog
        .as_ref()
        .map(|d| d.id())
        .expect("caller dialog present");
    session
        .execute_command(
            CallCommand::LegFailed {
                leg_id: agent_leg,
                reason: "Remote hung up".to_string(),
            },
            None,
        )
        .await;

    assert!(
        !session.pending_hangup.contains(&caller_dialog_id),
        "a ringing (never answered) leg failing must not hang up the caller"
    );
}

#[tokio::test]
async fn test_connected_dynamic_leg_failure_returns_to_ivr_when_set() {
    // Regression: when meta.transfer_return_to_ivr is set and a connected
    // dynamic leg (queue agent) hangs up, the caller should be returned to
    // the IVR app instead of being hung up.
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session(dialplan).await;
    let caller_leg = LegId::from("caller");
    let agent_leg = LegId::from("queue-agent");
    let mut leg = Leg::new(agent_leg.clone());
    leg.state = LegState::Connected;
    session.legs.insert(agent_leg.clone(), leg);
    session.bridge = BridgeConfig::bridge(caller_leg, agent_leg.clone());

    // Simulate a queue-transfer that set return_app
    session.meta.transfer_return_app = Some(ReturnAppSpec {
        app_name: "ivr".to_string(),
        params: serde_json::json!({"file": "main-menu"}),
    });

    let runtime = Arc::new(StartOnlyRuntime::new());
    session.app_runtime = runtime.clone();

    session
        .execute_command(
            CallCommand::LegFailed {
                leg_id: agent_leg,
                reason: "Remote hung up".to_string(),
            },
            None,
        )
        .await;

    // start_ivr_app -> ensure_app_running -> start_app("ivr") should have fired.
    assert_eq!(
        runtime.start_calls.load(Ordering::SeqCst),
        1,
        "IVR app should be started on agent hangup"
    );
    // transfer_return_to_ivr should be consumed
    assert!(session.meta.transfer_return_app.is_none());
    // Caller should NOT be in pending_hangup (IVR took over)
    let caller_dialog_id = session
        .caller_dialog
        .as_ref()
        .map(|d| d.id())
        .expect("caller dialog present");
    assert!(!session.pending_hangup.contains(&caller_dialog_id));
}

#[tokio::test]
async fn test_connected_dynamic_leg_failure_without_bridge_still_hangs_up_caller() {
    // Incident 2026-09-17: a queue agent answered but the media bridge never
    // armed (ICE incomplete on the agent leg). The agent's BYE removed the leg
    // without cascading, leaving the caller connected forever (no BYE, no
    // recording stop, no call record). The dynamic-leg path must cascade like
    // handle_callee_state does for tracked callee dialogs — bridge or not.
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session(dialplan).await;
    let agent_leg = LegId::from("queue-agent");
    let mut leg = Leg::new(agent_leg.clone());
    leg.state = LegState::Connected;
    session.legs.insert(agent_leg.clone(), leg);
    // NOTE: no session.bridge configured on purpose.

    let caller_dialog_id = session
        .caller_dialog
        .as_ref()
        .map(|d| d.id())
        .expect("caller dialog present");
    session
        .execute_command(
            CallCommand::LegFailed {
                leg_id: agent_leg.clone(),
                reason: "Remote hung up".to_string(),
            },
            None,
        )
        .await;

    assert!(
        session.pending_hangup.contains(&caller_dialog_id),
        "connected dynamic B-leg BYE without an armed bridge must still hang up the caller"
    );
    // The failed leg must be fully reaped, not just cascaded.
    assert!(
        session.legs.get(&agent_leg).is_none(),
        "failed leg must be removed from the registry"
    );
}

#[tokio::test]
async fn test_connected_dynamic_leg_failure_without_bridge_returns_to_ivr_when_set() {
    // Same incident shape as
    // test_connected_dynamic_leg_failure_without_bridge_still_hangs_up_caller,
    // but with a pending return app: the cascade must behave identically to
    // the bridge-based trigger — return app wins over caller hangup even when
    // the media bridge never armed.
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session(dialplan).await;
    let agent_leg = LegId::from("queue-agent");
    let mut leg = Leg::new(agent_leg.clone());
    leg.state = LegState::Connected;
    session.legs.insert(agent_leg.clone(), leg);
    // NOTE: no session.bridge configured on purpose.

    session.meta.transfer_return_app = Some(ReturnAppSpec {
        app_name: "ivr".to_string(),
        params: serde_json::json!({"file": "main-menu"}),
    });
    let runtime = Arc::new(StartOnlyRuntime::new());
    session.app_runtime = runtime.clone();

    session
        .execute_command(
            CallCommand::LegFailed {
                leg_id: agent_leg,
                reason: "Remote hung up".to_string(),
            },
            None,
        )
        .await;

    assert_eq!(
        runtime.start_calls.load(Ordering::SeqCst),
        1,
        "IVR app must start on B-leg BYE even without an armed bridge"
    );
    assert!(session.meta.transfer_return_app.is_none());
    let caller_dialog_id = session
        .caller_dialog
        .as_ref()
        .map(|d| d.id())
        .expect("caller dialog present");
    assert!(!session.pending_hangup.contains(&caller_dialog_id));
}

#[tokio::test]
async fn test_hold_b_leg_failure_still_hangs_up_caller() {
    // The B-leg put on Hold (e.g. during a consult flow) still counts as the
    // session's B-leg (resolve_transfer_leg includes Hold) — its remote BYE
    // must cascade.
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session(dialplan).await;
    let agent_leg = LegId::from("queue-agent");
    let mut leg = Leg::new(agent_leg.clone());
    leg.state = LegState::Hold;
    session.legs.insert(agent_leg.clone(), leg);

    let caller_dialog_id = session
        .caller_dialog
        .as_ref()
        .map(|d| d.id())
        .expect("caller dialog present");
    session
        .execute_command(
            CallCommand::LegFailed {
                leg_id: agent_leg.clone(),
                reason: "Remote hung up".to_string(),
            },
            None,
        )
        .await;

    assert!(
        session.pending_hangup.contains(&caller_dialog_id),
        "Hold B-leg BYE must still hang up the caller"
    );
    assert!(session.legs.get(&agent_leg).is_none());
}

#[tokio::test]
async fn test_consult_leg_failure_does_not_hang_up_caller() {
    // A consult leg BYE is a normal flow event (consultation ends, control
    // returns to the agent leg): it must NOT cascade. The original agent leg
    // sits in Hold while the consult leg is Connected.
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session(dialplan).await;
    let agent_leg = LegId::from("queue-agent");
    let mut agent = Leg::new(agent_leg);
    agent.state = LegState::Hold;
    let consult_leg = LegId::from("consult");
    let mut consult = Leg::new(consult_leg.clone());
    consult.state = LegState::Connected;
    session.legs.insert(LegId::from("queue-agent"), agent);
    session.legs.insert(consult_leg.clone(), consult);

    let caller_dialog_id = session
        .caller_dialog
        .as_ref()
        .map(|d| d.id())
        .expect("caller dialog present");
    session
        .execute_command(
            CallCommand::LegFailed {
                leg_id: consult_leg.clone(),
                reason: "Remote hung up".to_string(),
            },
            None,
        )
        .await;

    assert!(
        !session.pending_hangup.contains(&caller_dialog_id),
        "consult leg BYE must not hang up the caller"
    );
    // The consult leg is reaped, but the held agent B-leg must survive with
    // its state untouched — the consultation ended, the call did not.
    assert!(session.legs.get(&consult_leg).is_none());
    let agent = session
        .legs
        .get(&LegId::from("queue-agent"))
        .expect("agent leg must survive consult leg failure");
    assert_eq!(agent.state, LegState::Hold);
}

#[tokio::test]
async fn bridge_rtp_dtmf_reaches_return_app_once_without_stale_app_injection() {
    use rustrtc::peer_connection::RtpObserver;

    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut session = build_session(dialplan).await;
    let runtime = Arc::new(BridgeReturnRuntime::new());
    session.app_runtime = runtime.clone();

    let (bridge_tx, mut bridge_rx) = mpsc::unbounded_channel();
    *session.bridge_dtmf_tx.write() = Some(bridge_tx);
    session.meta.transfer_return_app = Some(ReturnAppSpec {
        app_name: "ivr".to_string(),
        params: serde_json::json!({"file": "main-menu"}),
    });

    session
        .prepare_originate_caller_leg(vec![
            crate::media::negotiate::MediaNegotiator::codec_info_for_type(
                audio_codec::CodecType::PCMU,
            ),
        ])
        .await
        .unwrap();
    let caller_leg = session.legs.media_leg(&LegId::from("caller")).unwrap();
    caller_leg.ingress_tap().set_dtmf_payload_types(vec![101]);
    assert!(session.media.bridge.is_none());

    let packet = rustrtc::rtp::RtpPacket::new(
        rustrtc::rtp::RtpHeader::new(101, 1, 160, 1234),
        vec![6, 0x80, 0, 160],
    );
    caller_leg
        .ingress_tap()
        .on_ingress(&packet, "127.0.0.1:40000".parse().unwrap());

    let bridge_event = tokio::time::timeout(std::time::Duration::from_secs(1), bridge_rx.recv())
        .await
        .expect("bridge DTMF timeout")
        .expect("bridge DTMF channel closed");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&bridge_event).unwrap()["digit"],
        "6"
    );
    assert_eq!(runtime.inject_calls.load(Ordering::SeqCst), 0);

    // Bridge cleanup disarms forwarding before the stored return app resumes.
    *session.bridge_dtmf_tx.write() = None;
    session
        .execute_command(CallCommand::StartReturnApp, None)
        .await;

    let started_params = runtime.started_params.lock().unwrap();
    assert_eq!(started_params.len(), 1);
    assert_eq!(
        started_params[0].as_ref().unwrap()["ivr_params"]["bridge_dtmf_digits"],
        "6"
    );
}

/// Bridge return WITHOUT buffered digits (prompt finished / remote close):
/// the return-app start must still attach `bridge_step_ctx` — the resumed
/// executor needs it to self-describe the resume (`resume_from_step_id`) so
/// the provider can continue the flow instead of re-entering it (the
/// "caller hears the menu again" regression). Snapshot is consumed exactly
/// once, so a later unrelated return can never attach a stale context.
#[tokio::test]
async fn bridge_close_without_digits_still_carries_step_ctx_to_return_app() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut session = build_session(dialplan).await;
    let runtime = Arc::new(BridgeReturnRuntime::new());
    session.app_runtime = runtime.clone();

    session.meta.transfer_return_app = Some(ReturnAppSpec {
        app_name: "ivr".to_string(),
        params: serde_json::json!({"file": "main-menu"}),
    });

    // Simulate a bridge hand-off + close: the live context is armed at
    // connect time and snapshotted into `resumed_bridge_ctx` at
    // `VoipBridgeClosed` — here we arm both directly, the way the real
    // paths leave them.
    *session.bridge_trace_context.lock() = Some(crate::proxy::proxy_call::sip_session::BridgeTraceContext {
        step_id: Some("1000141102024500020003".to_string()),
        step_name: Some("菜单".to_string()),
        resumable: true,
        ..Default::default()
    });
    *session.resumed_bridge_ctx.lock() = session.bridge_trace_context.lock().clone();

    session
        .execute_command(CallCommand::StartReturnApp, None)
        .await;

    // Scope the guard: BridgeReturnRuntime::start_app re-locks the same
    // mutex on this thread — holding it across the second execute_command
    // would self-deadlock.
    {
        let started_params = runtime.started_params.lock().unwrap();
        assert_eq!(started_params.len(), 1);
        let params = started_params[0].as_ref().unwrap();
        let step_ctx = params["ivr_params"]["bridge_step_ctx"]
            .as_str()
            .expect("no-digit bridge return must attach bridge_step_ctx to the return ivr_params");
        assert!(
            step_ctx.contains("1000141102024500020003"),
            "bridge_step_ctx must carry the suspension point, got: {step_ctx}"
        );
        assert!(
            !step_ctx.contains("resumable") || step_ctx.contains("\"resumable\":true"),
            "serialized ctx must survive the round-trip: {step_ctx}"
        );
        assert!(
            params["ivr_params"].get("bridge_dtmf_digits").is_none(),
            "no digits were buffered — the key must be absent, got: {params:?}"
        );
    }

    // Snapshot consumed exactly once: a later return (e.g. CSAT) must NOT
    // re-attach the stale bridge context.
    session.meta.transfer_return_app = Some(ReturnAppSpec {
        app_name: "ivr".to_string(),
        params: serde_json::json!({"file": "main-menu"}),
    });
    session
        .execute_command(CallCommand::StartReturnApp, None)
        .await;
    let started_params = runtime.started_params.lock().unwrap();
    assert_eq!(started_params.len(), 2);
    let second = started_params[1].as_ref().unwrap();
    assert!(
        second["ivr_params"].get("bridge_step_ctx").is_none(),
        "stale bridge ctx must not leak into an unrelated return, got: {second:?}"
    );
}

#[tokio::test]
async fn test_media_proxy_auto_keeps_plain_targets_bypass_without_recording() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto)
        .with_targets(DialStrategy::Sequential(vec![]));

    let session = build_session(dialplan).await;
    assert_eq!(session.media_profile.path, MediaPathMode::Bypass);
}

#[test]
fn recording_disabled_still_arms_capture_and_allows_on_demand_start() {
    let media_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1).thread_name("recording-log-test-media")
        .enable_all().build().unwrap();
    let control_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all().build().unwrap();
    control_runtime.block_on(async {
        for filter in [
            "trace",
            "warn,rustpbx_media=debug",
            "warn,rustpbx_media::recorder=debug,rustpbx::proxy::proxy_call::sip_session=warn",
        ] {
            let (logs, _log_guard, _interest) = crate::log_capture::LogCapture::start_filtered(filter);
            let dir = tempfile::tempdir().expect("tempdir");
            let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
                "ivr".to_string(),
                None,
                true,
            );
            // Recording policy left disabled: the capture tap is armed unconditionally
            // so a call can start recording on demand at any stage (IVR node, agent
            // connect, API command) regardless of the routing-time policy.
            let mut session = build_session(dialplan).await;

            {
                // This control runtime is current-thread, so the enter guard cannot migrate.
                let _media_guard = media_runtime.enter();
                setup_recording_test_media(&mut session).await;
            }

            {
                let recording = &session.media.recording;
                assert!(
                    recording.has_recorder_task(),
                    "capture sender/task must be armed even with recording disabled"
                );
                assert!(
                    !recording.has_recorder().await,
                    "no recorder backend may be installed until recording starts"
                );
            }

            // On-demand start succeeds without recording enabled.
            let out_path = dir.path().join("ondemand.wav");
            let result = session
                .execute_command(
                    CallCommand::StartRecording {
                        config: crate::call::domain::RecordConfig {
                            path: out_path.to_string_lossy().into_owned(),
                            ..Default::default()
                        },
                    },
                    None,
                )
                .await;
            assert!(
                result.success,
                "on-demand start must succeed with recording disabled: {result:?}"
            );
            {
                let recording = &session.media.recording;
                assert!(
                    recording.has_recorder().await,
                    "recorder must be installed by the on-demand start"
                );
            }
            {
                let recording = &mut session.media.recording;
                recording
                    .stop_recording()
                    .await
                    .expect("stop on-demand recorder");
            }
            let text = logs.text();
            let created = text.lines().find(|line| line.contains("Creating recorder:"))
                .expect("asynchronous recorder initialization must emit its diagnostic");
            assert!(created.contains("recording-log-test-media"), "{created}");
            assert!(created.contains("session_id=test-session"), "{filter}: {created}");
            assert!(logs.search("test-session").await.iter()
                .any(|line| line.contains("Creating recorder:")));
        }
    });
}

#[tokio::test]
async fn recording_enabled_manual_start_creates_idle_capture_task() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("manual.wav").to_string_lossy().into_owned();
    let recording = crate::call::CallRecordingConfig {
        enabled: true,
        option: Some(crate::media::recorder::RecorderOption::new(path.clone())),
        auto_start: false,
        auto_start_at: crate::config::RecordingAutoStartAt::Media,
        discard_unanswered: false,
        recording_type: crate::config::RecordingType::Local,
        stereo_swap: false,
        stereo_mode: None,
    };
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto)
        .with_application("ivr".to_string(), None, true)
        .with_recording(recording);
    let mut session = build_session(dialplan).await;

    setup_recording_test_media(&mut session).await;

    assert!(
        session.media.recording.has_recorder_task(),
        "enabled recording must prepare the capture sender/task"
    );
    assert!(
        !std::path::Path::new(&path).exists(),
        "auto_start=false must leave the recorder backend idle"
    );
    {
        let recording = &mut session.media.recording;
        recording
            .stop_recording()
            .await
            .expect("stop idle recorder");
    }
}

#[tokio::test]
async fn file_recording_default_starts_at_media_setup() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("auto.wav").to_string_lossy().into_owned();
    let recording = crate::call::CallRecordingConfig {
        enabled: true,
        option: Some(crate::media::recorder::RecorderOption::new(path.clone())),
        auto_start: true,
        auto_start_at: crate::config::RecordingAutoStartAt::Media,
        discard_unanswered: false,
        recording_type: crate::config::RecordingType::Local,
        stereo_swap: false,
        stereo_mode: None,
    };
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto)
        .with_application("ivr".to_string(), None, true)
        .with_recording(recording);
    let mut session = build_session(dialplan).await;

    setup_recording_test_media(&mut session).await;
    assert!(
        session.media.recording.has_recorder().await,
        "caller media setup must install the recorder implementation"
    );

    assert!(
        std::path::Path::new(&path).exists(),
        "media timing must initialize the file recorder during caller media setup"
    );
    {
        let recording = &mut session.media.recording;
        assert!(
            recording
                .stop_recording()
                .await
                .expect("stop file recorder")
                .is_some(),
            "active file recorder must return a finalized result"
        );
    }
}

#[tokio::test]
async fn file_recording_answer_timing_waits_after_media_setup() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir
        .path()
        .join("answer-only.wav")
        .to_string_lossy()
        .into_owned();
    let recording = crate::call::CallRecordingConfig {
        enabled: true,
        option: Some(crate::media::recorder::RecorderOption::new(path.clone())),
        auto_start: true,
        auto_start_at: crate::config::RecordingAutoStartAt::Answer,
        discard_unanswered: false,
        recording_type: crate::config::RecordingType::Local,
        stereo_swap: false,
        stereo_mode: None,
    };
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto)
        .with_application("ivr".to_string(), None, true)
        .with_recording(recording);
    let mut session = build_session(dialplan).await;

    setup_recording_test_media(&mut session).await;
    assert!(
        !std::path::Path::new(&path).exists(),
        "answer timing must not install the recorder during caller media setup"
    );
    assert!(
        !session.media.recording.has_recorder().await,
        "the recording task must remain implementation-free until answer"
    );

    session
        .set_auto_recorder()
        .await
        .expect("start recorder at final answer");
    assert!(
        session.media.recording.has_recorder().await,
        "the recording task must report the final-answer implementation"
    );
    assert!(
        std::path::Path::new(&path).exists(),
        "answer timing must install the recorder at the final answer"
    );
    // The call trace must explain that recording actually started, and the
    // resolved dialplan snapshot must be the first timeline entry.
    assert!(
        session.meta.trace.iter().any(|ev| {
            ev.kind == crate::call_errors::TraceKind::Recording
                && ev.code.as_deref() == Some("recording.started")
        }),
        "expected a recording.started trace event; trace = {:?}",
        session.meta.trace
    );
    assert_eq!(
        session.meta.trace.first().map(|ev| ev.kind),
        Some(crate::call_errors::TraceKind::Dialplan),
        "the first trace entry must be the dialplan snapshot: {:?}",
        session.meta.trace.first()
    );
    {
        let recording = &mut session.media.recording;
        recording
            .stop_recording()
            .await
            .expect("stop file recorder");
    }
}

#[tokio::test]
async fn recording_stop_leaves_stopped_trace_event_with_segment_detail() {
    // A stopped recording segment must leave a `recording.stopped` timeline
    // entry (path + duration + segment type) so a missing
    // `recording.uploaded` points at the upload pipeline, not the capture.
    use rustrtc::peer_connection::RtpObserver;
    use rustrtc::rtp::{RtpHeader, RtpPacket};

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir
        .path()
        .join("stopped-trace.wav")
        .to_string_lossy()
        .into_owned();
    let recording = crate::call::CallRecordingConfig {
        enabled: true,
        option: Some(crate::media::recorder::RecorderOption::new(path.clone())),
        auto_start: true,
        auto_start_at: crate::config::RecordingAutoStartAt::Answer,
        discard_unanswered: false,
        recording_type: crate::config::RecordingType::Local,
        stereo_swap: false,
        stereo_mode: None,
    };
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto)
        .with_application("ivr".to_string(), None, true)
        .with_recording(recording);
    let mut session = build_session(dialplan).await;

    setup_recording_test_media(&mut session).await;
    session
        .set_auto_recorder()
        .await
        .expect("start recorder at final answer");

    // Feed a few RTP packets so the segment carries real media.
    let peer = session.legs.media_leg(&LegId::from("caller")).unwrap();
    let tap = peer.ingress_tap();
    let mut encoder = audio_codec::create_encoder(audio_codec::CodecType::PCMU);
    let addr: std::net::SocketAddr = "127.0.0.1:12345".parse().unwrap();
    for seq in 0..10u16 {
        let packet = RtpPacket::new(
            RtpHeader::new(0, seq, seq as u32 * 160, 1234),
            encoder.encode(&vec![8000i16; 160]).to_vec(),
        );
        tap.on_ingress(&packet, addr);
    }

    session.finalize_recording_for_app_shutdown().await;

    assert!(
        std::path::Path::new(&path).exists(),
        "the finalized segment must be on disk"
    );
    let stopped = session
        .meta
        .trace
        .iter()
        .find(|ev| ev.code.as_deref() == Some("recording.stopped"))
        .expect("recording.stopped trace event after finalize");
    assert_eq!(stopped.kind, crate::call_errors::TraceKind::Recording);
    assert!(
        stopped.detail.as_ref().is_some_and(|d| {
            d.get("segment_type").and_then(|v| v.as_str()) == Some("full")
                && d.get("path").and_then(|v| v.as_str()) == Some(path.as_str())
        }),
        "stopped event must carry segment_type=full and the file path: {:?}",
        stopped.detail
    );
}

#[tokio::test]
async fn sipflow_recording_default_starts_at_media_setup() {
    use rustrtc::peer_connection::RtpObserver;

    let backend = Arc::new(CountingSipflowBackend {
        rtp_records: AtomicUsize::new(0),
    });
    let (server, _) = create_test_server_with_config_and_sipflow_backend(
        ProxyConfig::default(),
        Some(backend.clone()),
    )
    .await;
    let recording = crate::call::CallRecordingConfig {
        enabled: true,
        option: None,
        auto_start: true,
        auto_start_at: crate::config::RecordingAutoStartAt::Media,
        discard_unanswered: false,
        recording_type: crate::config::RecordingType::Sipflow,
        stereo_swap: false,
        stereo_mode: None,
    };
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto)
        .with_application("ivr".to_string(), None, true)
        .with_recording(recording);
    let mut session = build_session_on_server(server, dialplan).await;

    setup_recording_test_media(&mut session).await;
    let packet = rustrtc::rtp::RtpPacket::new(
        rustrtc::rtp::RtpHeader::new(0, 1, 160, 1234),
        vec![0xff; 160],
    );
    session
        .legs
        .media_leg(&LegId::from("caller"))
        .expect("caller leg")
        .ingress_tap()
        .on_ingress(&packet, "127.0.0.1:40000".parse().unwrap());

    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while backend.rtp_records.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("SipFlow recorder did not receive RTP after media setup");

    {
        let recording = &mut session.media.recording;
        recording
            .stop_recording()
            .await
            .expect("stop SipFlow recorder");
    }
}

#[tokio::test]
async fn sipflow_recording_auto_start_false_keeps_backend_idle() {
    use rustrtc::peer_connection::RtpObserver;

    let backend = Arc::new(CountingSipflowBackend {
        rtp_records: AtomicUsize::new(0),
    });
    let (server, _) = create_test_server_with_config_and_sipflow_backend(
        ProxyConfig::default(),
        Some(backend.clone()),
    )
    .await;
    let recording = crate::call::CallRecordingConfig {
        enabled: true,
        option: None,
        auto_start: false,
        auto_start_at: crate::config::RecordingAutoStartAt::Media,
        discard_unanswered: false,
        recording_type: crate::config::RecordingType::Sipflow,
        stereo_swap: false,
        stereo_mode: None,
    };
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto)
        .with_application("ivr".to_string(), None, true)
        .with_recording(recording);
    let mut session = build_session_on_server(server, dialplan).await;

    setup_recording_test_media(&mut session).await;
    let recording = &session.media.recording;
    assert!(
        recording.has_recorder_task(),
        "enabled manual recording must prepare the capture sender/task"
    );
    let packet = rustrtc::rtp::RtpPacket::new(
        rustrtc::rtp::RtpHeader::new(0, 1, 160, 1234),
        vec![0xff; 160],
    );
    session
        .legs
        .media_leg(&LegId::from("caller"))
        .expect("caller leg")
        .ingress_tap()
        .on_ingress(&packet, "127.0.0.1:40000".parse().unwrap());
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    assert_eq!(
        backend.rtp_records.load(Ordering::SeqCst),
        0,
        "auto_start=false must not activate the SipFlow backend"
    );

    {
        let recording = &mut session.media.recording;
        recording
            .stop_recording()
            .await
            .expect("stop idle recorder");
    }
}

#[tokio::test]
async fn test_session_captures_rewritten_dialplan_uris_for_call_record() {
    let caller = rsipstack::sip::Uri::try_from("sip:rewritten-caller@source.example.com").unwrap();
    let callee = rsipstack::sip::Uri::try_from("sip:001234@carrier.example.com:5060").unwrap();
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto)
        .with_caller(caller)
        .with_targets(DialStrategy::Sequential(vec![crate::call::Location {
            aor: callee,
            ..Default::default()
        }].into_iter().map(Into::into).collect()));

    let session = build_session(dialplan).await;
    let snapshot = session.record_snapshot();

    assert_eq!(
        snapshot.routed_caller.as_deref(),
        Some("sip:rewritten-caller@source.example.com")
    );
    assert_eq!(
        snapshot.routed_callee.as_deref(),
        Some("sip:001234@carrier.example.com:5060")
    );
}

/// Session user data set through the RWI gateway (REST `PUT .../userdata` or
/// `call.set_userdata`) must ride into the CDR metadata under the namespaced
/// `user_data` key.
#[tokio::test]
async fn test_record_snapshot_includes_session_user_data() {
    use crate::rwi::gateway::RwiGateway;
    use parking_lot::RwLock as PlRwLock;

    let gateway = Arc::new(PlRwLock::new(RwiGateway::new()));
    let (server, _config) =
        create_test_server_with_rwi_gateway(ProxyConfig::default(), gateway.clone()).await;

    // Simulate a REST/RWI write for this session before the record is built.
    {
        let mut gw = gateway.write();
        gw.meta_store
            .insert("test-session".into(), Default::default());
        let mut data = serde_json::Map::new();
        data.insert("crm_id".to_string(), serde_json::json!("C-1001"));
        gw.set_user_data(&"test-session".to_string(), data)
            .expect("user data accepted for live session");
    }

    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let session = build_session_on_server(server, dialplan).await;
    let snapshot = session.record_snapshot();

    let user_data = snapshot
        .metadata
        .get("user_data")
        .and_then(|v| v.as_object())
        .expect("user_data object must be present in CDR metadata");
    assert_eq!(
        user_data.get("crm_id").and_then(|v| v.as_str()),
        Some("C-1001")
    );
}

/// No user data set → no `user_data` key in the CDR metadata.
#[tokio::test]
async fn test_record_snapshot_omits_user_data_when_unset() {
    use crate::rwi::gateway::RwiGateway;
    use parking_lot::RwLock as PlRwLock;

    let gateway = Arc::new(PlRwLock::new(RwiGateway::new()));
    let (server, _config) =
        create_test_server_with_rwi_gateway(ProxyConfig::default(), gateway.clone()).await;

    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let session = build_session_on_server(server, dialplan).await;
    let snapshot = session.record_snapshot();

    assert!(
        !snapshot.metadata.contains_key("user_data"),
        "user_data must be absent when nothing was set, got {:?}",
        snapshot.metadata.get("user_data")
    );
}

#[tokio::test]
async fn test_record_snapshot_flags_silent_legs_only_when_answered() {
    // MediaProxyMode::All anchors the MediaBridge so per-leg counters exist.
    let dialplan = build_dialplan_with_mode(MediaProxyMode::All);
    let mut session = build_session(dialplan).await;
    setup_recording_test_media(&mut session).await;

    // Not answered (e.g. caller cancelled while ringing): silent legs are
    // expected and must NOT be flagged.
    let snapshot = session.record_snapshot();
    assert!(
        !snapshot.metadata.contains_key("error_code"),
        "unanswered calls must not carry leg_media_incomplete, got {:?}",
        snapshot.metadata.get("error_code")
    );

    // Answered, caller leg silent. The callee check is gated on
    // `ever_connected_callee` (IVR/app B-legs never receive remote RTP), so
    // only the caller is flagged here.
    session.meta.answer_time = Some(std::time::Instant::now());
    let snapshot = session.record_snapshot();
    assert_eq!(
        snapshot.metadata.get("error_code").and_then(|v| v.as_str()),
        Some("proxy.leg_media_incomplete")
    );
    assert_eq!(
        snapshot
            .metadata
            .get("mediaIssueLegs")
            .and_then(|v| v.as_str()),
        Some("caller")
    );
    assert_eq!(
        snapshot
            .metadata
            .get("error_detail")
            .and_then(|v| v.as_str()),
        Some("no media from the caller leg")
    );
    let trace = snapshot
        .metadata
        .get("trace")
        .and_then(|v| v.as_array())
        .expect("trace array present");
    assert!(
        trace.iter().any(|ev| ev["kind"] == "media_issue"
            && ev["code"] == "proxy.leg_media_incomplete"
            && ev["severity"] == "warn"
            && ev["detail"]["legs"] == "caller"),
        "expected a media_issue trace event for the caller, got {trace:?}"
    );

    // Both legs silent (callee answered for real) → caller+callee.
    session.meta.ever_connected_callee = true;
    let snapshot = session.record_snapshot();
    assert_eq!(
        snapshot
            .metadata
            .get("mediaIssueLegs")
            .and_then(|v| v.as_str()),
        Some("caller+callee")
    );

    // Once caller media flows, only the callee leg remains flagged.
    use rustrtc::peer_connection::RtpObserver;
    {
        let packet = rustrtc::rtp::RtpPacket::new(
            rustrtc::rtp::RtpHeader::new(0, 2, 160, 1234),
            vec![0xff; 160],
        );
        session
            .legs
            .media_leg(&LegId::from("caller"))
            .expect("caller leg")
            .ingress_tap()
            .on_ingress(&packet, "127.0.0.1:40000".parse().unwrap());
    }
    let snapshot = session.record_snapshot();
    assert_eq!(
        snapshot
            .metadata
            .get("mediaIssueLegs")
            .and_then(|v| v.as_str()),
        Some("callee")
    );

    // All legs with media → not flagged at all.
    {
        let packet = rustrtc::rtp::RtpPacket::new(
            rustrtc::rtp::RtpHeader::new(0, 3, 160, 4321),
            vec![0xff; 160],
        );
        session
            .legs
            .media_leg(&LegId::from("callee"))
            .expect("callee leg")
            .ingress_tap()
            .on_ingress(&packet, "127.0.0.1:40001".parse().unwrap());
    }
    let snapshot = session.record_snapshot();
    assert!(
        !snapshot.metadata.contains_key("error_code"),
        "fully medialized call must not be flagged, got {:?}",
        snapshot.metadata.get("error_code")
    );
}

#[tokio::test]
async fn test_start_ivr_app_restarts_after_already_running() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut session = build_session(dialplan).await;

    let runtime = Arc::new(AlreadyRunningThenOkRuntime::new());
    session.app_runtime = runtime.clone();

    session
        .start_ivr_app("hello", HashMap::new())
        .await
        .expect("start_ivr_app should recover from AlreadyRunning");

    assert_eq!(runtime.start_calls.load(Ordering::SeqCst), 2);
    assert_eq!(runtime.stop_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_start_ivr_app_restarts_even_if_stop_reports_not_running() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut session = build_session(dialplan).await;

    let runtime = Arc::new(AlreadyRunningThenOkRuntime::new().with_stop_not_running());
    session.app_runtime = runtime.clone();

    session
        .start_ivr_app("hello", HashMap::new())
        .await
        .expect("restart should continue when stop_app returns NotRunning");

    assert_eq!(runtime.start_calls.load(Ordering::SeqCst), 2);
    assert_eq!(runtime.stop_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_start_ivr_app_propagates_non_retryable_start_error() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut session = build_session(dialplan).await;

    session.app_runtime = Arc::new(AlwaysFailStartRuntime);

    let err = session
        .start_ivr_app("hello", HashMap::new())
        .await
        .expect_err("non-AlreadyRunning error should be returned");
    assert!(
        err.to_string().contains("Failed to start IVR 'hello'"),
        "unexpected error: {}",
        err
    );
}

/// When `start_app` fails in the Application flow (e.g. a missing IVR config
/// file makes the factory return `None`), `execute_dialplan` must surface a
/// structured failure: set the standardized `ivr.start_failed` error code,
/// append an Error-level Ivr trace event, and return a 5xx rejection so the
/// caller hears the configured failure tone (`RingbackAudio::error`) instead
/// of ringing until the ring-timeout. Regression for the silent-Ok bug where
/// the failure was swallowed and the caller hung for 60s on a 408.
#[tokio::test]
async fn test_execute_dialplan_application_start_failure_sets_error_code_and_trace() {
    use rsipstack::dialog::dialog::DialogState;

    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut session = build_session(dialplan).await;
    session.app_runtime = Arc::new(AlwaysFailStartRuntime);

    let (_tx, mut rx) = mpsc::unbounded_channel::<DialogState>();
    let err = session
        .execute_dialplan(&mut rx)
        .await
        .expect_err("application start failure should surface as a dialplan error");
    assert_eq!(
        err.0, 500,
        "expected 500 rejection for IVR start failure, got {}",
        err.0
    );

    assert_eq!(
        session.meta.error_code.map(|i| i.code),
        Some("ivr.start_failed"),
        "IVR start failure must record the ivr.start_failed error code"
    );

    let ivr_err = session
        .meta
        .trace
        .iter()
        .find(|e| {
            e.kind == crate::call_errors::TraceKind::Ivr
                && e.severity == Some(crate::call_errors::ErrSeverity::Error)
        })
        .expect("an Error-level Ivr trace event must be appended on start failure");
    assert_eq!(ivr_err.code.as_deref(), Some("ivr.start_failed"));

    assert!(
        !session
            .meta
            .trace
            .iter()
            .any(|e| e.message.contains("started")),
        "the misleading 'Application started' Info trace must NOT be recorded on failure"
    );
}

#[tokio::test]
async fn test_start_ivr_app_reports_restart_failure_when_second_start_fails() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut session = build_session(dialplan).await;

    let runtime = Arc::new(AlreadyRunningThenOkRuntime::new().with_second_start_error());
    session.app_runtime = runtime.clone();

    let err = session
        .start_ivr_app("hello", HashMap::new())
        .await
        .expect_err("second start failure should be surfaced");
    assert!(
        err.to_string().contains("Failed to restart IVR 'hello'"),
        "unexpected error: {}",
        err
    );
    assert_eq!(runtime.start_calls.load(Ordering::SeqCst), 2);
    assert_eq!(runtime.stop_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn test_queue_fallback_without_prompt_maps_to_hangup() {
    let queue = RouteQueueConfig {
        name: Some("support".to_string()),
        fallback: Some(RouteQueueFallbackConfig {
            failure_code: Some(486),
            failure_reason: Some("All agents unavailable".to_string()),
            ..Default::default()
        }),
        ..RouteQueueConfig::default()
    };

    let plan = queue.to_queue_plan().expect("queue plan should build");
    match plan.fallback {
        Some(QueueFallbackAction::Failure(FailureAction::Hangup { .. })) => {}
        other => panic!("expected Hangup fallback, got {:?}", other),
    }
}

#[tokio::test]
async fn test_queue_transfer_without_return_to_ivr_starts_queue_app() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let config = make_queue_hangup_config("support");
    let mut session = build_session_with_config(dialplan, config).await;

    let runtime = Arc::new(StartOnlyRuntime::new());
    session.app_runtime = runtime.clone();

    session
        .handle_queue_transfer("support", None, Vec::new(), None)
        .await
        .expect("queue app should start");
    assert_eq!(runtime.start_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_queue_transfer_return_to_ivr_starts_queue_app_and_sets_meta() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let config = make_queue_hangup_config("support");
    let mut session = build_session_with_config(dialplan, config).await;

    let runtime = Arc::new(StartOnlyRuntime::new());
    session.app_runtime = runtime.clone();

    session
        .handle_queue_transfer(
            "support",
            Some(crate::proxy::proxy_call::sip_session::ReturnTargetSpec {
                app_name: "ivr".to_string(),
                target: Some("hello".to_string()),
                params: HashMap::new(),
            }),
            Vec::new(),
            None,
        )
        .await
        .expect("queue app should start with return_app");

    assert_eq!(runtime.start_calls.load(Ordering::SeqCst), 1);
    assert!(session.meta.transfer_return_app.is_some());
    assert_eq!(
        session.meta.transfer_return_app.as_ref().unwrap().app_name,
        "ivr"
    );
}

// ─── accept_call connected_callee regression tests ───────────────────────────

#[tokio::test]
async fn test_accept_call_fires_connected_hook_only_for_callee_answer() {
    for application in [None, Some("queue"), Some("ivr")] {
        let mut dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
        if let Some(app) = application {
            dialplan = dialplan.with_application(app.to_string(), None, true);
        }
        let (mut server, _) = create_test_server().await;
        let (hook, _, _, connected) = RingingRecordingHook::new();
        Arc::get_mut(&mut server).unwrap().session_hooks = Arc::new(vec![Arc::new(hook)]);
        let mut session = build_session_on_server(server, dialplan).await;
        session.accept_call(None, None).await.unwrap();
        session.accept_call(None, None).await.unwrap();
        assert_eq!(
            connected.load(Ordering::SeqCst),
            0,
            "caller-only answer: {application:?}"
        );
        session
            .accept_call(Some("sip:agent@rustpbx.com".into()), None)
            .await
            .unwrap();
        assert_eq!(
            connected.load(Ordering::SeqCst),
            1,
            "callee answer: {application:?}"
        );
    }
}

/// accept_call must set connected_callee for a plain P2P (Targets, no bridge) call.
///
/// Regression: the fix must not prevent connected_callee from being assigned.
#[tokio::test]
async fn test_accept_call_sets_connected_callee_for_p2p_targets_flow() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto)
        .with_targets(crate::call::DialStrategy::Sequential(vec![]));
    let mut session = build_session(dialplan).await;

    session
        .accept_call(Some("sip:bob@rustpbx.com".to_string()), None)
        .await
        .expect("accept_call should succeed for P2P call");

    assert_eq!(
        session.meta.connected_callee,
        Some("sip:bob@rustpbx.com".to_string()),
        "connected_callee must be set after accept_call"
    );
}

/// accept_call must set connected_callee for an Application-flow (IVR/Queue) call.
#[tokio::test]
async fn test_accept_call_sets_connected_callee_for_application_ivr_flow() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut session = build_session(dialplan).await;

    session
        .accept_call(Some("sip:agent@rustpbx.com".to_string()), None)
        .await
        .expect("accept_call should succeed for IVR flow");

    assert_eq!(
        session.meta.connected_callee,
        Some("sip:agent@rustpbx.com".to_string()),
        "connected_callee must be set after accept_call in IVR/Application flow"
    );
}

/// For bridge-based calls (Targets flow, e.g. wholesale with WebRTC caller),
/// accept_call() must complete without panic and set connected_callee.
#[tokio::test]
async fn test_accept_call_for_bridge_wholesale_flow_sets_connected_callee() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto)
        .with_targets(crate::call::DialStrategy::Sequential(vec![]));
    let mut session = build_session(dialplan).await;

    session
        .accept_call(Some("sip:trunk@wholesale.example".to_string()), None)
        .await
        .expect("accept_call should succeed for bridge-based wholesale call");

    assert_eq!(
        session.meta.connected_callee,
        Some("sip:trunk@wholesale.example".to_string()),
        "connected_callee must be set after accept_call for bridge-based call"
    );
}

/// Calling accept_call twice (re-INVITE / transfer scenario) must succeed
/// without panic, and connected_callee must be updated to the new value.
#[tokio::test]
async fn test_accept_call_twice_updates_connected_callee() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto)
        .with_targets(crate::call::DialStrategy::Sequential(vec![]));
    let mut session = build_session(dialplan).await;

    // First accept — callee A
    session
        .accept_call(Some("sip:a@example.com".to_string()), None)
        .await
        .expect("first accept_call should succeed");
    assert_eq!(
        session.meta.connected_callee,
        Some("sip:a@example.com".to_string())
    );

    // Second accept — callee B (re-INVITE / transfer scenario).
    session
        .accept_call(Some("sip:b@example.com".to_string()), None)
        .await
        .expect("second accept_call should not panic or fail");
    assert_eq!(
        session.meta.connected_callee,
        Some("sip:b@example.com".to_string())
    );
}

// ─── Call-trace answer/agent regression tests ────────────────────────────────

/// A repeated self/app answer (e.g. `auto_answer` on app start combined with
/// the app's own `ctrl.answer()` in `on_enter`) must not append a second
/// "Call answered" trace event.
#[tokio::test]
async fn test_accept_call_duplicate_app_answer_records_single_answer_trace() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut session = build_session(dialplan).await;

    session
        .accept_call(None, None)
        .await
        .expect("first app accept_call should succeed");
    session
        .accept_call(None, None)
        .await
        .expect("duplicate app accept_call should be a no-op");

    let answers: Vec<_> = session
        .meta
        .trace
        .iter()
        .filter(|e| e.kind == crate::call_errors::TraceKind::Answer)
        .collect();
    assert_eq!(
        answers.len(),
        1,
        "duplicate app answer must not append a second Answer trace"
    );
}

/// An agent/callee answer must still record an Answer trace and enrich it with
/// agent identity (resolved_agent_id or callee user-part) and queue context.
#[tokio::test]
async fn test_accept_call_agent_answer_trace_carries_agent_detail() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "queue".to_string(),
        None,
        false,
    );
    let mut session = build_session(dialplan).await;

    session.meta.queue_name = Some("support".to_string());
    {
        let mut ext = session.extensions.write();
        let mut map: HashMap<String, String> = HashMap::new();
        map.insert("resolved_agent_id".to_string(), "1001".to_string());
        ext.insert(map);
    }

    session
        .accept_call(Some("sip:1001@rustpbx.com".to_string()), None)
        .await
        .expect("agent accept_call should succeed");

    let answer = session
        .meta
        .trace
        .iter()
        .find(|e| e.kind == crate::call_errors::TraceKind::Answer)
        .expect("agent answer should record an Answer trace");
    let detail = answer
        .detail
        .as_ref()
        .expect("agent answer trace should carry detail");
    assert_eq!(detail["agent_id"].as_str(), Some("1001"));
    assert_eq!(detail["callee"].as_str(), Some("sip:1001@rustpbx.com"));
    assert_eq!(detail["queue_name"].as_str(), Some("support"));
}

/// The terminal End trace event must carry a real elapsed timestamp, not the
/// default 0 (which rendered as "+0ms" in the console UI).
#[tokio::test]
async fn test_record_snapshot_end_trace_has_real_timestamp() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let mut session = build_session(dialplan).await;

    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    session.meta.hangup_reason = Some(crate::callrecord::CallRecordHangupReason::ByCaller);

    let snapshot = session.record_snapshot();
    let trace = snapshot
        .metadata
        .get("trace")
        .expect("snapshot should carry a trace array")
        .as_array()
        .expect("trace must be an array");
    let end = trace
        .iter()
        .find(|e| e["kind"] == "end")
        .expect("trace should contain an End event");
    let ts = end["ts"].as_i64().expect("End event must have ts");
    assert!(ts > 0, "End event ts must be non-zero, got {ts}");
}

/// Queue abandon refinement must fire even when the hangup reason was already
/// normalized to `Abandoned` (e.g. by `execute_queue`), so the CDR carries
/// `queue.abandoned` instead of a leaked "all agents unavailable" code.
#[tokio::test]
async fn test_resolve_final_hangup_reason_flags_queue_abandon_when_already_abandoned() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let mut session = build_session(dialplan).await;

    session.meta.queue_name = Some("support".to_string());
    session.meta.hangup_reason = Some(crate::callrecord::CallRecordHangupReason::Abandoned);
    // Mirror the resolved agent from the queue app's target resolution.
    {
        use std::collections::HashMap;
        let mut ext = session.extensions.write();
        let mut map = HashMap::new();
        map.insert("resolved_agent_id".to_string(), "1001".to_string());
        ext.insert(map);
    }

    session.resolve_final_hangup_reason().await;

    assert_eq!(
        session.meta.error_code.map(|info| info.code),
        Some("queue.abandoned"),
        "queue abandon must set queue.abandoned error code"
    );
    assert!(
        session
            .meta
            .trace
            .iter()
            .any(|e| e.code.as_deref() == Some("queue.abandoned")),
        "abandon must append a queue.abandoned trace event"
    );

    // The abandon trace must name the queue and carry it in the detail.
    let abandon = session
        .meta
        .trace
        .iter()
        .find(|e| e.code.as_deref() == Some("queue.abandoned"))
        .expect("queue.abandoned trace present");
    assert!(
        abandon.message.contains("support"),
        "abandon trace must name the queue, got: {}",
        abandon.message
    );
    assert_eq!(
        abandon
            .detail
            .as_ref()
            .and_then(|d| d.get("queue_name"))
            .and_then(|v| v.as_str()),
        Some("support"),
        "abandon trace detail must carry queue_name"
    );
    assert_eq!(
        abandon
            .detail
            .as_ref()
            .and_then(|d| d.get("agent"))
            .and_then(|v| v.as_str()),
        Some("1001"),
        "abandon trace detail must carry resolved agent id"
    );
}

/// The exact "agent assigned, caller hangs up before the agent answers" case:
/// `resolved_agent_id` is planted at target resolution and the agent's phone is
/// ringing, so `ever_connected_callee` stays false. The raw reason is the
/// caller's own Bye (`ByCaller`); it must be refined to a queue abandon — not
/// left as a generic caller hangup.
#[tokio::test]
async fn test_resolve_final_hangup_reason_flags_queue_abandon_while_agent_ringing() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let mut session = build_session(dialplan).await;

    session.meta.queue_name = Some("support".to_string());
    session.meta.hangup_reason = Some(crate::callrecord::CallRecordHangupReason::ByCaller);
    // Agent assigned (resolved at target-resolution time) but never answered.
    session.meta.ever_connected_callee = false;
    {
        use std::collections::HashMap;
        let mut ext = session.extensions.write();
        let mut map = HashMap::new();
        map.insert("resolved_agent_id".to_string(), "1001".to_string());
        ext.insert(map);
    }

    session.resolve_final_hangup_reason().await;

    assert_eq!(
        session.meta.hangup_reason,
        Some(crate::callrecord::CallRecordHangupReason::Abandoned),
        "hangup while the assigned agent is ringing is a queue abandon"
    );
    assert_eq!(
        session.meta.error_code.map(|info| info.code),
        Some("queue.abandoned"),
        "queue abandon must set queue.abandoned error code"
    );
    assert!(
        session
            .meta
            .trace
            .iter()
            .any(|e| e.code.as_deref() == Some("queue.abandoned")),
        "abandon must append a queue.abandoned trace event"
    );
    let abandon = session
        .meta
        .trace
        .iter()
        .find(|e| e.code.as_deref() == Some("queue.abandoned"))
        .expect("queue.abandoned trace present");
    assert_eq!(
        abandon
            .detail
            .as_ref()
            .and_then(|d| d.get("agent"))
            .and_then(|v| v.as_str()),
        Some("1001"),
        "abandon trace must name the assigned agent"
    );
}

/// A stale `ivr_end_reason = "user_hangup"` (from the IVR flow that handed the
/// call off to the queue) must NOT reclassify a queue abandon back to
/// `ByCaller` via the final IVR end-reason bridge.
#[tokio::test]
async fn test_resolve_final_hangup_reason_queue_abandon_not_overridden_by_ivr() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let mut session = build_session(dialplan).await;

    session.meta.queue_name = Some("support".to_string());
    session.meta.hangup_reason = Some(crate::callrecord::CallRecordHangupReason::ByCaller);
    session.meta.ever_connected_callee = false;
    let ctx = session
        .app_runtime
        .app_context()
        .expect("test session uses DefaultAppRuntime")
        .clone();
    ctx.set_var("ivr_end_reason", "user_hangup");

    session.resolve_final_hangup_reason().await;

    assert_eq!(
        session.meta.hangup_reason,
        Some(crate::callrecord::CallRecordHangupReason::Abandoned),
        "queue abandon must not be reclassified by a stale IVR user_hangup end reason"
    );
    assert_eq!(
        session.meta.error_code.map(|info| info.code),
        Some("queue.abandoned")
    );
}

/// A leg failure while the call is being driven by the queue must record an
/// agent-rejection trace that names the agent, the SIP status and the queue —
/// so the operator sees *why* the queue could not connect (e.g. 486 from an
/// off-hours / time-of-day rejection) instead of only a generic abandon.
#[tokio::test]
async fn test_leg_failed_in_queue_records_agent_rejection_trace() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session(dialplan).await;
    session.meta.queue_name = Some("support".to_string());

    // Mirror custom-target resolution: agent AOR user part in session extensions.
    let mut map = HashMap::new();
    map.insert("resolved_agent_id".to_string(), "1001".to_string());
    session.extensions.write().insert(map);

    let agent_leg = LegId::from("queue-agent");
    let leg = Leg::new(agent_leg.clone())
        .with_endpoint("sip:3tmpv1bu@agent.invalid;transport=WS".to_string());
    session.legs.insert(agent_leg.clone(), leg);

    session
        .execute_command(
            CallCommand::LegFailed {
                leg_id: agent_leg,
                reason: "Rejected with 486".to_string(),
            },
            None,
        )
        .await;

    let ev = session
        .meta
        .trace
        .iter()
        .find(|e| {
            e.kind == crate::call_errors::TraceKind::Queue && e.message.contains("Agent 1001")
        })
        .expect("agent rejection should be recorded in the trace");
    assert_eq!(
        ev.message, "Agent 1001 rejected (486)",
        "rejection trace must name the agent and the SIP status"
    );
    let detail = ev
        .detail
        .as_ref()
        .expect("rejection trace should carry detail");
    assert_eq!(detail["agent"].as_str(), Some("1001"));
    assert_eq!(detail["status"].as_str(), Some("486"));
    assert_eq!(detail["queue_name"].as_str(), Some("support"));
}

/// A leg no-answer while queued must be recorded as an agent no-answer trace.
#[tokio::test]
async fn test_leg_no_answer_in_queue_records_agent_trace() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session(dialplan).await;
    session.meta.queue_name = Some("support".to_string());

    let mut map = HashMap::new();
    map.insert("resolved_agent_id".to_string(), "1001".to_string());
    session.extensions.write().insert(map);

    let agent_leg = LegId::from("queue-agent");
    let leg = Leg::new(agent_leg.clone())
        .with_endpoint("sip:3tmpv1bu@agent.invalid;transport=WS".to_string());
    session.legs.insert(agent_leg.clone(), leg);

    session
        .execute_command(
            CallCommand::LegFailed {
                leg_id: agent_leg,
                reason: "Timeout".to_string(),
            },
            None,
        )
        .await;

    let ev = session
        .meta
        .trace
        .iter()
        .find(|e| {
            e.kind == crate::call_errors::TraceKind::Queue && e.message.contains("Agent 1001")
        })
        .expect("agent no-answer should be recorded in the trace");
    assert_eq!(ev.message, "Agent 1001 no answer");
}

/// A caller hangup after the call was already served by an agent must NOT be
/// classified as a queue abandon — even though the agent leg has since
/// terminated (connected_callee cleared) and queue_name is still set. This
/// reproduces the IVR → queue → agent answered → agent hung up → return IVR →
/// caller hung up flow (see call fgkou895n0g5g0751g5v in dev.log).
#[tokio::test]
async fn test_resolve_final_hangup_reason_no_abandon_after_agent_connected() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let mut session = build_session(dialplan).await;

    session.meta.queue_name = Some("to-agent".to_string());
    session.meta.hangup_reason = Some(crate::callrecord::CallRecordHangupReason::ByCaller);
    session.meta.ever_connected_callee = true;

    session.resolve_final_hangup_reason().await;

    assert_ne!(
        session.meta.error_code.map(|info| info.code),
        Some("queue.abandoned"),
        "caller was served by an agent; must not be flagged as queue abandoned"
    );
    assert!(
        !session
            .meta
            .trace
            .iter()
            .any(|e| e.code.as_deref() == Some("queue.abandoned")),
        "served call must not append a queue.abandoned trace event"
    );
    assert_eq!(
        session.meta.hangup_reason,
        Some(crate::callrecord::CallRecordHangupReason::ByCaller),
        "hangup reason must stay ByCaller after a served queue interaction"
    );
}

/// A stale error_code from earlier in the call (e.g. a recovered queue error)
/// must not leak into the call trace as "IVR ended: …" when the IVR ended via
/// a continuation value (cancelled / transferred / chained).
#[tokio::test]
async fn test_resolve_final_hangup_reason_no_stale_ivr_end_trace() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let mut session = build_session(dialplan).await;

    session.meta.error_code = Some(&crate::proxy::proxy_call::error_catalog::QUEUE_ABANDONED);
    let ctx = session
        .app_runtime
        .app_context()
        .expect("test session uses DefaultAppRuntime")
        .clone();
    ctx.set_var("ivr_end_reason", "cancelled");

    session.resolve_final_hangup_reason().await;

    assert!(
        !session
            .meta
            .trace
            .iter()
            .any(|e| e.kind == crate::call_errors::TraceKind::Ivr
                && e.code.as_deref() == Some("queue.abandoned")),
        "IVR ended via continuation (cancelled) must not surface a stale queue.abandoned trace"
    );
}

/// Starting the queue app must record a "Entered queue '<name>'" trace event
/// so the call trace correctly shows every lifecycle transition (IVR →
/// Entered queue → caller abandoned → end) instead of jumping straight from
/// "answered" to "queue.abandoned".
#[tokio::test]
async fn test_start_queue_app_records_queue_entry_trace_and_app_name() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let mut config = ProxyConfig::default();
    config.queues.insert(
        "support".to_string(),
        RouteQueueConfig {
            name: Some("support".to_string()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "skill-group:nonexistent".to_string(),
                    label: Some("no-agents".to_string()),
                }],
                ..Default::default()
            },
            ..RouteQueueConfig::default()
        },
    );
    let mut session = build_session_with_config(dialplan, config).await;

    let runtime = Arc::new(StartOnlyRuntime::new());
    session.app_runtime = runtime.clone();

    session
        .handle_queue_transfer("support", None, Vec::new(), None)
        .await
        .expect("queue app should start");

    let entered = session
        .meta
        .trace
        .iter()
        .find(|e| {
            e.kind == crate::call_errors::TraceKind::Queue && e.message == "Entered queue 'support'"
        })
        .expect("queue entry must be recorded in the trace");
    assert!(
        entered.code.is_none(),
        "queue entry is informational, not an error"
    );
    assert_eq!(
        entered
            .detail
            .as_ref()
            .and_then(|d| d.get("queue_name"))
            .and_then(|v| v.as_str()),
        Some("support"),
        "queue entry detail must carry queue_name"
    );
    assert_eq!(
        session.meta.app_name.as_deref(),
        Some("queue"),
        "terminal phase must be attributed to the queue app, not a stale IVR"
    );
}

/// Regression: a skill-group queue whose pre-resolution finds ZERO agents
/// (every agent busy/wrapup at that instant) must STILL receive the
/// `dial_next_agent` kick.
///
/// `on_enter` re-resolves the group against the live registry
/// (`QueueApp::resolve_agents`), so an agent that flips to Idle in the window
/// between pre-resolution and app start ends up on the sequential dial list.
/// The session used to gate the kick on the *pre-resolution* result
/// (`has_resolved_agents`), so in that window the app had agents but nothing
/// triggered the first INVITE — the caller sat on hold music until abandoning
/// while the agent stayed Idle (missed ring, no SIP INVITE to the agent).
///
/// Trace: call `bd2e9d5d740a453cb3362111a478dc60` (2026-10-16,
/// 10.193.244.54) — agent 489220 went wrapup→idle 0.27s after the empty
/// pre-resolve, `Queue: resolved 1 dynamic agents` followed, yet no dial was
/// ever issued for 215s until the caller hung up.
#[tokio::test]
async fn skill_group_empty_preresolve_still_injects_dial_kick() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let mut config = ProxyConfig::default();
    config.queues.insert(
        "support".to_string(),
        RouteQueueConfig {
            name: Some("support".to_string()),
            strategy: RouteQueueStrategyConfig {
                // No registry in this harness → the skill group resolves to an
                // empty agent list, exactly the "empty pre-resolve" case.
                targets: vec![RouteQueueTargetConfig {
                    uri: "skill-group:runtime-idle".to_string(),
                    label: Some("runtime-idle".to_string()),
                }],
                ..Default::default()
            },
            ..RouteQueueConfig::default()
        },
    );
    let mut session = build_session_with_config(dialplan, config).await;

    let runtime = Arc::new(RecordingInjectRuntime::new());
    session.app_runtime = runtime.clone();

    session
        .handle_queue_transfer("support", None, Vec::new(), None)
        .await
        .expect("queue app should start");

    let names = runtime.injected_names();
    assert!(
        names.iter().any(|n| n == "dial_next_agent"),
        "a skill-group queue with an empty pre-resolve must still be kicked to dial \
         (on_enter may re-resolve an Idle agent); injected events were: {names:?}"
    );
}

#[tokio::test]
async fn queue_hold_music_real_ingress_respects_global_and_explicit_audio() {
    // (queue_hold_music, hold_music) — the wait audio prefers the queue-level
    // key and otherwise falls back to holding music, never the agent ringback
    // (product 2026-11-14: queued vs agent-ringing must be two sounds).
    let cases: [(Option<&str>, Option<&str>); 4] = [
        (None, None),
        (Some("sounds/wait.wav"), None),
        (None, Some("sounds/hold.wav")),
        (Some("sounds/wait.wav"), Some("sounds/hold.wav")),
    ];
    for (queue_global, hold_global) in cases {
        for ingress in ["app", "skill-group", "agent", "named"] {
            let mut config = ProxyConfig::default();
            config.queue_hold_music = queue_global.map(str::to_string);
            config.hold_music = hold_global.map(str::to_string);
            config.queues.insert(
                "explicit".into(),
                RouteQueueConfig {
                    hold: Some(crate::proxy::routing::RouteQueueHoldConfig {
                        audio_file: Some(crate::call::DEFAULT_QUEUE_HOLD_AUDIO.into()),
                        loop_playback: false,
                    }),
                    ..Default::default()
                },
            );
            let mut session = build_session_with_config(
                build_dialplan_with_mode(MediaProxyMode::Auto),
                config,
            )
            .await;
            let ctx = Arc::new(ApplicationContext::new(
                sea_orm::DatabaseConnection::default(),
                CallInfo {
                    session_id: "queue-music-test".into(),
                    caller: "1001".into(),
                    callee: "1002".into(),
                    direction: "inbound".into(),
                    started_at: chrono::Utc::now(),
                    sip_headers: Default::default(),
                    route_name: None,
                },
                Arc::new(crate::config::Config::default()),
                reqwest::Client::new(),
            ));
            let mut runtime = RoutePointRuntime::new(&[]);
            runtime.context = Some(ctx.clone());
            session.app_runtime = Arc::new(runtime);
            if ingress == "app" {
                let result = session
                    .execute_command(
                        CallCommand::StartApp {
                            app_name: "queue".into(),
                            params: Some(serde_json::json!({"queue": "skill-group:support"})),
                            auto_answer: false,
                        },
                        None,
                    )
                    .await;
                assert!(result.success, "queue app must start: {result:?}");
            } else {
                let target = match ingress {
                    "skill-group" => "skill-group:support",
                    "agent" => "agent:1001",
                    _ => "explicit",
                };
                session
                    .handle_queue_transfer(target, None, Vec::new(), None)
                    .await
                    .unwrap();
            }
            let pending = ctx.pending_queue.lock();
            let plan = &pending.as_ref().unwrap().plan;
            if ingress == "named" {
                // An explicit per-queue `[queues.<name>.hold]` always wins,
                // even when its file is the built-in ringback.
                let hold = plan.hold.as_ref().expect("named queue keeps its hold");
                assert_eq!(
                    hold.audio_file.as_deref(),
                    Some(crate::call::DEFAULT_QUEUE_HOLD_AUDIO)
                );
                assert!(!hold.loop_playback);
                continue;
            }
            // queue_hold_music > built-in waiting loop; `hold_music` is a
            // separate knob (real holds) and no longer leaks into the queue.
            let expected = Some(
                queue_global.unwrap_or(crate::call::DEFAULT_QUEUE_WAIT_AUDIO),
            );
            assert_eq!(
                plan.hold.as_ref().and_then(|h| h.audio_file.as_deref()),
                expected,
                "ingress={ingress}"
            );
        }
    }
}

/// `session_hook_ctx().queue_name` feeds cc_* RWI webhook events (`queue_id`
/// field). It must be populated from CallMeta when the queue app starts — not
/// deferred to QueueApp::on_enter's old ApplicationContext mirror.
#[tokio::test]
async fn test_queue_start_populates_meta_for_webhook_hooks() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let mut config = ProxyConfig::default();
    config.queues.insert(
        "support".to_string(),
        RouteQueueConfig {
            name: Some("support".to_string()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "skill-group:sg_support".to_string(),
                    label: Some("support-group".to_string()),
                }],
                ..Default::default()
            },
            ..RouteQueueConfig::default()
        },
    );
    let mut session = build_session_with_config(dialplan, config).await;

    let runtime = Arc::new(StartOnlyRuntime::new());
    session.app_runtime = runtime.clone();

    session
        .handle_queue_transfer("support", None, Vec::new(), None)
        .await
        .expect("queue app should start");

    assert_eq!(
        session.meta.queue_name.as_deref(),
        Some("support"),
        "CallMeta.queue_name must be set before cc_* / abandon hooks fire"
    );
    assert_eq!(
        session.meta.skill_group_id.as_deref(),
        Some("sg_support"),
        "CallMeta.skill_group_id must be set for CSAT/wrapup webhook lookups"
    );
    assert_eq!(
        crate::proxy::proxy_call::call_meta::effective_queue_name(&session.meta).as_deref(),
        Some("support"),
        "effective_queue_name is what session_hook_ctx exposes to webhooks"
    );
}

// ── parse_info_command pure function tests ──

#[test]
fn parse_hold() {
    let parsed = serde_json::json!({"action":"hold","params":{"leg_id":"caller"}});
    let cmd = SipSession::parse_info_command("hold", parsed.get("params"), &parsed);
    assert!(matches!(cmd, Some(CallCommand::Hold { leg_id, .. }) if leg_id.as_str() == "caller"));
}

#[test]
fn parse_hold_with_music() {
    let parsed = serde_json::json!({
        "action":"hold",
        "params":{"leg_id":"caller","music":{"source_type":"file","uri":"music.wav"}}
    });
    let cmd = SipSession::parse_info_command("hold", parsed.get("params"), &parsed);
    assert!(
        matches!(cmd, Some(CallCommand::Hold { leg_id, music: Some(_), .. }) if leg_id.as_str() == "caller")
    );
}

#[test]
fn parse_hold_default_leg() {
    let parsed = serde_json::json!({"action":"hold","params":{}});
    let cmd = SipSession::parse_info_command("hold", parsed.get("params"), &parsed);
    assert!(matches!(cmd, Some(CallCommand::Hold { leg_id, .. }) if leg_id.as_str() == "caller"));
}

#[test]
fn parse_unhold() {
    let parsed = serde_json::json!({"action":"unhold","params":{"leg_id":"callee"}});
    let cmd = SipSession::parse_info_command("unhold", parsed.get("params"), &parsed);
    assert!(matches!(cmd, Some(CallCommand::Unhold { leg_id }) if leg_id.as_str() == "callee"));
}

#[test]
fn parse_media_play() {
    let parsed = serde_json::json!({
        "action":"media.play",
        "params":{"source":{"source_type":"file","uri":"prompt.wav"},"loop":true}
    });
    let cmd = SipSession::parse_info_command("media.play", parsed.get("params"), &parsed);
    assert!(matches!(cmd, Some(CallCommand::Play { .. })));
}

#[test]
fn parse_media_play_side_only_targets_single_leg() {
    // `side_only: true` disables the opposite-leg mirror: the named `leg_id`
    // (default caller) is then the only ear. Default stays mirroring (false).
    let parsed = serde_json::json!({
        "action":"media.play",
        "params":{"source":{"source_type":"file","uri":"prompt.wav"},
                  "leg_id":"caller","side_only":true}
    });
    let cmd = SipSession::parse_info_command("media.play", parsed.get("params"), &parsed);
    let Some(CallCommand::Play { leg_id, options, .. }) = cmd else {
        panic!("media.play must parse: {cmd:?}");
    };
    assert_eq!(leg_id.as_ref().map(|l| l.as_str()), Some("caller"));
    let options = options.expect("play options");
    assert!(options.side_only, "side_only must ride PlayOptions");

    let parsed = serde_json::json!({
        "action":"media.play",
        "params":{"source":{"source_type":"file","uri":"prompt.wav"}}
    });
    let cmd = SipSession::parse_info_command("media.play", parsed.get("params"), &parsed);
    let Some(CallCommand::Play { options, .. }) = cmd else {
        panic!("media.play must parse: {cmd:?}");
    };
    assert!(!options.expect("play options").side_only, "default mirrors");
}

#[test]
fn parse_media_stop() {
    let parsed = serde_json::json!({"action":"media.stop","params":{"leg_id":"caller"}});
    let cmd = SipSession::parse_info_command("media.stop", parsed.get("params"), &parsed);
    assert!(matches!(cmd, Some(CallCommand::StopPlayback { .. })));
}

#[test]
fn parse_record_start() {
    let parsed = serde_json::json!({
        "action":"record.start",
        "params":{"path":"/tmp/rec.wav","beep":true}
    });
    let cmd = SipSession::parse_info_command("record.start", parsed.get("params"), &parsed);
    assert!(matches!(cmd, Some(CallCommand::StartRecording { .. })));
}

#[test]
fn parse_record_stop() {
    let parsed = serde_json::json!({"action":"record.stop","params":{}});
    let cmd = SipSession::parse_info_command("record.stop", parsed.get("params"), &parsed);
    assert!(matches!(cmd, Some(CallCommand::StopRecording)));
}

#[test]
fn parse_consult_initiate() {
    let parsed = serde_json::json!({
        "action":"consult.initiate",
        "params":{"leg_id":"caller"}
    });
    let cmd = SipSession::parse_info_command("consult.initiate", parsed.get("params"), &parsed);
    assert!(matches!(cmd, Some(CallCommand::Hold { .. })));
}

#[test]
fn parse_consult_cancel() {
    let parsed = serde_json::json!({
        "action":"consult.cancel",
        "params":{"leg_id":"caller"}
    });
    let cmd = SipSession::parse_info_command("consult.cancel", parsed.get("params"), &parsed);
    assert!(matches!(cmd, Some(CallCommand::Unhold { .. })));
}

#[test]
fn parse_unknown_returns_none() {
    let parsed = serde_json::json!({"action":"nonexistent","params":{}});
    let cmd = SipSession::parse_info_command("nonexistent", parsed.get("params"), &parsed);
    assert!(cmd.is_none());
}

#[tokio::test]
async fn test_session_drop_releases_all_grouped_concurrent_call_permits() {
    let first = crate::call::concurrent_call_limiter::ConcurrentCallLimiter::new(1);
    let second = crate::call::concurrent_call_limiter::ConcurrentCallLimiter::new(1);
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    dialplan
        .concurrent_call_lease
        .push(first.try_acquire().unwrap());
    dialplan
        .concurrent_call_lease
        .push(second.try_acquire().unwrap());
    let session = build_session(dialplan).await;
    assert!(
        session.context.dialplan.concurrent_call_lease.is_empty(),
        "session construction must take the permits out of the dialplan"
    );
    assert_eq!(session.concurrent_call_lease.len(), 2);
    assert_eq!(first.current(), 1);
    assert_eq!(second.current(), 1);

    drop(session);

    assert_eq!(first.current(), 0);
    assert_eq!(second.current(), 0);
}

// ─── handle_play await_completion regression ────────────────────────────────
//
// Regression for the bug where `handle_play` discarded `await_completion`,
// causing queue transfer/failure prompts (and any awaited prompt) to be cut
// off the instant playback started. We wire a REAL MediaBridge (negotiated
// RTP legs playing a short temp WAV) into a test SipSession and verify the
// await flag actually blocks until the file finishes.

/// Write `num_samples` of 16-bit PCM mono silence at `sample_rate` Hz to a
/// minimal WAV file and return its path.
fn write_silence_wav(
    dir: &std::path::Path,
    name: &str,
    sample_rate: u32,
    num_samples: u32,
) -> std::path::PathBuf {
    use std::io::Write;
    let path = dir.join(name);
    let mut f = std::fs::File::create(&path).expect("create wav");
    let data_size = num_samples * 2u32; // 16-bit mono
    let riff_size = 36 + data_size;
    f.write_all(b"RIFF").unwrap();
    f.write_all(&riff_size.to_le_bytes()).unwrap();
    f.write_all(b"WAVE").unwrap();
    f.write_all(b"fmt ").unwrap();
    f.write_all(&16u32.to_le_bytes()).unwrap(); // subchunk1 size
    f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
    f.write_all(&1u16.to_le_bytes()).unwrap(); // mono
    f.write_all(&sample_rate.to_le_bytes()).unwrap();
    f.write_all(&(sample_rate * 2).to_le_bytes()).unwrap(); // byte rate
    f.write_all(&2u16.to_le_bytes()).unwrap(); // block align
    f.write_all(&16u16.to_le_bytes()).unwrap(); // bits per sample
    f.write_all(b"data").unwrap();
    f.write_all(&data_size.to_le_bytes()).unwrap();
    f.write_all(&vec![0u8; data_size as usize]).unwrap();
    path
}

/// Build a real, single-leg-A negotiated MediaBridge suitable for `play_file`.
async fn playable_bridge(session_id: &str) -> crate::media::media_bridge::MediaBridge {
    playable_bridge_with_peer(session_id, "callee").await
}

async fn playable_bridge_with_peer(
    session_id: &str,
    peer_id: &str,
) -> crate::media::media_bridge::MediaBridge {
    use crate::media::leg::{LegConfig, LegInner};
    use crate::media::media_bridge::MediaBridge;
    let mut mb = MediaBridge::new(session_id);
    let a = LegInner::new("caller", &LegConfig::rtp_pcmu(), None).expect("leg a");
    let b = LegInner::new(peer_id, &LegConfig::rtp_pcmu(), None).expect("leg b");
    mb.replace_leg(crate::media::media_bridge::LegSide::A, a)
        .await;
    mb.replace_leg(crate::media::media_bridge::LegSide::B, b)
        .await;
    let la = mb
        .leg_for_id(&crate::media::leg_id::LegId::from("caller"))
        .unwrap();
    let lb = mb
        .leg_for_id(&crate::media::leg_id::LegId::from(peer_id))
        .unwrap();
    let offer = la.create_offer().await.expect("offer");
    let answer = lb.answer(&offer).await.expect("answer");
    la.apply_remote_sdp(&answer, rustrtc::SdpType::Answer)
        .await
        .expect("apply answer");
    mb
}

#[tokio::test]
async fn handle_play_awaits_completion_when_requested() {
    let dir = tempfile::tempdir().expect("tempdir");
    // 300ms of silence @8kHz.
    let wav = write_silence_wav(dir.path(), "prompt.wav", 8000, 8000 * 300 / 1000);

    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut session = build_session(dialplan).await;
    setup_recording_test_media(&mut session).await;
    assert!(
        session.media.bridge.is_none(),
        "playback must not require a bridge"
    );

    let start = Instant::now();
    session
        .handle_play(
            None,
            crate::call::domain::MediaSource::File {
                path: wav.to_str().unwrap().to_string(),
            },
            Some(crate::call::domain::PlayOptions {
                await_completion: true,
                loop_playback: false,
                ..Default::default()
            }),
        )
        .await
        .expect("play should succeed");
    let elapsed = start.elapsed();

    // With the fix, the call blocks until the ~300ms prompt finishes.
    // Without the fix this was ~0ms (prompt cut off instantly).
    assert!(
        elapsed >= std::time::Duration::from_millis(200),
        "await_completion=true should block until the prompt finishes, took {:?}",
        elapsed
    );
    assert!(
        elapsed < std::time::Duration::from_secs(3),
        "playback should not take that long: {:?}",
        elapsed
    );
}

#[tokio::test]
async fn handle_play_returns_immediately_when_not_awaited() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wav = write_silence_wav(dir.path(), "prompt.wav", 8000, 8000 * 300 / 1000);

    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut session = build_session(dialplan).await;
    setup_recording_test_media(&mut session).await;
    assert!(
        session.media.bridge.is_none(),
        "playback must not require a bridge"
    );

    let start = Instant::now();
    session
        .handle_play(
            None,
            crate::call::domain::MediaSource::File {
                path: wav.to_str().unwrap().to_string(),
            },
            Some(crate::call::domain::PlayOptions {
                await_completion: false,
                loop_playback: false,
                ..Default::default()
            }),
        )
        .await
        .expect("play should succeed");
    let elapsed = start.elapsed();

    // Fire-and-forget: returns right away (the pacing task runs in background).
    assert!(
        elapsed < std::time::Duration::from_millis(150),
        "await_completion=false should return immediately, took {:?}",
        elapsed
    );
}

// ─── handle_play("both") must restore the route after the prompt ends ────────
//
// Regression for the bug where the "both" branch of `handle_play` started
// playback on both legs and returned without wiring the completion watcher,
// so `ResumeMedia` was never sent. `play_file`/`play` unbridge the route
// first, so after the prompt finished the bridge stayed torn down: every
// relayed ingress packet was dropped (rx_idrop == all) and neither side
// heard anything until hangup.

/// Same as [`build_session_on_server`] but also returns the command receiver
/// so tests can observe CallCommands the session loop would consume.
pub async fn build_session_with_cmd_rx(
    dialplan: Dialplan,
) -> (
    SipSession,
    crate::proxy::proxy_call::sip_session::SipSessionHandle,
    tokio::sync::mpsc::Receiver<CallCommand>,
) {
    let (server, _) = create_test_server().await;
    build_session_with_cmd_rx_on(server, dialplan).await
}

/// [`build_session_with_cmd_rx`] on a caller-provided server (e.g. one with
/// session hooks pre-installed).
pub async fn build_session_with_cmd_rx_on(
    server: Arc<crate::proxy::server::SipServerInner>,
    dialplan: Dialplan,
) -> (
    SipSession,
    crate::proxy::proxy_call::sip_session::SipSessionHandle,
    tokio::sync::mpsc::Receiver<CallCommand>,
) {
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "alice",
        None,
        "rustpbx.com",
        None,
    );
    let (tx, _) = create_transaction(request).await;
    let (state_tx, _state_rx) = mpsc::unbounded_channel();
    let server_dialog = server
        .dialog_layer
        .get_or_create_server_invite(&tx, state_tx, None, None)
        .expect("failed to create server dialog");

    let context = CallContext {
        session_id: "test-session".to_string(),
        dialplan: Arc::new(dialplan),
        cookie: TransactionCookie::default(),
        start_time: Instant::now(),
        original_caller: "sip:alice@rustpbx.com".to_string(),
        original_callee: "sip:ivr@rustpbx.com".to_string(),
        max_forwards: 70,
        created_at: chrono::Utc::now().to_rfc3339(),
        metadata: None,
    };

    let use_media_proxy =
        SipSession::check_media_proxy(&context, &context.dialplan.media.proxy_mode);
    let (session, handle, cmd_rx) = SipSession::new(
        server,
        CancellationToken::new(),
        None,
        context,
        server_dialog,
        use_media_proxy,
    );
    (session, handle, cmd_rx)
}

/// Wait for the playback completion watcher to enqueue `ResumeMedia`, run it
/// through the REAL `execute_command` handler, and assert the bridge route is
/// restored. Shared by all play/stop restore regression tests.
async fn assert_resume_media_restores_route(
    session: &mut SipSession,
    cmd_rx: &mut mpsc::Receiver<CallCommand>,
) {
    let cmd = tokio::time::timeout(std::time::Duration::from_secs(5), cmd_rx.recv())
        .await
        .expect("completion watcher should fire after playback")
        .expect("session command channel must stay open");
    assert!(
        matches!(cmd, CallCommand::ResumeMedia),
        "expected ResumeMedia after playback, got {cmd:?}"
    );
    let result = session
        .execute_command(CallCommand::ResumeMedia, None)
        .await;
    assert!(
        result.success,
        "ResumeMedia handler must succeed: {:?}",
        result.message
    );
    assert!(
        session.media.bridge.as_ref().unwrap().is_bridged(),
        "route must be restored once ResumeMedia is executed"
    );
}

/// Build an answered, bridged session (real negotiated MediaBridge) ready for
/// a playback-restore regression test.
async fn bridged_session_for_play_test(
    session_id: &str,
) -> (SipSession, tokio::sync::mpsc::Receiver<CallCommand>) {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let (mut session, _handle, cmd_rx) = build_session_with_cmd_rx(dialplan).await;
    let mut mb = playable_bridge(session_id).await;
    mb.accept(crate::media::media_bridge::LegSide::A).await;
    mb.accept(crate::media::media_bridge::LegSide::B).await;
    assert!(
        mb.is_bridged(),
        "route should be active before playback starts"
    );
    for (id, side) in [("caller", "caller"), ("callee", "callee")] {
        let id = LegId::from(id);
        session.legs.set_media_leg(
            &id,
            mb.leg_for_id(&crate::media::leg_id::LegId::from(side))
                .unwrap(),
        );
        session.update_leg_state(&id, LegState::Connected);
    }
    session.bridge = BridgeConfig::bridge(LegId::from("caller"), LegId::from("callee"));
    session.media.bridge = Some(mb);
    (session, cmd_rx)
}

async fn play_prompt(
    session: &mut SipSession,
    wav: &std::path::Path,
    leg_id: Option<LegId>,
    loop_playback: bool,
) {
    session
        .handle_play(
            leg_id,
            crate::call::domain::MediaSource::File {
                path: wav.to_str().unwrap().to_string(),
            },
            Some(crate::call::domain::PlayOptions {
                await_completion: false,
                loop_playback,
                ..Default::default()
            }),
        )
        .await
        .expect("play should succeed");
    assert!(
        !session.media.bridge.as_ref().unwrap().is_bridged(),
        "route should be inactive while the prompt plays"
    );
}

#[tokio::test]
async fn handle_play_both_restores_route_after_completion() {
    let dir = tempfile::tempdir().expect("tempdir");
    // 300ms of silence @8kHz.
    let wav = write_silence_wav(dir.path(), "prompt-both.wav", 8000, 8000 * 300 / 1000);

    let (mut session, mut cmd_rx) = bridged_session_for_play_test("play-both-restore").await;
    play_prompt(&mut session, &wav, Some(LegId::from("both")), false).await;
    assert_resume_media_restores_route(&mut session, &mut cmd_rx).await;
}

#[tokio::test]
async fn handle_play_caller_side_restores_route_after_completion() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wav = write_silence_wav(dir.path(), "prompt-caller.wav", 8000, 8000 * 300 / 1000);

    let (mut session, mut cmd_rx) = bridged_session_for_play_test("play-caller-restore").await;
    play_prompt(&mut session, &wav, None, false).await;
    assert_resume_media_restores_route(&mut session, &mut cmd_rx).await;
}

#[tokio::test]
async fn handle_play_callee_side_restores_route_after_completion() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wav = write_silence_wav(dir.path(), "prompt-callee.wav", 8000, 8000 * 300 / 1000);

    let (mut session, mut cmd_rx) = bridged_session_for_play_test("play-callee-restore").await;
    play_prompt(&mut session, &wav, Some(LegId::from("callee")), false).await;
    assert_resume_media_restores_route(&mut session, &mut cmd_rx).await;
}

#[tokio::test]
async fn stop_playback_restores_route_after_loop() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wav = write_silence_wav(dir.path(), "prompt-loop.wav", 8000, 8000 * 100 / 1000);

    let (mut session, mut cmd_rx) = bridged_session_for_play_test("play-stop-restore").await;
    play_prompt(&mut session, &wav, Some(LegId::from("both")), true).await;

    // Let the loop play for a moment, then stop it via the real command path.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let result = session
        .execute_command(
            CallCommand::StopPlayback {
                leg_id: Some(LegId::from("both")),
            },
            None,
        )
        .await;
    assert!(
        result.success,
        "StopPlayback must succeed: {:?}",
        result.message
    );

    // The interrupted handles must resolve and the watcher must restore the
    // route — a looping prompt must not leave the call deaf after a stop.
    assert_resume_media_restores_route(&mut session, &mut cmd_rx).await;
}

#[tokio::test]
async fn stop_playback_without_leg_stops_both_legs() {
    // Regression: StopPlayback{leg_id: None} documented "all legs" but only
    // stopped leg A — a both-leg loop left B looping forever with the route
    // torn (no ResumeMedia ever fired because the B handle never resolved).
    let dir = tempfile::tempdir().expect("tempdir");
    let wav = write_silence_wav(dir.path(), "prompt-loop2.wav", 8000, 8000 * 100 / 1000);

    let (mut session, mut cmd_rx) = bridged_session_for_play_test("play-stop-all").await;
    play_prompt(&mut session, &wav, Some(LegId::from("both")), true).await;

    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let result = session
        .execute_command(CallCommand::StopPlayback { leg_id: None }, None)
        .await;
    assert!(
        result.success,
        "StopPlayback(None) must succeed: {:?}",
        result.message
    );

    // BOTH legs stopped → both handles resolve → watcher restores the route.
    assert_resume_media_restores_route(&mut session, &mut cmd_rx).await;
}

/// Regression: the recorder's channel routing must switch with hold state.
///
/// While bridged the caller leg owns both channels (ingress->A, relayed
/// egress->B) and the callee leg captures nothing -- a second live source on
/// the sequential B channel would interleave into garbage. While held, the B
/// channel switches to the callee leg's ingress (the agent mic -- the audio
/// the bridge no longer relays) and the caller egress capture (comfort
/// noise / MOH) is dropped. Unhold restores the default layout.
#[tokio::test]
async fn hold_unhold_flips_recording_capture_routes() {
    use crate::media::media_recorder::{CaptureChannel, RecordingSession};

    let (mut session, mut _cmd_rx) = bridged_session_for_play_test("hold-rec-routes").await;
    session.caller_dialog = None;
    session.media.caller_offer = Some(recording_test_offer());

    // Wire real legs whose taps carry the call's recorder sender -- the same
    // wiring the production leg-creation paths perform -- and install them on
    // both the bridge and session registry so MediaBridge::unbridge() talks to
    // the same live egress pipelines.
    let mut recording = RecordingSession::default();
    let sender = recording.setup_recorder_task().unwrap();
    let a = crate::media::leg::LegInner::new(
        "caller",
        &crate::media::leg::LegConfig::rtp_pcmu(),
        Some(sender.clone()),
    )
    .unwrap();
    let b = crate::media::leg::LegInner::new(
        "callee",
        &crate::media::leg::LegConfig::rtp_pcmu(),
        Some(sender.clone()),
    )
    .unwrap();
    // Production creation sites start the callee tap fully off.
    b.ingress_tap().set_capture_route(None, None);
    let offer = a.create_offer().await.expect("offer");
    let answer = b.answer(&offer).await.expect("answer");
    a.apply_remote_sdp(&answer, rustrtc::SdpType::Answer)
        .await
        .expect("apply answer");
    let mut mb = crate::media::media_bridge::MediaBridge::new("hold-rec-routes");
    mb.replace_leg(crate::media::media_bridge::LegSide::A, a.clone())
        .await;
    mb.replace_leg(crate::media::media_bridge::LegSide::B, b.clone())
        .await;
    mb.accept(crate::media::media_bridge::LegSide::A).await;
    mb.accept(crate::media::media_bridge::LegSide::B).await;
    session.media.bridge = Some(mb);
    session.legs.set_media_leg(&LegId::from("caller"), a);
    session.legs.set_media_leg(&LegId::from("callee"), b);

    let route = |session: &SipSession, leg: &str| {
        session
            .legs
            .media_leg(&LegId::from(leg))
            .unwrap()
            .ingress_tap()
            .capture_route()
    };

    // Bridged default: caller tap owns both channels, callee tap captures
    // nothing.
    assert_eq!(
        route(&session, "caller"),
        (Some(CaptureChannel::Caller), Some(CaptureChannel::Callee)),
        "bridged caller tap must record ingress->A / egress->B"
    );
    assert_eq!(
        route(&session, "callee"),
        (None, None),
        "callee tap must not double-feed the B channel while bridged"
    );

    let result = session
        .execute_command(
            CallCommand::Hold {
                leg_id: LegId::from("caller"),
                music: None,
            },
            None,
        )
        .await;
    assert!(result.success, "Hold must succeed: {:?}", result.message);
    // Q2.A（xlsx 表(2) P13）：保持窗录音只留保持音 —— 被保持方（caller）
    // 掉 own mic、保留其听到的 MOH egress（落在自己的 Caller 声道）；另一
    // 方 live mic 全关。
    assert_eq!(
        route(&session, "caller"),
        (None, Some(CaptureChannel::Caller)),
        "hold must drop the held party's mic and keep their MOH egress"
    );
    assert_eq!(
        route(&session, "callee"),
        (None, None),
        "hold must turn every live mic capture off"
    );

    let result = session
        .execute_command(
            CallCommand::Unhold {
                leg_id: LegId::from("caller"),
            },
            None,
        )
        .await;
    assert!(result.success, "Unhold must succeed: {:?}", result.message);
    assert_eq!(
        route(&session, "caller"),
        (Some(CaptureChannel::Caller), Some(CaptureChannel::Callee)),
        "unhold must restore the caller tap's default layout"
    );
    assert_eq!(
        route(&session, "callee"),
        (None, None),
        "unhold must turn the callee tap capture back off"
    );
}

#[tokio::test]
async fn hold_unhold_commands_tear_and_restore_route() {
    let (mut session, mut _cmd_rx) = bridged_session_for_play_test("hold-unhold-restore").await;
    // No SIP peer in unit tests: the hold/unhold re-INVITE becomes a no-op so
    // the media-side lifecycle is what is under test.
    session.caller_dialog = None;
    session.media.caller_offer = Some(recording_test_offer());

    let result = session
        .execute_command(
            CallCommand::Hold {
                leg_id: LegId::from("caller"),
                music: None,
            },
            None,
        )
        .await;
    assert!(result.success, "Hold must succeed: {:?}", result.message);
    assert!(
        !session.media.bridge.as_ref().unwrap().is_bridged(),
        "hold must tear the media route"
    );

    let result = session
        .execute_command(
            CallCommand::Unhold {
                leg_id: LegId::from("caller"),
            },
            None,
        )
        .await;
    assert!(result.success, "Unhold must succeed: {:?}", result.message);
    assert!(
        session.media.bridge.as_ref().unwrap().is_bridged(),
        "unhold must restore the media route"
    );
}

#[tokio::test]
async fn ivr_exec_app_exit_restores_held_route() {
    let (server, _) = create_test_server_with_session_hooks(
        crate::config::ProxyConfig::default(),
        vec![Arc::new(
            crate::proxy::proxy_call::ivr_exec_hook::IvrExecHook,
        )],
    )
    .await;
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let (mut session, _handle, mut _cmd_rx) = build_session_with_cmd_rx_on(server, dialplan).await;
    let mut mb = playable_bridge("ivr-exec-restore").await;
    mb.accept(crate::media::media_bridge::LegSide::A).await;
    mb.accept(crate::media::media_bridge::LegSide::B).await;
    assert!(mb.is_bridged());
    session.media.bridge = Some(mb);
    session.media.callee_offer = Some(recording_test_offer());
    session
        .legs
        .insert(LegId::from("callee"), Leg::new(LegId::from("callee")));

    for (side, id) in [
        (crate::media::media_bridge::LegSide::A, "caller"),
        (crate::media::media_bridge::LegSide::B, "callee"),
    ] {
        let peer = session.media.bridge.as_ref().unwrap().leg(side).unwrap();
        session.legs.set_media_leg(&LegId::from(id), peer);
        session.update_leg_state(&LegId::from(id), LegState::Connected);
    }

    // ivr.exec entry: the callee leg is held (no SIP dialog → the re-INVITE
    // is a no-op; the media-side hold is what matters).
    let result = session
        .execute_command(
            CallCommand::Hold {
                leg_id: LegId::from("callee"),
                music: None,
            },
            None,
        )
        .await;
    assert!(
        result.success,
        "Hold(callee) must succeed: {:?}",
        result.message
    );
    assert!(
        !session.media.bridge.as_ref().unwrap().is_bridged(),
        "ivr.exec hold must tear the media route"
    );

    // ivr.exec exit: AppExited → IvrExecHook → propagate_unhold(callee) must
    // restore the route. A regression here leaves the agent leg deaf after
    // every ivr.exec flow.
    session
        .extensions
        .write()
        .insert(crate::proxy::proxy_call::ivr_exec_hook::IvrExecState {
            app_execution_id: Some(1),
            request_id: "req-test".to_string(),
            held_leg: Some(LegId::from("callee")),
            initiator_leg: LegId::from("callee"),
            webhook_url: None,
            webhook_allow_private_hosts: false,
            app_name: "ivr".to_string(),
            metadata: serde_json::Value::Null,
        });
    let result = session
        .execute_command(
            CallCommand::AppExited {
                app_execution_id: 1,
            },
            None,
        )
        .await;
    assert!(
        result.success,
        "AppExited must succeed: {:?}",
        result.message
    );
    assert!(
        session.media.bridge.as_ref().unwrap().is_bridged(),
        "AppExited must restore the route held by ivr.exec"
    );
}

#[tokio::test]
async fn ivr_exec_resumable_app_exit_preserves_hold_until_terminal_exit() {
    use crate::proxy::proxy_call::ivr_exec_hook::{
        IvrExecResult, IvrExecRouteHints, IvrExecState,
    };

    let (server, _) = create_test_server_with_session_hooks(
        crate::config::ProxyConfig::default(),
        vec![Arc::new(
            crate::proxy::proxy_call::ivr_exec_hook::IvrExecHook,
        )],
    )
    .await;
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let (mut session, _handle, mut _cmd_rx) = build_session_with_cmd_rx_on(server, dialplan).await;
    let mut mb = playable_bridge("ivr-exec-resume").await;
    mb.accept(crate::media::media_bridge::LegSide::A).await;
    mb.accept(crate::media::media_bridge::LegSide::B).await;
    session.media.bridge = Some(mb);
    session.media.callee_offer = Some(recording_test_offer());
    session
        .legs
        .insert(LegId::from("callee"), Leg::new(LegId::from("callee")));

    for (side, id) in [
        (crate::media::media_bridge::LegSide::A, "caller"),
        (crate::media::media_bridge::LegSide::B, "callee"),
    ] {
        let peer = session.media.bridge.as_ref().unwrap().leg(side).unwrap();
        session.legs.set_media_leg(&LegId::from(id), peer);
        session.update_leg_state(&LegId::from(id), LegState::Connected);
    }

    let result = session
        .execute_command(
            CallCommand::Hold {
                leg_id: LegId::from("callee"),
                music: None,
            },
            None,
        )
        .await;
    assert!(result.success, "Hold must succeed: {:?}", result.message);
    assert!(!session.media.bridge.as_ref().unwrap().is_bridged());

    {
        let mut extensions = session.extensions.write();
        extensions.insert(IvrExecState {
            app_execution_id: Some(1),
            request_id: "request-resume".to_string(),
            held_leg: Some(LegId::from("callee")),
            initiator_leg: LegId::from("callee"),
            webhook_url: None,
            webhook_allow_private_hosts: false,
            app_name: "ivr".to_string(),
            metadata: serde_json::Value::Null,
        });
        extensions.insert(IvrExecResult {
            app_execution_id: Some(1),
            status: "transferred".to_string(),
            reason: "transfer".to_string(),
            routing_target: Some(
                "bridge:wss://bridge.example.invalid/session".to_string(),
            ),
            collected: Default::default(),
            trace: Vec::new(),
            duration_ms: 0,
            completion_time: "2026-09-29T00:00:00Z".to_string(),
        });
        extensions.insert(IvrExecRouteHints::new(
            crate::config::DialplanHints::default(),
        ));
    }
    assert!(crate::proxy::proxy_call::ivr_exec_hook::suspend_ivr_exec(
        &session.extensions,
    ));

    let result = session
        .execute_command(
            CallCommand::AppExited {
                app_execution_id: 1,
            },
            None,
        )
        .await;
    assert!(result.success, "AppExited must succeed: {:?}", result.message);
    assert!(
        !session.media.bridge.as_ref().unwrap().is_bridged(),
        "resumable app exit must keep the agent held"
    );
    {
        let extensions = session.extensions.read();
        assert_eq!(
            extensions
                .get::<IvrExecState>()
                .expect("ivr.exec state must survive the hand-off")
                .app_execution_id,
            None,
            "return app must be able to bind its execution id"
        );
        assert!(
            extensions.get::<IvrExecRouteHints>().is_some(),
            "route resources remain owned by the logical ivr.exec flow"
        );
    }
    assert!(
        crate::proxy::proxy_call::ivr_exec_hook::combined_ivr_exec_result(
            &session.extensions,
            Some(1),
        )
        .is_some(),
        "intermediate result must remain available for final aggregation"
    );

    let mut runtime = RoutePointRuntime::new(&[]);
    runtime.invocation = Some(AppInvocationContext {
        app_execution_id: 2,
        callee: "return-ivr".to_string(),
        sip_headers: HashMap::new(),
        variables: HashMap::new(),
    });
    session.app_runtime = Arc::new(runtime);
    session.meta.ivr_flow_suspended = true;
    session.meta.transfer_return_app = Some(ReturnAppSpec {
        app_name: "ivr".to_string(),
        params: serde_json::json!({"file": "return-ivr"}),
    });
    let result = session
        .execute_command(CallCommand::StartReturnApp, None)
        .await;
    assert!(result.success, "return app must start");
    assert_eq!(
        session
            .extensions
            .read()
            .get::<IvrExecState>()
            .expect("return app must reuse the ivr.exec state")
            .app_execution_id,
        Some(2)
    );
    crate::call::app::ivr::exec::write_ivr_exec_result(
        &session.extensions,
        2,
        crate::call::app::ivr::exec::build_ivr_exec_result(
            "completed",
            "normal",
            None,
            Default::default(),
            0,
        ),
    );

    let result = session
        .execute_command(
            CallCommand::AppExited {
                app_execution_id: 2,
            },
            None,
        )
        .await;
    assert!(result.success, "AppExited must succeed: {:?}", result.message);
    assert!(
        session.media.bridge.as_ref().unwrap().is_bridged(),
        "terminal app exit must restore the agent route"
    );
    let extensions = session.extensions.read();
    assert!(extensions.get::<IvrExecState>().is_none());
    assert!(extensions.get::<IvrExecResult>().is_none());
    assert!(extensions.get::<IvrExecRouteHints>().is_none());
}

#[tokio::test]
async fn suspended_ivr_exec_hangup_emits_failed_completion_and_cleans_up() {
    use crate::call::domain::HangupCommand;
    use crate::proxy::proxy_call::ivr_exec_hook::{
        IvrExecResult, IvrExecRouteHints, IvrExecState,
    };

    let (server, _) = create_test_server_with_session_hooks(
        crate::config::ProxyConfig::default(),
        vec![Arc::new(
            crate::proxy::proxy_call::ivr_exec_hook::IvrExecHook,
        )],
    )
    .await;
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let (mut session, _handle, _cmd_rx) = build_session_with_cmd_rx_on(server, dialplan).await;
    session.meta.ivr_flow_suspended = true;
    {
        let mut extensions = session.extensions.write();
        extensions.insert(IvrExecState {
            app_execution_id: None,
            request_id: "request-hangup".to_string(),
            held_leg: None,
            initiator_leg: LegId::from("callee"),
            webhook_url: None,
            webhook_allow_private_hosts: false,
            app_name: "ivr".to_string(),
            metadata: serde_json::Value::Null,
        });
        extensions.insert(IvrExecResult {
            app_execution_id: Some(1),
            status: "transferred".to_string(),
            reason: "transfer_to_queue".to_string(),
            routing_target: Some("queue:support".to_string()),
            collected: [("dtmf_input".to_string(), "7".to_string())]
                .into_iter()
                .collect(),
            trace: Vec::new(),
            duration_ms: 0,
            completion_time: "2026-09-29T00:00:00Z".to_string(),
        });
        extensions.insert(IvrExecRouteHints::new(
            crate::config::DialplanHints::default(),
        ));
    }

    let result = session
        .execute_command(CallCommand::Hangup(HangupCommand::all(None, None)), None)
        .await;

    assert!(result.success, "session hangup must complete");
    let extensions = session.extensions.read();
    assert!(extensions.get::<IvrExecState>().is_none());
    assert!(extensions.get::<IvrExecResult>().is_none());
    assert!(extensions.get::<IvrExecRouteHints>().is_none());
}

/// End-to-end acceptance for the suspended-flow execution identity: a flow
/// dies while suspended (caller hangup) and the compensating `session_end`
/// trace must key to the SUSPENDED execution's generation, read by the
/// session wrapper from the executor's stash — never a successor's identity,
/// never derived from `extra`. Unknown identity must omit the field entirely.
#[tokio::test]
async fn suspended_flow_hangup_compensating_trace_carries_suspended_execution_id() {
    use crate::call::app::ivr::executor::IVR_SUSPENDED_EXECUTION_ID_KEY;
    use crate::call::domain::HangupCommand;
    use crate::rwi::gateway::RwiGateway;

    let gateway = RwiGateway::new();
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        ProxyConfig::default(),
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let (mut session, _handle, _cmd_rx) = build_session_with_cmd_rx_on(server, dialplan).await;

    // The executor froze the suspended execution's identity at hand-off.
    session
        .app_runtime
        .app_context()
        .expect("session must expose an app context")
        .session_vars
        .insert(IVR_SUSPENDED_EXECUTION_ID_KEY.to_string(), "1".to_string());
    session.meta.ivr_flow_suspended = true;

    let result = session
        .execute_command(CallCommand::Hangup(HangupCommand::all(None, None)), None)
        .await;
    assert!(result.success, "session hangup must complete");

    // The compensating session_end is the only ivr_step_trace this session
    // can produce (no app ever ran) — drain defensively anyway.
    let mut compensating = None;
    while let Ok(ev) = events.try_recv() {
        if ev.event.event_type == "ivr_step_trace" {
            compensating = Some(ev);
            break;
        }
    }
    let ev = compensating.expect("compensating session_end must fan out to the RWI gateway");
    assert_eq!(ev.event.payload["trigger"]["type"], "session_end");
    assert_eq!(ev.event.payload["end"], true);
    assert_eq!(
        ev.event.payload["app_execution_id"], 1,
        "compensating session_end must key to the SUSPENDED execution's identity"
    );
}

// ─── queue agent connect activates the caller↔agent media bridge ─────────────
//
// Regression: when a queue agent answers (dynamic leg), the MediaBridge B leg
// is created with only a local offer (create_callee_track) and the agent's
// answer SDP was never applied to it, and neither leg was accepted / bridged.
// So the caller and agent both showed "connected" but no audio flowed in
// either direction (the recording captured only hold music / silence).
// The `LegConnected` handler must apply the answer SDP, accept both legs and
// activate the bridge.

#[tokio::test]
async fn queue_agent_connect_activates_media_bridge() {
    use crate::media::leg::{LegConfig, LegInner};

    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let (mut server, _) = create_test_server().await;
    let (hook, _, _, connected) = RingingRecordingHook::new();
    Arc::get_mut(&mut server).unwrap().session_hooks = Arc::new(vec![Arc::new(hook)]);
    let mut session = build_session_on_server(server, dialplan).await;

    // Caller side: a valid PCMU offer as the inbound INVITE body.
    let caller_offer = crate::proxy::tests::test_helpers::pcmu_sdp("127.0.0.1", 10001);
    let caller_peer = LegInner::new("caller", &LegConfig::rtp_pcmu(), None).unwrap();
    caller_peer.answer(&caller_offer).await.unwrap();
    session.media.caller_offer = Some(caller_offer);
    session
        .legs
        .set_media_leg(&LegId::from("caller"), caller_peer.clone());
    assert!(
        session.media.bridge.is_none(),
        "caller media is independent of bridge selection"
    );

    // A queue dial creates an independent peer with the queue leg's identity.
    let agent_leg = LegId::from("queue-agent-1");
    let peer = LegInner::new(agent_leg.as_str(), &LegConfig::rtp_pcmu(), None).unwrap();
    let agent_offer = peer.create_offer().await.unwrap();

    // Simulate the agent answering: build a scratch RTP/PCMU leg to answer the
    // offer, yielding the agent's answer SDP.
    let agent_scratch = LegInner::new("agent-scratch", &LegConfig::rtp_pcmu(), None).unwrap();
    let agent_answer = agent_scratch
        .answer(&agent_offer)
        .await
        .expect("agent answer");
    assert!(
        agent_answer.contains("m=audio"),
        "agent answer must carry audio m-line"
    );

    // Register the dynamic queue-agent leg, then feed LegConnected.
    session.legs.insert(
        agent_leg.clone(),
        Leg::new(agent_leg.clone()).with_endpoint("sip:1002@127.0.0.1"),
    );
    session.legs.set_media_leg(&agent_leg, peer);
    session.update_leg_state(&LegId::from("caller"), LegState::Connected);
    session
        .execute_command(
            CallCommand::LegConnected {
                leg_id: agent_leg,
                answer_sdp: Some(agent_answer),
                dialog_id: None,
            },
            None,
        )
        .await;

    assert_eq!(
        connected.load(Ordering::SeqCst),
        1,
        "agent answer must fire connected hook"
    );

    // The media bridge must now be active (both legs accepted + relay armed).
    let mb = session.media.bridge.as_ref().expect("media bridge present");
    assert!(
        mb.is_bridged(),
        "queue agent connect must activate the caller<->agent media bridge"
    );

    if let Some(mb) = session.media.bridge.as_mut() {
        mb.close();
    }
}

// ─── production repro (2026-09-17, node 10.193.244.54): G729 trunk caller ────
//
// Sequence from the field capture: a trunk caller (G729, Mediant) is answered
// by the queue app through the real Answer command path, the queue then dials
// a dynamic agent leg; when the agent answers the session logged "Leg connected
// async notification" and applied the answer SDP, but never established the
// media bridge (no "transcoding activated" / "MBRIDGE fast-path relay" logs,
// zero RTP toward the agent side). Both parties heard silence until hangup.
//
// This test drives the same sequence and asserts the bridge comes up.

#[tokio::test]
async fn queue_agent_leg_after_app_answer_bridges_trunk_caller() {
    use crate::media::leg::{LegConfig, LegInner};

    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session(dialplan).await;

    // Caller: Mediant-style G729 offer as the inbound INVITE body.
    let caller_offer = crate::proxy::tests::test_helpers::build_sdp(
        "127.0.0.1",
        10001,
        &[(18, "G729/8000"), (96, "telephone-event/8000")],
    );
    session.media.caller_offer = Some(caller_offer.clone());

    // Caller media leg exactly as ensure_caller_leg builds it (apply the
    // caller's offer on an RTP leg with the negotiated codecs). The test
    // harness dialog cannot emit a real 200 OK, so the accept/Connected part
    // of the Answer command is applied directly.
    {
        let codecs = crate::media::negotiate::MediaNegotiator::build_codec_list_from_offer(
            &caller_offer,
            &[],
        );
        let cfg = crate::media::leg::LegConfig {
            call_id: None,
            codecs,
            ..crate::media::leg::LegConfig::rtp_pcmu()
        };
        let caller_peer = crate::media::leg::LegInner::new("caller", &cfg, None).unwrap();
        caller_peer
            .answer(&caller_offer)
            .await
            .expect("caller leg must negotiate the G729 offer");
        session
            .legs
            .set_media_leg(&LegId::from("caller"), caller_peer.clone());
        caller_peer.accept();
        session.update_leg_state(&LegId::from("caller"), LegState::Connected);
    }
    assert!(
        session.legs.media_leg(&LegId::from("caller")).is_some(),
        "caller media leg must exist after app answer"
    );
    assert_eq!(
        session.legs.get(&LegId::from("caller")).map(|l| l.state),
        Some(LegState::Connected),
        "caller leg must be Connected after the app answer"
    );
    assert!(
        session
            .legs
            .media_leg(&LegId::from("caller"))
            .is_some_and(|leg| leg.negotiated().is_some()),
        "caller leg must be negotiated before the agent leg connects"
    );

    // Queue dials the dynamic agent leg: the leg and its own media peer are
    // registered up-front (as handle_add_leg / initiate_sip_leg do), and the
    // INVITE offer goes out before the answer arrives.
    let agent_leg = LegId::from("queue-agent-1");
    let peer = LegInner::new(agent_leg.as_str(), &LegConfig::rtp_pcmu(), None).unwrap();
    let agent_offer = peer.create_offer().await.unwrap();
    let scratch = LegInner::new("agent-scratch", &LegConfig::rtp_pcmu(), None).unwrap();
    let agent_answer = scratch.answer(&agent_offer).await.expect("agent answer");
    session.legs.insert(
        agent_leg.clone(),
        Leg::new(agent_leg.clone()).with_endpoint("sip:1002@127.0.0.1"),
    );
    session.legs.set_media_leg(&agent_leg, peer);

    session
        .execute_command(
            CallCommand::LegConnected {
                leg_id: agent_leg,
                answer_sdp: Some(agent_answer),
                dialog_id: None,
            },
            None,
        )
        .await;

    // The media bridge must be established (G729 caller ↔ PCMU agent →
    // transcode route, not just a logical pair).
    let mb = session
        .media
        .bridge
        .as_ref()
        .expect("media bridge must be established after agent connect");
    assert!(
        mb.is_bridged(),
        "caller<->agent media bridge must be active after agent connect"
    );

    if let Some(mb) = session.media.bridge.as_mut() {
        mb.close();
    }
}

// ─── production repro (2026-09-17, node 10.193.244.54), part 2: TTS bridge ───
//
// The failing call ran an IVR with TTS voip bridges before the queue transfer.
// The voip bridge stored its handle in `conference_bridge` with a fake
// `conf_id = Some("bridge-{session}")` and nothing cleared it on disconnect.
// `update_media_path()` starts with `if conference_bridge.conf_id.is_some()
// { return; }`, so after any TTS bridge flow every later media-route update
// was silently skipped: the queue agent leg connected but was never bridged
// (zero RTP toward the agent, hold music kept playing on the caller leg until
// its file ended). The fix keeps the voip handle on a dedicated field and
// reports the disconnect via `VoipBridgeClosed`.

#[tokio::test]
async fn voip_bridge_must_not_block_queue_agent_media_bridge() {
    use crate::media::leg::{LegConfig, LegInner};

    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session(dialplan).await;

    // Caller answered by the IVR app (same setup as the previous test).
    let caller_offer = crate::proxy::tests::test_helpers::pcmu_sdp("127.0.0.1", 10001);
    session.media.caller_offer = Some(caller_offer.clone());
    {
        let codecs = crate::media::negotiate::MediaNegotiator::build_codec_list_from_offer(
            &caller_offer,
            &[],
        );
        let cfg = crate::media::leg::LegConfig {
            call_id: None,
            codecs,
            ..crate::media::leg::LegConfig::rtp_pcmu()
        };
        let caller_peer = crate::media::leg::LegInner::new("caller", &cfg, None).unwrap();
        caller_peer.answer(&caller_offer).await.unwrap();
        session
            .legs
            .set_media_leg(&LegId::from("caller"), caller_peer.clone());
        caller_peer.accept();
        session.update_leg_state(&LegId::from("caller"), LegState::Connected);
    }

    // An IVR TTS voip bridge goes up — the session must NOT poison the
    // conference guard (the regression: conf_id stayed Some forever).
    session.external_bridge =
        Some(crate::proxy::proxy_call::media_state::ExternalBridgeHandle {
            cancel: tokio_util::sync::CancellationToken::new(),
            kind: crate::proxy::proxy_call::media_state::ExternalBridgeKind::Voip,
            hangup_on_disconnect: false,
        });
    assert!(
        session.conference_bridge.conf_id.is_none(),
        "voip bridge must not set conference_bridge.conf_id"
    );

    // The voip bridge disconnects (TTS prompt finished / WS closed).
    session
        .execute_command(CallCommand::VoipBridgeClosed, None)
        .await;
    assert!(session.external_bridge.is_none(), "handle must be dropped");

    // Queue dials the dynamic agent leg and it answers.
    let agent_leg = LegId::from("queue-agent-1");
    let peer = LegInner::new(agent_leg.as_str(), &LegConfig::rtp_pcmu(), None).unwrap();
    let agent_offer = peer.create_offer().await.unwrap();
    let scratch = LegInner::new("agent-scratch", &LegConfig::rtp_pcmu(), None).unwrap();
    let agent_answer = scratch.answer(&agent_offer).await.expect("agent answer");
    session.legs.insert(
        agent_leg.clone(),
        Leg::new(agent_leg.clone()).with_endpoint("sip:1002@127.0.0.1"),
    );
    session.legs.set_media_leg(&agent_leg, peer);
    session
        .execute_command(
            CallCommand::LegConnected {
                leg_id: agent_leg,
                answer_sdp: Some(agent_answer),
                dialog_id: None,
            },
            None,
        )
        .await;

    let mb = session
        .media
        .bridge
        .as_ref()
        .expect("media bridge must be established after agent connect");
    assert!(
        mb.is_bridged(),
        "a closed TTS bridge must not block the caller<->agent media bridge"
    );

    if let Some(mb) = session.media.bridge.as_mut() {
        mb.close();
    }
}

// ─── supervisor takeover flag must not permanently block caller release ──────
//
// Production-risk audit 2026-09-18: `supervisor_takeover_active` is set when a
// supervisor takeover kicks the agent leg (supervisor.rs) and is NEVER cleared
// anywhere. `handle_start_return_app` early-returns on it, so once a takeover
// happened, every later B-leg disconnect on this session silently skips the
// CSAT / return-app / hangup cascade — the caller is stranded on a dead call
// (the takeover conference can die with the customer still in it, and nothing
// releases them). Leaving the mixer must expire the flag so the normal
// cascade works again.

#[tokio::test]
async fn supervisor_takeover_flag_must_not_permanently_block_caller_release() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session(dialplan).await;

    // A supervisor takeover happened: the flag is set and the customer was
    // parked in the takeover conference (exactly what supervisor.rs does).
    session.meta.supervisor_takeover_active = true;
    session.conference_bridge.conf_id = Some(format!("supervisor-{}-takeover", session.id.0));

    // The customer leaves the mixer (explicit leave / kicked after the
    // takeover conference went away).
    session.execute_command(CallCommand::LeaveMixer, None).await;

    assert!(
        !session.meta.supervisor_takeover_active,
        "leaving the mixer must expire the takeover flag; a sticky flag permanently disables the disconnect cascade"
    );

    // And the normal cascade must work again afterwards: a connected agent
    // leg hanging up releases the caller.
    let agent_leg = LegId::from("queue-agent");
    let mut leg = Leg::new(agent_leg.clone());
    leg.state = LegState::Connected;
    session.legs.insert(agent_leg.clone(), leg);
    let caller_dialog_id = session
        .caller_dialog
        .as_ref()
        .map(|d| d.id())
        .expect("caller dialog present");
    session
        .execute_command(
            CallCommand::LegFailed {
                leg_id: agent_leg,
                reason: "Remote hung up".to_string(),
            },
            None,
        )
        .await;
    assert!(
        session.pending_hangup.contains(&caller_dialog_id),
        "after the takeover flag expired, a connected agent leg hanging up must release the caller"
    );
}

// ─── voip bridge connect without timeout_ms must be bounded ──────────────────
//
// Production-risk audit 2026-09-18: `connect_bridge` only applies a connect
// timeout when the bridge URI carried `timeout_ms`. Without it, the TCP +
// WebSocket handshake wait is unbounded — and it runs inside
// `execute_command`, so a silent endpoint freezes the ENTIRE session command
// loop: Hangup/BYE commands queue behind it and the call cannot be hung up.
// A default connect timeout must apply.

#[tokio::test]
async fn voip_bridge_connect_without_timeout_ms_must_be_bounded() {
    use std::collections::HashMap;

    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut session = build_session(dialplan).await;

    // The bridged leg needs a media endpoint (connect_bridge looks it up).
    let caller_offer = crate::proxy::tests::test_helpers::pcmu_sdp("127.0.0.1", 10002);
    session.media.caller_offer = Some(caller_offer.clone());
    let codecs = crate::media::negotiate::MediaNegotiator::build_codec_list_from_offer(
        &caller_offer,
        &[],
    );
    let cfg = crate::media::leg::LegConfig {
        call_id: None,
        codecs,
        ..crate::media::leg::LegConfig::rtp_pcmu()
    };
    let caller_peer = crate::media::leg::LegInner::new("caller", &cfg, None).unwrap();
    caller_peer.answer(&caller_offer).await.unwrap();
    session
        .legs
        .set_media_leg(&LegId::from("caller"), caller_peer);

    // A TCP endpoint that accepts but NEVER speaks: the WebSocket handshake
    // would wait forever without a connect timeout. The accept thread blocks
    // on a read and exits as soon as the peer gives up (EOF on close).
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    let accept_task = tokio::task::spawn_blocking(move || {
        if let Ok((mut sock, _)) = listener.accept() {
            use std::io::Read;
            let mut buf = [0u8; 512];
            // Swallow bytes and stay silent until the peer gives up and
            // closes (EOF) — a single read would drop the socket and the
            // client would error out immediately instead of exercising the
            // connect timeout.
            while matches!(sock.read(&mut buf), Ok(n) if n > 0) {}
        }
    });

    // No `timeout_ms` — the default bound must kick in.
    let connect = session.connect_bridge(
        LegId::from("caller"),
        format!("ws://127.0.0.1:{port}/tts/bridge"),
        HashMap::new(),
        16000,
        "pcm".to_string(),
        None,
        None,
        None,
    );
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(std::time::Duration::from_secs(15), connect).await;
    accept_task.abort();

    let result = result.expect(
        "connect_bridge must return in bounded time without timeout_ms; an unbounded wait freezes the session command loop (cannot hang up)",
    );
    assert!(result.is_err(), "the connect itself must fail (endpoint never speaks)");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(15),
        "the default connect timeout must be well under the outer bound"
    );

    // The session must still be responsive afterwards.
    let ping = session
        .execute_command(
            CallCommand::LegFailed {
                leg_id: LegId::from("queue-agent"),
                reason: "Timeout".to_string(),
            },
            None,
        )
        .await;
    let _ = ping;
}

#[tokio::test]
async fn voip_bridge_preserves_duration_of_mixed_g729_speech_and_sid() {
    use crate::media::leg::{LegConfig, LegInner};
    use crate::media::negotiate::MediaNegotiator;
    use audio_codec::CodecType;
    use futures::StreamExt;
    use rustrtc::rtp::{RtpHeader, RtpPacket};
    use std::time::Duration;
    use tokio::net::{TcpListener, UdpSocket};
    use tokio_tungstenite::tungstenite::Message;

    const PCM_20MS_BYTES: usize = 640;
    let rtp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let offer = crate::proxy::tests::test_helpers::build_sdp(
        "127.0.0.1",
        rtp.local_addr().unwrap().port(),
        &[(18, "G729/8000")],
    );
    let config = LegConfig {
        codecs: MediaNegotiator::build_codec_list_from_offer(&offer, &[]),
        bind_ips: vec![std::net::Ipv4Addr::LOCALHOST.into()],
        enable_latching: false,
        ..LegConfig::rtp_pcmu()
    };
    let peer = LegInner::new("caller", &config, None).unwrap();
    peer.answer(&offer).await.unwrap();
    rtp.connect(peer.advertised_addr().unwrap()).await.unwrap();

    let mut session = build_session(build_dialplan_with_mode(MediaProxyMode::Auto)).await;
    let caller = LegId::from("caller");
    session.media.caller_offer = Some(offer);
    peer.accept();
    session.legs.set_media_leg(&caller, peer);
    session.update_leg_state(&caller, LegState::Connected);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let accept = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(socket).await.unwrap()
    });
    session
        .connect_bridge(
            caller,
            endpoint,
            HashMap::new(),
            16_000,
            "pcm".into(),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let mut ws = accept.await.unwrap();

    let pcm: Vec<i16> = (0..160)
        .map(|i| ((i as f32 * 440.0 * std::f32::consts::TAU / 8000.0).sin() * 12_000.0) as i16)
        .collect();
    let speech = audio_codec::create_encoder(CodecType::G729).encode(&pcm);
    assert_eq!(speech.len(), 20);
    let send_rtp = async |seq, data: &[u8]| {
        let header = RtpHeader::new(18, seq, u32::from(seq) * 80, 1234);
        let packet = RtpPacket::new(header, data.to_vec());
        rtp.send(&packet.marshal().unwrap()).await.unwrap();
    };

    // Wait for live audio after the reverse loop drains the startup backlog.
    // Short speech packets identify any warm-up audio still in flight.
    let mut seq = 1;
    let mut interval = tokio::time::interval(Duration::from_millis(10));
    let first = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                frame = ws.next() => break frame.unwrap().unwrap(),
                _ = interval.tick() => {
                    send_rtp(seq, &speech[..10]).await;
                    seq += 1;
                }
            }
        }
    })
    .await
    .expect("bridge did not forward live G.729 RTP");
    assert!(matches!(first, Message::Binary(pcm) if pcm.len() == PCM_20MS_BYTES / 2));

    let mut mixed = speech;
    mixed.extend_from_slice(&[0x12, 0x34]);
    send_rtp(seq, &mixed).await;
    let mixed_pcm = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let Message::Binary(pcm) = ws.next().await.unwrap().unwrap() else {
                panic!("expected binary PCM");
            };
            if pcm.len() != PCM_20MS_BYTES / 2 {
                break pcm;
            }
        }
    })
    .await
    .expect("bridge did not forward the mixed G.729 packet");
    assert_eq!(mixed_pcm.len(), PCM_20MS_BYTES * 3 / 2);
    let (speech, sid_silence) = mixed_pcm.split_at(PCM_20MS_BYTES);
    assert!(speech.iter().any(|&byte| byte != 0));
    assert!(sid_silence.iter().all(|&byte| byte == 0));

    let next = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .expect("bridge did not send silence after the SID");
    assert!(matches!(
        next,
        Some(Ok(Message::Binary(pcm)))
            if pcm.len() == PCM_20MS_BYTES && pcm.iter().all(|&byte| byte == 0)
    ));
    session.cancel_token.cancel();
}

// ─── transfer_in_progress must clear when the transferred leg fails ──────────
//
// Production-risk audit 2026-09-18: `meta.transfer_in_progress` suppresses the
// RTP-inactivity watchdog (`sync_rtp_timeout_pause`). It is cleared on
// transfer error / new leg answer / bridge established — but NOT when a
// ringing transfer leg fails outright, leaving the watchdog suppressed for
// the rest of the call.

#[tokio::test]
async fn transfer_in_progress_cleared_when_transfer_leg_fails() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session(dialplan).await;

    // A blind transfer dials a new leg: the flag is set while it rings.
    session.meta.transfer_in_progress = true;
    let agent_leg = LegId::from("consult");
    let mut leg = Leg::new(agent_leg.clone());
    leg.state = LegState::Ringing;
    session.legs.insert(agent_leg.clone(), leg);

    session
        .execute_command(
            CallCommand::LegFailed {
                leg_id: agent_leg,
                reason: "Remote hung up".to_string(),
            },
            None,
        )
        .await;

    assert!(
        !session.meta.transfer_in_progress,
        "a failed transfer leg must lift the RTP-watchdog suppression"
    );
}

// ─── proxy queue fallback routing (no agents) ───────────────────────────────
//
// Covers the path the original bug report exercised: IVR → queue transfer →
// skill-group with no registered agents → fallback. Verifies the configured
// fallback action is taken. (MockMediaPeer has no media, so play_audio_file
// errors out harmlessly inside the fallback — we assert on control flow.)

/// Build a queue config whose skill-group target resolves to zero agents,
/// plus a given fallback configuration.
fn make_queue_config_with_fallback(
    queue_name: &str,
    fallback: RouteQueueFallbackConfig,
) -> ProxyConfig {
    let mut config = ProxyConfig::default();
    config.queues.insert(
        queue_name.to_string(),
        RouteQueueConfig {
            name: Some(queue_name.to_string()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "skill-group:nonexistent".to_string(),
                    label: Some("no-agents".to_string()),
                }],
                ..Default::default()
            },
            fallback: Some(fallback),
            ..Default::default()
        },
    );
    config
}

#[tokio::test]
async fn queue_no_agents_play_then_hangup_starts_queue_app() {
    // Queue with no reachable agents and default fallback → queue app starts
    // (the app handles the fallback asynchronously).
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut config = ProxyConfig::default();
    config.queues.insert(
        "db-1".to_string(),
        RouteQueueConfig {
            name: Some("to-agent".to_string()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "skill-group:nonexistent".to_string(),
                    label: Some("no-agents".to_string()),
                }],
                ..Default::default()
            },
            ..RouteQueueConfig::default()
        },
    );
    let mut session = build_session_with_config(dialplan, config).await;

    let runtime = Arc::new(StartOnlyRuntime::new());
    session.app_runtime = runtime.clone();

    session
        .handle_queue_transfer("support", None, Vec::new(), None)
        .await
        .expect("queue app should start");
    assert_eq!(runtime.start_calls.load(Ordering::SeqCst), 1);
}

// ─── IVR → queue transfer when the queue does not exist ─────────────────────
//
// Regression for the dead-air bug: when an IVR's Queue action points at a
// queue whose config cannot be resolved (e.g. a DB-backed id that isn't
// loaded), `handle_queue_transfer` used to return a bare error that the
// session loop only logged as a WARN. The caller heard nothing and the call
// was never torn down. The fix records a `queue.not_found` trace event and
// applies a graceful fallback: start the `return_to_ivr` IVR if set, else
// start the queue app with a service-unavailable announcement + hangup plan.

#[tokio::test]
async fn queue_not_found_with_return_to_ivr_starts_ivr_app() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    // No queues configured → "asdf-queue" cannot be resolved.
    let mut session = build_session(dialplan).await;

    let runtime = Arc::new(NameCapturingRuntime::new());
    session.app_runtime = runtime.clone();

    session
        .handle_queue_transfer(
            "asdf-queue",
            Some(crate::proxy::proxy_call::sip_session::ReturnTargetSpec {
                app_name: "ivr".to_string(),
                target: Some("asdf".to_string()),
                params: HashMap::new(),
            }),
            Vec::new(),
            None,
        )
        .await
        .expect("missing-queue fallback with return_app should start the IVR app");

    // The IVR app (not the queue app) must be started.
    assert_eq!(
        runtime.started_apps(),
        vec!["ivr".to_string()],
        "return_to_ivr should restart the IVR, not the queue app"
    );

    // A queue.not_found trace event must be recorded.
    let has_trace = session.meta.trace.iter().any(|ev| {
        ev.kind == crate::call_errors::TraceKind::Queue
            && ev.code.as_deref() == Some("queue.not_found")
    });
    assert!(
        has_trace,
        "expected a queue.not_found trace event; trace = {:?}",
        session.meta.trace
    );
}

#[tokio::test]
async fn queue_not_found_without_return_to_ivr_starts_queue_app() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    // No queues configured → "missing-queue" cannot be resolved.
    let mut session = build_session(dialplan).await;

    let runtime = Arc::new(NameCapturingRuntime::new());
    session.app_runtime = runtime.clone();

    session
        .handle_queue_transfer("missing-queue", None, Vec::new(), None)
        .await
        .expect("missing-queue fallback should start the queue app (announcement + hangup)");

    // Without return_to_ivr, the synthesized fallback plan starts the queue app
    // (which plays the service-unavailable announcement then hangs up).
    assert_eq!(
        runtime.started_apps(),
        vec!["queue".to_string()],
        "no return_to_ivr should start the queue app fallback, not IVR"
    );

    // A queue.not_found trace event must be recorded.
    let has_trace = session.meta.trace.iter().any(|ev| {
        ev.kind == crate::call_errors::TraceKind::Queue
            && ev.code.as_deref() == Some("queue.not_found")
    });
    assert!(
        has_trace,
        "expected a queue.not_found trace event; trace = {:?}",
        session.meta.trace
    );
}

// ─── voicemail: finalize recording on caller hangup ─────────────────────────
//
// Regression for the bug where a caller hanging up during voicemail recording
// lost the message: the BYE handler cancelled the app before `stop_recording`
// ran, so `on_record_complete` (the only thing that persists) never fired.
// We verify `finalize_recording_for_app_shutdown` finalizes an active
// recording (state → Idle, i.e. stop_recording executed) and is a no-op when
// nothing is recording.

#[tokio::test]
async fn finalize_recording_for_app_shutdown_finalizes_active_recording() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "voicemail".to_string(),
        None,
        true,
    );
    let mut session = build_session(dialplan).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir
        .path()
        .join("voicemail.wav")
        .to_string_lossy()
        .into_owned();
    session.media_profile.path = MediaPathMode::Anchored;
    setup_recording_test_media(&mut session).await;
    let profile = crate::media::negotiate::MediaNegotiator::extract_leg_profile(
        session.media.answer.as_deref().expect("caller SDP prepared for recording"),
    );
    session
        .media
        .recording
        .start_recording(
            profile,
            crate::media::recorder::RecorderOption::new(path),
            1,
            true,
            None,
        )
        .await
        .unwrap();
    assert!(session.media.bridge.is_none());

    session.finalize_recording_for_app_shutdown().await;

    assert!(
        std::fs::metadata(dir.path().join("voicemail.wav"))
            .expect("finalized recording")
            .len()
            >= 44,
        "active recording must be finalized on shutdown"
    );
}

/// `record_stopped` must carry a recording-level `unique_id` (UUID v4) that
/// differs from the call id — the vendor acceptance sheet requires a per-
/// recording identifier, and the same id must land in the session's
/// completed-segment bookkeeping (→ CDR `uniqueId`, →
/// `recording_metadata_available`).
#[tokio::test]
async fn record_stopped_event_carries_recording_unique_id() {
    use crate::rwi::gateway::RwiGateway;
    use parking_lot::RwLock as PlRwLock;

    let gateway = Arc::new(PlRwLock::new(RwiGateway::new()));
    let mut events = gateway.write().subscribe_events();
    let (server, _) =
        create_test_server_with_rwi_gateway(ProxyConfig::default(), gateway.clone()).await;
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto)
        .with_application("ivr".into(), None, true);
    let mut session = build_session_on_server(server, dialplan).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir
        .path()
        .join("unique-id.wav")
        .to_string_lossy()
        .into_owned();
    session.media_profile.path = MediaPathMode::Anchored;
    setup_recording_test_media(&mut session).await;
    let reserved_id = "12345678-1234-4123-8123-123456789abc";
    let result = session.execute_command(CallCommand::StartRecording {
        config: crate::call::domain::RecordConfig {
            path,
            segment_type: Some("agent".into()),
            label: Some("agent-example".into()),
            unique_id: Some(reserved_id.into()),
            ..Default::default()
        },
    }, None).await;
    assert!(result.success, "{result:?}");
    assert!(session.media.bridge.is_none());

    session.finalize_recording_for_app_shutdown().await;

    let entry = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let entry = events.recv().await.expect("event stream open");
            if entry.event.event_type == "record_stopped" {
                break entry;
            }
        }
    })
    .await
    .expect("record_stopped within timeout");

    let call_id = entry.call_id.clone();
    let unique_id = entry.event.payload["unique_id"]
        .as_str()
        .expect("record_stopped must carry unique_id")
        .to_string();
    assert!(
        !unique_id.is_empty() && unique_id.len() == 36 && unique_id.contains('-'),
        "unique_id must be a UUID v4 string, got {unique_id:?}"
    );
    assert_eq!(unique_id, reserved_id, "recording completion must preserve the reserved popup UUID");
    let snapshot = session.record_snapshot();
    assert_eq!(snapshot.recording_segments.len(), 1);
    assert_eq!(snapshot.recording_segments[0].unique_id.as_deref(), Some(reserved_id));
    assert_eq!(snapshot.recording_segments[0].segment_type, "agent");
    assert_eq!(snapshot.recording_segments[0].label, "agent-example");
    assert_ne!(
        unique_id, call_id,
        "unique_id must identify the recording, not duplicate the call id"
    );
    assert_eq!(
        entry.event.payload["call_id"].as_str(),
        Some(call_id.as_str())
    );
    assert!(
        entry.event.payload["filename"].as_str().is_some(),
        "record_stopped payload shape must stay intact: {}",
        entry.event.payload
    );
}

#[tokio::test]
async fn screenpop_supplied_recording_ids_distinguish_artifacts_across_nodes() {
    let mut filenames = Vec::new();
    for unique_id in [
        None,
        Some("12345678-1234-4123-8123-123456789abc"),
        Some("12345678-1234-4123-8123-123456789abd"),
    ] {
        // Separate directories reproduce nodes that cannot see each other's files.
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = create_test_server().await;
        server.recording_policy.store(Arc::new(Some(crate::config::RecordingPolicy {
            path: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        })));
        let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto)
            .with_application("ivr".into(), None, true);
        let mut session = build_session_on_server(server, dialplan).await;
        session.meta.root_session_id = Some("shared-recording-call".into());
        session.media_profile.path = MediaPathMode::Anchored;
        setup_recording_test_media(&mut session).await;
        let result = session.execute_command(CallCommand::StartRecording {
            config: crate::call::domain::RecordConfig {
                segment_type: Some("agent".into()),
                label: Some("agent-example".into()),
                unique_id: unique_id.map(str::to_string),
                ..Default::default()
            },
        }, None).await;
        assert!(result.success, "{result:?}");
        session.finalize_recording_for_app_shutdown().await;
        let snapshot = session.record_snapshot();
        assert_eq!(snapshot.recording_segments.len(), 1);
        let segment = &snapshot.recording_segments[0];
        assert_eq!(segment.label, "agent-example");
        assert_eq!(segment.seq, 1);
        if let Some(unique_id) = unique_id {
            assert_eq!(segment.unique_id.as_deref(), Some(unique_id));
        }
        let path = std::path::Path::new(&segment.path);
        assert!(std::fs::metadata(path).unwrap().len() >= 44);
        filenames.push(path.file_name().unwrap().to_string_lossy().into_owned());
    }
    assert_eq!(filenames[0], "shared-recording-call_01_agent-example.wav");
    assert_ne!(filenames[1], filenames[2], "distinct recording IDs must not deduplicate as one artifact");
}

#[tokio::test]
async fn record_stopped_event_path_predicts_archived_layout() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (server, _) = create_test_server().await;
    server
        .recording_policy
        .store(Arc::new(Some(crate::config::RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(crate::config::RecordingType::Local),
            path: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        })));
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let session = build_session_on_server(server, dialplan).await;

    let start = chrono::DateTime::parse_from_rfc3339(&session.context.created_at)
        .expect("session created_at is rfc3339");
    let day = start
        .with_timezone(&chrono::Utc)
        .format("%Y%m%d")
        .to_string();

    // Auto-generated recordings write directly into `{root}/{YYYYMMDD}/`,
    // and RWI events report the recorded path verbatim (no post-call rename).
    let expected_dir = dir.path().join(&day).to_string_lossy().into_owned();
    assert_eq!(session.recording_output_dir(), expected_dir);

    let recorded = dir
        .path()
        .join(&day)
        .join("call-1.wav")
        .to_string_lossy()
        .into_owned();
    assert_eq!(session.predicted_recording_event_path(&recorded), recorded);

    // Explicit paths (inside or outside the root) are never moved and stay untouched.
    let explicit_in_root = dir.path().join("explicit.wav").to_string_lossy().into_owned();
    assert_eq!(
        session.predicted_recording_event_path(&explicit_in_root),
        explicit_in_root
    );
    let custom = "/data/ob/custom.wav";
    assert_eq!(session.predicted_recording_event_path(custom), custom);
}

#[tokio::test]
async fn record_stopped_event_path_unchanged_for_sipflow_media() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (server, _) = create_test_server().await;
    server
        .recording_policy
        .store(Arc::new(Some(crate::config::RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(crate::config::RecordingType::Sipflow),
            path: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        })));
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let session = build_session_on_server(server, dialplan).await;

    // Sipflow media never archives local WAVs, so the address must not
    // gain a date segment.
    let recorded = dir.path().join("call-2.wav").to_string_lossy().into_owned();
    assert_eq!(session.predicted_recording_event_path(&recorded), recorded);
}

#[tokio::test]
async fn record_stopped_event_path_unchanged_without_policy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (server, _) = create_test_server().await;
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let session = build_session_on_server(server, dialplan).await;

    // No [recording] policy → no archiver → the original path stays valid.
    let recorded = dir.path().join("call-3.wav").to_string_lossy().into_owned();
    assert_eq!(session.predicted_recording_event_path(&recorded), recorded);
}

#[tokio::test]
async fn recording_output_dir_merges_partial_route_policy_with_server_policy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (server, _) = create_test_server().await;
    server
        .recording_policy
        .store(Arc::new(Some(crate::config::RecordingPolicy {
            enabled: Some(true),
            recording_type: Some(crate::config::RecordingType::Local),
            path: Some(dir.path().to_string_lossy().into_owned()),
            subdir: Some("hourly".into()),
            ..Default::default()
        })));
    // Route override only enables recording (`path: None, subdir: None`):
    // must still inherit the server's configured root and hourly subdir.
    let mut dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    dialplan.recording_policy = Some(crate::config::RecordingPolicy {
        enabled: Some(true),
        ..Default::default()
    });
    let session = build_session_on_server(server, dialplan).await;

    let start = chrono::DateTime::parse_from_rfc3339(&session.context.created_at)
        .expect("session created_at is rfc3339")
        .with_timezone(&chrono::Utc);
    let expected = dir
        .path()
        .join(start.format("%Y%m%d").to_string())
        .join(start.format("%H").to_string())
        .to_string_lossy()
        .into_owned();
    assert_eq!(session.recording_output_dir(), expected);
}

#[tokio::test]
async fn finalize_recording_for_app_shutdown_noop_when_idle() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "voicemail".to_string(),
        None,
        true,
    );
    let mut session = build_session(dialplan).await;
    let bridge = playable_bridge("shutdown-idle").await;
    for id in ["caller", "callee"] {
        if let Some(peer) = bridge.leg_for_id(&crate::media::leg_id::LegId::from(id)) {
            session.legs.set_media_leg(&LegId::from(id), peer);
        }
    }
    session.media.bridge = Some(bridge);
    // No file recorder is active; Stop is answered directly by the task.
    let start = Instant::now();
    session.finalize_recording_for_app_shutdown().await;
    let elapsed = start.elapsed();
    // No-op path must skip the finalization grace sleep.
    assert!(
        elapsed < std::time::Duration::from_millis(100),
        "idle path must be a fast no-op, took {:?}",
        elapsed
    );
}

#[tokio::test]
async fn queue_no_agents_hangup_fallback_starts_queue_app() {
    // Explicit Hangup fallback with a distinct failure code → queue app starts.
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let config = make_queue_config_with_fallback(
        "support",
        RouteQueueFallbackConfig {
            failure_code: Some(486),
            failure_reason: Some("All agents unavailable".to_string()),
            ..Default::default()
        },
    );
    let mut session = build_session_with_config(dialplan, config).await;

    let runtime = Arc::new(StartOnlyRuntime::new());
    session.app_runtime = runtime.clone();

    session
        .handle_queue_transfer("support", None, Vec::new(), None)
        .await
        .expect("queue app should start");
    assert_eq!(runtime.start_calls.load(Ordering::SeqCst), 1);
}

// ─── IVR → queue transfer: start_queue_app AlreadyRunning recovery ───────────
//
// Regression for the dead-air bug: when an IVR hands control to a queue via
// `AppAction::Transfer`, the IVR app is still registered as the running app on
// the runtime (only `stop_app` clears it). `start_queue_app` used to call
// `start_app` directly, so the queue app failed with `AlreadyRunning("queue")`
// and the caller sat in silence — no transfer/busy prompt, no fallback to
// `return_app`. It must recover exactly like `start_ivr_app` does: stop the
// stale app and restart.

#[tokio::test]
async fn queue_transfer_recovers_from_already_running() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut config = ProxyConfig::default();
    config.queues.insert(
        "db-1".to_string(),
        RouteQueueConfig {
            name: Some("to-agent".to_string()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "skill-group:nonexistent".to_string(),
                    label: Some("no-agents".to_string()),
                }],
                ..Default::default()
            },
            ..RouteQueueConfig::default()
        },
    );
    let mut session = build_session_with_config(dialplan, config).await;

    let runtime = Arc::new(AlreadyRunningThenOkRuntime::new());
    session.app_runtime = runtime.clone();

    session
        .handle_queue_transfer("db-1", None, Vec::new(), None)
        .await
        .expect("queue transfer should recover from AlreadyRunning");

    assert_eq!(
        runtime.start_calls.load(Ordering::SeqCst),
        2,
        "queue app start should be retried after stopping the stale app"
    );
    assert_eq!(
        runtime.stop_calls.load(Ordering::SeqCst),
        1,
        "the stale running app should be stopped exactly once"
    );
}

/// Test runtime that fails every `queue` start (non-retryable `UnknownApp`)
/// but succeeds for other apps, recording which non-queue apps were started.
struct FailQueueStartRuntime {
    started_apps: std::sync::Mutex<Vec<String>>,
}

impl FailQueueStartRuntime {
    fn new() -> Self {
        Self {
            started_apps: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn started_apps(&self) -> Vec<String> {
        self.started_apps.lock().unwrap().clone()
    }
}

#[async_trait]
impl AppRuntime for FailQueueStartRuntime {
    async fn start_app(
        &self,
        app_name: &str,
        _params: Option<serde_json::Value>,
        _auto_answer: bool,
    ) -> crate::call::runtime::AppResult<()> {
        if app_name == "queue" {
            return Err(AppRuntimeError::UnknownApp(app_name.to_string()));
        }
        self.started_apps.lock().unwrap().push(app_name.to_string());
        Ok(())
    }

    async fn stop_app(&self, _reason: Option<String>) -> crate::call::runtime::AppResult<()> {
        Ok(())
    }

    fn inject_event(&self, _event: serde_json::Value) -> crate::call::runtime::AppResult<()> {
        Ok(())
    }

    fn is_running(&self) -> bool {
        false
    }

    fn current_app(&self) -> Option<String> {
        None
    }
}

#[tokio::test]
async fn queue_transfer_start_failure_with_return_app_returns_to_ivr() {
    // If the queue app cannot be started at all (beyond AlreadyRunning), a
    // configured `return_app` must still rescue the caller back into the app
    // instead of leaving dead air.
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_application(
        "ivr".to_string(),
        None,
        true,
    );
    let mut config = ProxyConfig::default();
    config.queues.insert(
        "db-1".to_string(),
        RouteQueueConfig {
            name: Some("to-agent".to_string()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "skill-group:nonexistent".to_string(),
                    label: Some("no-agents".to_string()),
                }],
                ..Default::default()
            },
            ..RouteQueueConfig::default()
        },
    );
    let mut session = build_session_with_config(dialplan, config).await;

    let runtime = Arc::new(FailQueueStartRuntime::new());
    session.app_runtime = runtime.clone();

    session
        .handle_queue_transfer(
            "db-1",
            Some(crate::proxy::proxy_call::sip_session::ReturnTargetSpec {
                app_name: "ivr".to_string(),
                target: Some("asdf".to_string()),
                params: HashMap::new(),
            }),
            Vec::new(),
            None,
        )
        .await
        .expect("queue start failure with return_app should start the IVR app");

    assert_eq!(
        runtime.started_apps(),
        vec!["ivr".to_string()],
        "queue start failure should fall back to the return app, not start the queue"
    );

    // A queue.start_failed trace event must be recorded.
    let has_trace = session.meta.trace.iter().any(|ev| {
        ev.kind == crate::call_errors::TraceKind::Queue
            && ev.code.as_deref() == Some("queue.start_failed")
    });
    assert!(
        has_trace,
        "expected a queue.start_failed trace event; trace = {:?}",
        session.meta.trace
    );
}

// ── call_ringing hooks for queue-dialed agents (dynamic leg 180 Ringing) ─────

/// Recording hook that captures whether `on_call_ringing` fired (and with
/// which `early_media` flag) plus `on_call_connected` firings.
struct RingingRecordingHook {
    ringing: Arc<AtomicUsize>,
    early_media: Arc<AtomicUsize>,
    connected: Arc<AtomicUsize>,
    leg_generations: Arc<std::sync::Mutex<Vec<(bool, Option<uuid::Uuid>)>>>,
}

impl RingingRecordingHook {
    fn new() -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let ringing = Arc::new(AtomicUsize::new(0));
        let early_media = Arc::new(AtomicUsize::new(0));
        let connected = Arc::new(AtomicUsize::new(0));
        (
            Self {
                ringing: ringing.clone(),
                early_media: early_media.clone(),
                connected: connected.clone(),
                leg_generations: Arc::new(std::sync::Mutex::new(Vec::new())),
            },
            ringing,
            early_media,
            connected,
        )
    }
}

#[async_trait]
impl crate::proxy::proxy_call::session_hooks::CallSessionHook for RingingRecordingHook {
    async fn on_call_ringing(&self, ctx: &CallSessionContext, early_media: bool) {
        self.leg_generations.lock().unwrap().push((false, ctx.leg_generation));
        self.ringing.fetch_add(1, Ordering::SeqCst);
        if early_media {
            self.early_media.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn on_call_connected(&self, ctx: &CallSessionContext) {
        self.leg_generations.lock().unwrap().push((true, ctx.leg_generation));
        self.connected.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn test_leg_hooks_distinguish_new_offers_in_a_reused_slot() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".into(),
        ..Default::default()
    });
    let (mut server, _) = create_test_server().await;
    let (hook, _, _, _) = RingingRecordingHook::new();
    let captured = hook.leg_generations.clone();
    Arc::get_mut(&mut server).unwrap().session_hooks = Arc::new(vec![Arc::new(hook)]);
    let mut session = build_session_on_server(server, dialplan).await;
    let id = LegId::from("callee");
    for attempt in 0..2 {
        if attempt > 0 {
            session.legs.remove(&id);
            session.legs.insert(id.clone(), Leg::new(id.clone()));
        }
        setup_recording_test_media(&mut session).await;
        session.execute_command(CallCommand::LegRinging { leg_id: id.clone() }, None).await;
        session.execute_command(CallCommand::LegConnected {
            leg_id: id.clone(), answer_sdp: None, dialog_id: None,
        }, None).await;
    }
    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 4, "each offer must produce ringing and connect");
    assert_eq!(captured[0].0, false);
    assert_eq!(captured[1].0, true);
    assert!(captured[0].1.is_some(), "callbacks must identify the producing leg lifetime");
    assert_eq!(captured[0].1, captured[1].1);
    assert_eq!(captured[2].1, captured[3].1);
    assert_ne!(captured[0].1, captured[2].1, "a reused slot is a new offer");
}

/// Regression: a dynamic leg (queue-dialed agent) that receives 180 Ringing
/// must fire the `on_call_ringing` session hooks (the CC addon publishes the
/// agent attribution there, enriching the core `call_ringing`). Before the
/// fix, `initiate_sip_leg`'s spawned task only handled 183 early media and
/// never notified the session of a 180 Ringing, so queue-dialed agent legs
/// produced no ringing notification at all.
#[tokio::test]
async fn test_leg_ringing_fires_on_call_ringing_hook() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let (mut server, _config) = create_test_server().await;
    let (hook, ringing, _early_media, _connected) = RingingRecordingHook::new();
    Arc::get_mut(&mut server)
        .expect("server must be uniquely owned for hook registration")
        .session_hooks = Arc::new(vec![Arc::new(hook)]);
    let mut session = build_session_on_server(server, dialplan).await;

    let agent_leg = LegId::from("queue-agent");
    session
        .legs
        .insert(agent_leg.clone(), Leg::new(agent_leg.clone()));

    session
        .execute_command(
            CallCommand::LegRinging {
                leg_id: agent_leg.clone(),
            },
            None,
        )
        .await;

    assert_eq!(
        ringing.load(Ordering::SeqCst),
        1,
        "on_call_ringing hook must fire when a dynamic leg rings"
    );
    assert_eq!(
        session.legs.get(&agent_leg).map(|l| l.state),
        Some(LegState::Ringing),
        "ringing leg should be marked LegState::Ringing"
    );
}

#[tokio::test]
async fn screenpop_route_metadata_reaches_live_session_hooks() {
    let mut dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    dialplan
        .extensions
        .insert(std::collections::HashMap::from([(
            "recording_delivery".to_string(),
            "true".to_string(),
        )]));
    let (mut server, _config) = create_test_server().await;
    let (hook, ringing, _, _) = RingingRecordingHook::new();
    Arc::get_mut(&mut server).unwrap().session_hooks = Arc::new(vec![Arc::new(hook)]);
    let mut session = build_session_on_server(server, dialplan).await;
    let leg_id = LegId::from("queue-agent");
    session
        .legs
        .insert(leg_id.clone(), Leg::new(leg_id.clone()));
    session
        .execute_command(CallCommand::LegRinging { leg_id }, None)
        .await;
    assert_eq!(ringing.load(Ordering::SeqCst), 1);
    let extensions = session.extensions.read();
    assert_eq!(
        extensions
            .get::<std::collections::HashMap<String, String>>()
            .and_then(|data| data.get("recording_delivery"))
            .map(String::as_str),
        Some("true")
    );
}

/// Queue agent attribution: the pin lands BEFORE the LegAdd, so BOTH
/// `call_ringing` events carry `agent_id` with no ring-time hook race.
#[tokio::test]
async fn test_pinned_agent_rides_leg_and_session_call_ringing() {
    use crate::rwi::gateway::RwiGateway;
    use crate::rwi::session::OwnershipMode;
    use parking_lot::RwLock as PlRwLock;

    let gateway = Arc::new(PlRwLock::new(RwiGateway::new()));
    let mut rx = {
        let mut gw = gateway.write();
        let sid = gw
            .create_session(crate::rwi::RwiIdentity {
                token: "test".into(),
                scopes: vec!["call.control".into()],
                        description: None,
            })
            .read()
            .id
            .clone();
        let (tx, rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);
        gw.claim_call_ownership(&sid, "test-session".to_string(), OwnershipMode::Control)
            .expect("claim the test session's call");
        rx
    };

    let (server, _config) =
        create_test_server_with_rwi_gateway(ProxyConfig::default(), gateway.clone()).await;
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session_on_server(server, dialplan).await;

    // The queue app pins the agent BEFORE originating the agent leg (same
    // FIFO command queue, so the pin is processed ahead of the INVITE).
    session
        .execute_command(
            CallCommand::PinAgentMeta {
                agent_id: Some("1001".to_string()),
                agent_name: Some("Alice".to_string()),
            },
            None,
        )
        .await;
    assert_eq!(
        session.session_ext_get("resolved_agent_id").as_deref(),
        Some("1001"),
        "PinAgentMeta must plant the canonical resolved_agent_id \
         (the CC hook's first-resolution path)"
    );
    assert_eq!(
        session.session_ext_get("agent_name").as_deref(),
        Some("Alice")
    );

    // ...then the dynamic leg is added and receives 180 Ringing. The leg
    // mirrors what the queue's LegAdd path builds: purpose=Agent with the
    // pinned attribution snapshotted onto the leg at insert time — that is
    // what drives `leg_role_of` → "agent" on the leg-level event.
    let agent_leg = LegId::from("queue-agent");
    let mut inserted = Leg::new(agent_leg.clone());
    inserted.purpose = Some(crate::call::domain::LegPurpose::Agent);
    inserted.agent_id = Some("1001".to_string());
    session.legs.insert(agent_leg.clone(), inserted);
    session
        .execute_command(
            CallCommand::LegRinging {
                leg_id: agent_leg.clone(),
            },
            None,
        )
        .await;

    // Exactly two ringing events: leg-level (payload attribution) then
    // session-level (call-meta enrichment).
    let mut ringings = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if event["event_type"] == "call_ringing" {
            ringings.push(event);
        }
    }
    assert_eq!(
        ringings.len(),
        2,
        "leg-level + session-level call_ringing expected, got {ringings:?}"
    );

    let leg_event = ringings
        .iter()
        .find(|e| e["leg_id"] == "queue-agent")
        .expect("leg-level call_ringing expected");
    assert_eq!(
        leg_event["agent_id"].as_str(),
        Some("1001"),
        "leg-level call_ringing must carry the pinned agent on its payload: {leg_event}"
    );
    assert_eq!(
        leg_event["agent_name"].as_str(),
        Some("Alice"),
        "leg-level call_ringing must carry the agent name: {leg_event}"
    );
    assert_eq!(
        leg_event["leg_role"].as_str(),
        Some("agent"),
        "leg-level call_ringing must carry leg_role agent for a queue-dispatched leg: {leg_event}"
    );

    let session_event = ringings
        .iter()
        .find(|e| e["leg_id"].is_null())
        .expect("session-level call_ringing expected");
    assert_eq!(
        session_event["agent_id"].as_str(),
        Some("1001"),
        "session-level call_ringing must be enriched with the pinned agent \
         from the call meta: {session_event}"
    );
    assert!(
        session_event.get("leg_role").is_none(),
        "session-level call_ringing must not carry leg_role (leg events only): {session_event}"
    );
}

/// The pinned attribution must reach both ringing events regardless of
/// session-hook timing.
#[tokio::test]
async fn test_pinned_agent_survives_slow_session_hooks() {
    use crate::rwi::gateway::RwiGateway;
    use crate::rwi::session::OwnershipMode;
    use parking_lot::RwLock as PlRwLock;
    use std::time::Duration;

    struct SlowHook;
    #[async_trait]
    impl crate::proxy::proxy_call::session_hooks::CallSessionHook for SlowHook {
        async fn on_call_ringing(&self, _ctx: &CallSessionContext, _early_media: bool) {
            // Emulate a slow agent-resolution backend at ring time.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    for delay_ms in [0u64, 5, 50, 200] {
        let gateway = Arc::new(PlRwLock::new(RwiGateway::new()));
        let mut rx = {
            let mut gw = gateway.write();
            let sid = gw
                .create_session(crate::rwi::RwiIdentity {
                    token: "test".into(),
                    scopes: vec!["call.control".into()],
                                description: None,
                })
                .read()
                .id
                .clone();
            let (tx, rx) = mpsc::unbounded_channel();
            gw.set_session_event_sender(&sid, tx);
            gw.claim_call_ownership(&sid, "test-session".to_string(), OwnershipMode::Control)
                .expect("claim the test session's call");
            rx
        };

        let (mut server, _config) =
            create_test_server_with_rwi_gateway(ProxyConfig::default(), gateway.clone()).await;
        Arc::get_mut(&mut server)
            .expect("unique server ownership for hook registration")
            .session_hooks = Arc::new(vec![Arc::new(SlowHook)]);
        let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
            queue_name: "support".to_string(),
            ..Default::default()
        });
        let mut session = build_session_on_server(server, dialplan).await;

        session
            .execute_command(
                CallCommand::PinAgentMeta {
                    agent_id: Some("1001".to_string()),
                    agent_name: Some("Alice".to_string()),
                },
                None,
            )
            .await;
        let agent_leg = LegId::from("queue-agent");
        session
            .legs
            .insert(agent_leg.clone(), Leg::new(agent_leg.clone()));
        session
            .execute_command(
                CallCommand::LegRinging {
                    leg_id: agent_leg.clone(),
                },
                None,
            )
            .await;

        let mut ringings = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if event["event_type"] == "call_ringing" {
                ringings.push(event);
            }
        }
        assert_eq!(
            ringings.len(),
            2,
            "hook delay {delay_ms}ms: leg + session ringing expected, got {ringings:?}"
        );
        for event in &ringings {
            assert_eq!(
                event["agent_id"].as_str(),
                Some("1001"),
                "hook delay {delay_ms}ms: ringing must carry the pinned agent \
                 regardless of hook timing: {event}"
            );
        }
    }
}

/// Negative contract: without the pin, the leg-level `call_ringing` carries
/// no agent attribution.
#[tokio::test]
async fn test_leg_ringing_without_pin_carries_no_agent() {
    use crate::rwi::gateway::RwiGateway;
    use crate::rwi::session::OwnershipMode;
    use parking_lot::RwLock as PlRwLock;

    let gateway = Arc::new(PlRwLock::new(RwiGateway::new()));
    let mut rx = {
        let mut gw = gateway.write();
        let sid = gw
            .create_session(crate::rwi::RwiIdentity {
                token: "test".into(),
                scopes: vec!["call.control".into()],
                        description: None,
            })
            .read()
            .id
            .clone();
        let (tx, rx) = mpsc::unbounded_channel();
        gw.set_session_event_sender(&sid, tx);
        gw.claim_call_ownership(&sid, "test-session".to_string(), OwnershipMode::Control)
            .expect("claim the test session's call");
        rx
    };

    let (server, _config) =
        create_test_server_with_rwi_gateway(ProxyConfig::default(), gateway.clone()).await;
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto).with_queue(QueuePlan {
        queue_name: "support".to_string(),
        ..Default::default()
    });
    let mut session = build_session_on_server(server, dialplan).await;

    // NO PinAgentMeta — the leg is dialed bare.
    let agent_leg = LegId::from("queue-agent");
    session
        .legs
        .insert(agent_leg.clone(), Leg::new(agent_leg.clone()));
    session
        .execute_command(
            CallCommand::LegRinging {
                leg_id: agent_leg.clone(),
            },
            None,
        )
        .await;

    let leg_event = (&mut rx)
        .try_recv()
        .ok()
        .filter(|e| e["event_type"] == "call_ringing" && e["leg_id"] == "queue-agent")
        .expect("leg-level call_ringing expected");
    assert!(
        leg_event.get("agent_id").is_none(),
        "without a pin the leg-level ringing must NOT invent agent attribution: {leg_event}"
    );
}

/// The RWI originate path dials its first leg outside the regular
/// `dial_sequential` flow, so it drives the session lifecycle hooks through
/// `fire_on_call_ringing_hooks` / `fire_on_call_connected_hooks`. These
/// helpers must fan out to every registered hook with the early_media flag
/// preserved (the CC addon publishes the agent attribution there, enriching
/// the core `call_ringing`/`call_answered` for agent click-to-call originates).
#[tokio::test]
async fn test_originate_fire_helpers_reach_session_hooks() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let (mut server, _config) = create_test_server().await;
    let (hook, ringing, early_media, connected) = RingingRecordingHook::new();
    let captured = hook.leg_generations.clone();
    Arc::get_mut(&mut server)
        .expect("server must be uniquely owned for hook registration")
        .session_hooks = Arc::new(vec![Arc::new(hook)]);
    let mut session = build_session_on_server(server, dialplan).await;
    let mut generations = Vec::new();

    // RWI originates on caller; single-target dialing rings callee. Both
    // paths must keep the producing lifetime through provisional and answer.
    for name in ["caller", "callee"] {
        let leg_id = LegId::from(name);
        for _ in 0..2 {
            session.legs.remove(&leg_id);
            let leg = Leg::new(leg_id.clone());
            let expected = leg.lifecycle_id;
            session.legs.insert(leg_id.clone(), leg);
            let offset = captured.lock().unwrap().len();

            session.fire_on_call_ringing_hooks(&leg_id, false).await;
            session.fire_on_call_ringing_hooks(&leg_id, true).await;
            session.fire_on_call_connected_hooks(&leg_id).await;

            assert_eq!(
                &captured.lock().unwrap()[offset..],
                &[(false, Some(expected)), (false, Some(expected)), (true, Some(expected))],
                "{name}: provisional and answer callbacks must carry the producing leg lifetime"
            );
            assert!(!generations.contains(&expected), "a new leg lifetime must have a distinct identity");
            generations.push(expected);
        }
    }
    assert_eq!(ringing.load(Ordering::SeqCst), 8);
    assert_eq!(early_media.load(Ordering::SeqCst), 4);
    assert_eq!(connected.load(Ordering::SeqCst), 4);
    let removed = LegId::from("removed");
    session.fire_on_call_ringing_hooks(&removed, false).await;
    session.fire_on_call_connected_hooks(&removed).await;
    assert_eq!(captured.lock().unwrap().len(), 12, "a missing leg must not emit an unidentified callback");
}

// ── hold-music resolution chain ──────────────────────────────────────────

fn expect_hold_music_file(resolved: Option<crate::call::domain::MediaSource>) -> String {
    match resolved {
        Some(crate::call::domain::MediaSource::File { path }) => path,
        other => panic!("expected File hold music, got: {other:?}"),
    }
}

use crate::proxy::proxy_call::sip_session::session_hold::{
    LEGACY_HOLD_MUSIC_EXTENSION_KEY, LEGACY_HOLD_MUSIC_HEADER,
};

/// The chain resolves: re-INVITE header > session extension > [proxy]
/// config > built-in default. Every agent hold (REST/console/supervisor)
/// goes through it, so the held party always hears hold audio.
#[tokio::test]
async fn test_resolve_hold_music_priority_chain() {
    // 6. Built-in default: no header, no extension, no config.
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let session = build_session(dialplan).await;
    assert_eq!(
        expect_hold_music_file(session.resolve_hold_music(&[])),
        crate::call::DEFAULT_HOLD_AUDIO,
        "empty chain must fall back to the built-in hold music (not the agent ringback)"
    );

    // 5. [proxy].hold_music config.
    let mut config = ProxyConfig::default();
    config.hold_music = Some("sounds/from-config.wav".to_string());
    let session =
        build_session_with_config(build_dialplan_with_mode(MediaProxyMode::Auto), config).await;
    assert_eq!(
        expect_hold_music_file(session.resolve_hold_music(&[])),
        "sounds/from-config.wav"
    );

    // 4. Session extension under the standard `hold_music` key (the CC addon
    //    injects skill-group metadata.hold_music here).
    {
        let mut ext = session.extensions.write();
        ext.insert(HashMap::from([(
            "hold_music".to_string(),
            "sounds/from-extension.wav".to_string(),
        )]));
    }
    assert_eq!(
        expect_hold_music_file(session.resolve_hold_music(&[])),
        "sounds/from-extension.wav",
        "extension must win over the [proxy] config"
    );

    // 4b. When both keys exist the standard `hold_music` key wins over the
    //     legacy `X-Hold-Music` key (dual-read window for mixed-version
    //     clusters).
    {
        let mut ext = session.extensions.write();
        ext.insert(HashMap::from([
            (
                "hold_music".to_string(),
                "sounds/from-extension.wav".to_string(),
            ),
            (
                LEGACY_HOLD_MUSIC_EXTENSION_KEY.to_string(),
                "sounds/from-legacy-extension.wav".to_string(),
            ),
        ]));
    }
    assert_eq!(
        expect_hold_music_file(session.resolve_hold_music(&[])),
        "sounds/from-extension.wav",
        "the standard extension key must win over the legacy key"
    );

    // 4c. Only the legacy key present (older CC build in a rolling window).
    {
        let mut ext = session.extensions.write();
        ext.insert(HashMap::from([(
            LEGACY_HOLD_MUSIC_EXTENSION_KEY.to_string(),
            "sounds/from-legacy-extension.wav".to_string(),
        )]));
    }
    assert_eq!(
        expect_hold_music_file(session.resolve_hold_music(&[])),
        "sounds/from-legacy-extension.wav",
        "legacy extension key resolves when the standard key is absent"
    );

    // 3/2. re-INVITE carriers beat extensions: the RFC 7433 UUI `hold-music=`
    //      parameter first, then the legacy X-Hold-Music header.
    let uui_headers = [rsipstack::sip::Header::Other(
        "User-to-User".to_string(),
        "00;encoding=hex;purpose=call-center;hold-music=sounds%2Ffrom-uui.wav".to_string(),
    )];
    assert_eq!(
        expect_hold_music_file(session.resolve_hold_music(&uui_headers)),
        "sounds/from-uui.wav",
        "UUI hold-music parameter must win over extensions and config"
    );
    let headers = [rsipstack::sip::Header::Other(
        LEGACY_HOLD_MUSIC_HEADER.to_string(),
        "sounds/from-header.wav".to_string(),
    )];
    assert_eq!(
        expect_hold_music_file(session.resolve_hold_music(&headers)),
        "sounds/from-header.wav",
        "legacy re-INVITE header must win over extension and config"
    );
    // The standard carrier wins over the legacy header when both appear.
    let both = [
        rsipstack::sip::Header::Other(
            "User-to-User".to_string(),
            "00;encoding=hex;hold-music=sounds%2Ffrom-uui.wav".to_string(),
        ),
        rsipstack::sip::Header::Other(
            LEGACY_HOLD_MUSIC_HEADER.to_string(),
            "sounds/from-header.wav".to_string(),
        ),
    ];
    assert_eq!(
        expect_hold_music_file(session.resolve_hold_music(&both)),
        "sounds/from-uui.wav",
        "UUI hold-music parameter must win over the legacy header"
    );

    // http(s) values resolve to the Url variant (UUI value is URL-encoded).
    let url_headers = [rsipstack::sip::Header::Other(
        "User-to-User".to_string(),
        "00;encoding=hex;hold-music=https%3A%2F%2Fcdn.example.com%2Fmoh.mp3".to_string(),
    )];
    assert!(matches!(
        session.resolve_hold_music(&url_headers),
        Some(crate::call::domain::MediaSource::Url { .. })
    ));
}

// ── hangup command → immediate SIP BYE ──

/// Regression: `CallCommand::Hangup` must queue the affected dialogs into
/// `pending_hangup` so the session main loop sends the SIP BYE(s) on its
/// next iteration. Before the fix the command only marked legs `Ended` and
/// cancelled the token — the actual BYE sat behind the 3s shutdown drain
/// (or never went out because the remote hung up first), which was
/// user-visible as "the survey requested a hangup but the call stayed up".
#[tokio::test]
async fn hangup_command_queues_bye_dialogs_immediately() {
    use crate::call::domain::HangupCommand;

    let mut session = build_session(build_dialplan_with_mode(MediaProxyMode::Bypass)).await;
    session.bridge.active = true;
    let caller_dialog_id = session.caller_dialog_id();

    let result = session
        .execute_command(CallCommand::Hangup(HangupCommand::all(None, None)), None)
        .await;
    assert!(result.success, "hangup command must succeed");
    assert!(!session.bridge.active);
    assert!(session.cancel_token.is_cancelled());

    // The caller leg is ended AND its dialog is queued for an immediate BYE.
    assert_eq!(
        session.legs.get(&LegId::from("caller")).map(|l| l.state),
        Some(LegState::Ended)
    );
    assert!(
        session.pending_hangup.contains(&caller_dialog_id),
        "caller dialog must be queued in pending_hangup for an immediate BYE"
    );
}

/// `cascade = None` (single-leg semantics) must NOT queue any BYE — the
/// command is a no-op for dialogs in that mode.
#[tokio::test]
async fn hangup_command_cascade_none_queues_nothing() {
    use crate::call::domain::{HangupCascade, HangupCommand};

    let mut session = build_session(build_dialplan_with_mode(MediaProxyMode::Bypass)).await;
    session.bridge.active = true;
    assert!(session.update_leg_state(&LegId::from("caller"), LegState::Connected));

    let result = session
        .execute_command(
            CallCommand::Hangup(HangupCommand::all(None, None).with_cascade(HangupCascade::None)),
            None,
        )
        .await;
    assert!(result.success);
    assert!(session.bridge.active);
    assert!(!session.cancel_token.is_cancelled());
    assert!(
        session.pending_hangup.is_empty(),
        "cascade=None must not queue any BYE dialog"
    );
}

// ── queue-enricher INVITE header merge ──

#[test]
fn merge_leg_invite_headers_caller_headers_take_precedence() {
    use rsipstack::sip::Header;
    let caller = vec![
        Header::Other("User-to-User".into(), "root-1;purpose=call-center".into()),
        Header::Other(
            "Call-Info".into(),
            "<http://desk/cc>;purpose=call-center".into(),
        ),
    ];
    let location = vec![Header::Other(
        "Call-Info".into(),
        "<http://legacy/location>".into(),
    )];

    let merged =
        SipSession::merge_leg_invite_headers(caller.clone(), Some(location)).expect("merged");
    // Caller headers win duplicate-name resolution — the same-named location
    // header is DROPPED (dedup), not appended: the INVITE must carry each
    // header name once.
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0].value(), caller[0].value());
    assert_eq!(merged[1].value(), caller[1].value());
}

/// Protocol-managed headers captured from a REGISTER (registrar stores the
/// full REGISTER header set on the location) must not leak into the new
/// leg's INVITE — the stack generates its own Contact / User-Agent / Via /
/// … and SIP.js REGISTERs also carry Allow / Supported / X-Auth-Token.
/// Regression for the Contact ×3 / User-Agent ×3 / X-Auth-Token ×2 INVITE.
#[test]
fn merge_leg_invite_headers_filters_protocol_headers_and_dedupes() {
    use rsipstack::sip::Header;
    let caller = vec![
        // Enricher/business headers — must survive.
        Header::Other("User-to-User".into(), "q=support;t=inbound".into()),
        Header::Other("X-Auth-Token".into(), "jwt-from-first-lookup".into()),
        // REGISTER-captured noise that arrived with the caller set.
        Header::Other(
            "Contact".into(),
            "<sip:abc@127.0.0.1:53847;transport=ws>;expires=300".into(),
        ),
        Header::Other("User-Agent".into(), "cc-phone/sip.js".into()),
    ];
    let location = vec![
        // Fresh locator lookup repeats the REGISTER set.
        Header::Other("X-Auth-Token".into(), "jwt-from-second-lookup".into()),
        Header::Other("Allow".into(), "ACK,CANCEL,INVITE".into()),
        Header::Other("Supported".into(), "outbound, path, gruu".into()),
        Header::Other("Expires".into(), "300".into()),
        Header::Other("Max-Forwards".into(), "70".into()),
        Header::Other(
            "Via".into(),
            "SIP/2.0/WS 127.0.0.1:53847;branch=z9hG4bKx".into(),
        ),
        Header::Other("From".into(), "<sip:bob@localhost>;tag=1".into()),
        Header::Other("Content-Type".into(), "application/sdp".into()),
    ];

    let merged = SipSession::merge_leg_invite_headers(caller, Some(location)).expect("merged");

    let count = |name: &str| {
        merged
            .iter()
            .filter(|h| h.name().eq_ignore_ascii_case(name))
            .count()
    };
    // Business headers kept exactly once (first occurrence wins).
    assert_eq!(count("User-to-User"), 1);
    assert_eq!(count("X-Auth-Token"), 1);
    assert_eq!(
        merged
            .iter()
            .find(|h| h.name().eq_ignore_ascii_case("X-Auth-Token"))
            .unwrap()
            .value(),
        "jwt-from-first-lookup"
    );
    // Protocol-managed names fully dropped from BOTH sets.
    for name in [
        "Contact",
        "User-Agent",
        "Allow",
        "Supported",
        "Expires",
        "Max-Forwards",
        "Via",
        "From",
        "Content-Type",
    ] {
        assert_eq!(count(name), 0, "header {name} must be filtered out");
    }
}

/// Without caller headers the location set is still filtered (the REGISTER
/// noise must not reach the INVITE even on the location-only path).
#[test]
fn merge_leg_invite_headers_filters_location_only_set() {
    use rsipstack::sip::Header;
    let location = vec![
        Header::Other("X-Route-Tag".into(), "edge-1".into()),
        Header::Other("Contact".into(), "<sip:abc@127.0.0.1>;expires=300".into()),
        Header::Other("User-Agent".into(), "cc-phone/sip.js".into()),
    ];
    let merged = SipSession::merge_leg_invite_headers(Vec::new(), Some(location)).unwrap();
    assert_eq!(merged.len(), 1);
    assert!(merged[0].name().eq_ignore_ascii_case("X-Route-Tag"));
}

#[test]
fn merge_leg_invite_headers_empty_caller_keeps_location_set() {
    use rsipstack::sip::Header;
    let location = vec![Header::Other("X-Loc".into(), "1".into())];
    let merged = SipSession::merge_leg_invite_headers(Vec::new(), Some(location.clone()));
    assert_eq!(merged, Some(location));

    // No caller headers and no location headers → still None.
    assert_eq!(SipSession::merge_leg_invite_headers(Vec::new(), None), None);
}

#[test]
fn merge_leg_invite_headers_no_location_headers() {
    use rsipstack::sip::Header;
    let caller = vec![Header::Other("X-Enrich".into(), "1".into())];
    let merged = SipSession::merge_leg_invite_headers(caller.clone(), None).expect("merged");
    assert_eq!(merged, caller);
}

// ── IVR start-failure fallback guards ──

fn route_point_config(action: crate::proxy::routing::RouteAction) -> ProxyConfig {
    use crate::proxy::routing::{MatchConditions, RouteRule};

    let mut config = ProxyConfig::default();
    config.routes = Some(vec![RouteRule {
        direction: Default::default(),
        name: "route-point".to_string(),
        priority: 100,
        match_conditions: MatchConditions {
            request_uri_user: Some("39230".to_string()),
            ..Default::default()
        },
        action,
        ..Default::default()
    }]);
    config
}

fn route_point_dialplan() -> Dialplan {
    build_dialplan_with_mode(MediaProxyMode::Auto)
        .with_caller("sip:alice@rustpbx.test".try_into().unwrap())
}

async fn execute_route_point_transfer(
    session: &mut SipSession,
) -> crate::call::runtime::CommandResult {
    assert!(session.update_leg_state(&LegId::from("caller"), LegState::Connected));
    let (_callee_tx, mut callee_rx) = mpsc::unbounded_channel();
    session
        .execute_command(
            CallCommand::Transfer {
                leg_id: LegId::from("caller"),
                target: "toivr:39230".to_string(),
                attended: false,
            },
            Some(&mut callee_rx),
        )
        .await
}

fn assert_route_point_handoff_terminated(session: &SipSession) {
    assert_eq!(
        session
            .legs
            .get(&LegId::from("caller"))
            .map(|leg| leg.state),
        Some(LegState::Ended)
    );
    assert!(session.pending_hangup.contains(&session.caller_dialog_id()));
}

#[tokio::test]
async fn route_point_fallback_matches_current_invocation_context() {
    use crate::proxy::routing::MatchConditions;
    use sea_orm::DatabaseConnection;

    let mut config = ProxyConfig::default();
    config.ivr_fallback = Some(crate::config::IvrFallbackConfig {
        default: Some("original-safe".to_string()),
        rules: vec![crate::config::IvrFallbackRule {
            name: Some("routed-context".to_string()),
            priority: 100,
            match_conditions: MatchConditions {
                callee: Some("route-200".to_string()),
                headers: HashMap::from([("header.Vendor-Business-Type".to_string(), "34".to_string())]),
                ..Default::default()
            },
            target: "routed-safe".to_string(),
        }],
    });
    let mut session = build_session_with_config(route_point_dialplan(), config).await;
    let app_context = Arc::new(ApplicationContext::new(
        DatabaseConnection::default(),
        CallInfo {
            session_id: "test-session".to_string(),
            caller: "alice".to_string(),
            callee: "original-100".to_string(),
            direction: "inbound".to_string(),
            started_at: chrono::Utc::now(),
            sip_headers: HashMap::from([("Vendor-Business-Type".to_string(), "old".to_string())]),
            route_name: None,
        },
        Arc::new(crate::config::Config::default()),
        reqwest::Client::new(),
    ));
    let mut runtime = RoutePointRuntime::new(&[]);
    runtime.context = Some(app_context);
    runtime.invocation = Some(AppInvocationContext {
        app_execution_id: 2,
        callee: "route-200".to_string(),
        sip_headers: HashMap::from([("Vendor-Business-Type".to_string(), "34".to_string())]),
        variables: HashMap::new(),
    });
    let runtime = Arc::new(runtime);
    session.app_runtime = runtime.clone();

    session
        .try_ivr_fallback_after_start_failure(
            anyhow::anyhow!("route application failed"),
            "toivr:39230",
            &HashMap::new(),
        )
        .await
        .expect("current invocation should select a direct IVR fallback");

    let starts = runtime.started_apps();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].0, "ivr");
    assert!(
        starts[0]
            .1
            .as_ref()
            .and_then(|params| params.get("file"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|file| file.contains("routed-safe"))
    );
}

#[tokio::test]
async fn route_point_abort_terminates_without_fallback() {
    use crate::proxy::routing::RouteAction;

    let mut config = route_point_config(RouteAction {
        action: Some("busy".to_string()),
        ..Default::default()
    });
    config.ivr_fallback = Some(crate::config::IvrFallbackConfig {
        default: Some("safe-ivr".to_string()),
        rules: vec![],
    });
    let mut session = build_session_with_config(route_point_dialplan(), config).await;
    let runtime = Arc::new(RoutePointRuntime::new(&[]));
    session.app_runtime = runtime.clone();

    let result = execute_route_point_transfer(&mut session).await;

    assert!(!result.success);
    assert!(runtime.started_apps().is_empty());
    assert_route_point_handoff_terminated(&session);
}

#[tokio::test]
async fn route_point_miss_without_fallback_terminates() {
    let mut session =
        build_session_with_config(route_point_dialplan(), ProxyConfig::default()).await;
    session.app_runtime = Arc::new(RoutePointRuntime::new(&[]));

    let result = execute_route_point_transfer(&mut session).await;

    assert!(!result.success);
    assert_route_point_handoff_terminated(&session);
}

#[tokio::test]
async fn route_point_queue_result_starts_direct_ivr_fallback_once() {
    use crate::proxy::routing::RouteAction;

    let mut config = route_point_config(RouteAction {
        action: Some("queue".to_string()),
        queue: Some("support".to_string()),
        ..Default::default()
    });
    config.queues.insert(
        "support".to_string(),
        RouteQueueConfig {
            name: Some("support".to_string()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "sip:agent@rustpbx.test".to_string(),
                    label: None,
                }],
                ..Default::default()
            },
            ..Default::default()
        },
    );
    config.ivr_fallback = Some(crate::config::IvrFallbackConfig {
        default: Some("safe-ivr".to_string()),
        rules: vec![],
    });
    let mut session = build_session_with_config(route_point_dialplan(), config).await;
    let runtime = Arc::new(RoutePointRuntime::new(&[]));
    session.app_runtime = runtime.clone();

    let result = execute_route_point_transfer(&mut session).await;

    assert!(result.success);
    assert_eq!(
        runtime
            .started_apps()
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        vec!["ivr".to_string()]
    );
}

#[tokio::test]
async fn route_point_app_and_fallback_start_failure_terminates() {
    use crate::proxy::routing::RouteAction;
    use crate::proxy::proxy_call::ivr_exec_hook::{IvrExecResult, IvrExecState};

    let mut config = route_point_config(RouteAction {
        action: Some("application".to_string()),
        app: Some("step_ivr".to_string()),
        ..Default::default()
    });
    config.ivr_fallback = Some(crate::config::IvrFallbackConfig {
        default: Some("safe-ivr".to_string()),
        rules: vec![],
    });
    let (server, _) = create_test_server_with_session_hooks(
        config,
        vec![Arc::new(
            crate::proxy::proxy_call::ivr_exec_hook::IvrExecHook,
        )],
    )
    .await;
    let mut session = build_session_on_server(server, route_point_dialplan()).await;
    let runtime = Arc::new(RoutePointRuntime::new(&["step_ivr", "ivr"]));
    session.app_runtime = runtime.clone();
    {
        let mut extensions = session.extensions.write();
        extensions.insert(IvrExecState {
            app_execution_id: Some(1),
            request_id: "request-route-failure".to_string(),
            held_leg: None,
            initiator_leg: LegId::from("callee"),
            webhook_url: None,
            webhook_allow_private_hosts: false,
            app_name: "ivr".to_string(),
            metadata: serde_json::Value::Null,
        });
        extensions.insert(IvrExecResult {
            app_execution_id: Some(1),
            status: "transferred".to_string(),
            reason: "transfer_to_ivr".to_string(),
            routing_target: Some("toivr:39230".to_string()),
            collected: Default::default(),
            trace: Vec::new(),
            duration_ms: 0,
            completion_time: "2026-09-29T00:00:00Z".to_string(),
        });
    }

    assert!(session.update_leg_state(&LegId::from("caller"), LegState::Connected));
    let (_callee_tx, mut callee_rx) = mpsc::unbounded_channel();
    let result = session
        .execute_command(
            CallCommand::Transfer {
                leg_id: LegId::from("caller"),
                target: "toivr:39230?_ivr_resume=1".to_string(),
                attended: false,
            },
            Some(&mut callee_rx),
        )
        .await;

    assert!(!result.success);
    assert_eq!(
        runtime
            .started_apps()
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        vec!["step_ivr".to_string(), "ivr".to_string()]
    );
    assert_route_point_handoff_terminated(&session);
    assert!(session.extensions.read().get::<IvrExecState>().is_none());
}

/// With no `[proxy.ivr_fallback]` configured the original start error must
/// surface unchanged — no silent swallowing.
#[tokio::test]
async fn ivr_start_failure_without_fallback_config_returns_original_error() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let config = ProxyConfig::default();
    let session = build_session_with_config(dialplan, config).await;

    let err = session
        .try_ivr_fallback_after_start_failure(
            anyhow::anyhow!("IVR 'sales' failed to start"),
            "sales",
            &HashMap::new(),
        )
        .await
        .expect_err("unconfigured fallback must return the original error");
    assert!(
        err.to_string().contains("sales"),
        "original error must surface, got {err}"
    );
}

/// A retry flagged with `ivr_fallback_used=1` must not fall back again —
/// this guard is what prevents fallback loops between two broken IVRs.
#[tokio::test]
async fn ivr_start_failure_with_used_flag_does_not_fallback_again() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let mut config = ProxyConfig::default();
    config.ivr_fallback = Some(crate::config::IvrFallbackConfig {
        default: Some("fallback-ivr".to_string()),
        rules: vec![],
    });
    let session = build_session_with_config(dialplan, config).await;

    let mut query = HashMap::new();
    query.insert("ivr_fallback_used".to_string(), "1".to_string());
    let err = session
        .try_ivr_fallback_after_start_failure(
            anyhow::anyhow!("IVR 'fallback-ivr' failed again"),
            "fallback-ivr",
            &query,
        )
        .await
        .expect_err("used flag must short-circuit the fallback");
    assert!(err.to_string().contains("failed again"));
}

/// When the resolved fallback target is the very IVR that just failed,
/// retrying would loop forever — the original error must surface.
#[tokio::test]
async fn ivr_start_failure_with_same_target_does_not_retry() {
    let dialplan = build_dialplan_with_mode(MediaProxyMode::Auto);
    let mut config = ProxyConfig::default();
    config.ivr_fallback = Some(crate::config::IvrFallbackConfig {
        default: Some("broken-ivr".to_string()),
        rules: vec![],
    });
    let session = build_session_with_config(dialplan, config).await;

    let err = session
        .try_ivr_fallback_after_start_failure(
            anyhow::anyhow!("IVR 'broken-ivr' failed to start"),
            "broken-ivr",
            &HashMap::new(),
        )
        .await
        .expect_err("same-target fallback must not retry");
    assert!(err.to_string().contains("broken-ivr"));
}

/// A `toivr:` transfer (JumpIvr) must inject the flow origin into the
/// successor's route-context variables so its step provider can see who
/// jumped to it: `transferred_from` (feeds the ProviderContext field, see
/// the executor's variable fallback) plus `source_ivr` / `source_node`
/// passthrough variables. Without injection the successor is
/// indistinguishable from a fresh call entry.
#[tokio::test]
async fn toivr_transfer_injects_origin_into_route_variables() {
    use crate::proxy::routing::RouteAction;

    let config = route_point_config(RouteAction {
        action: Some("application".to_string()),
        app: Some("ivr".to_string()),
        ..Default::default()
    });
    let mut session = build_session_with_config(route_point_dialplan(), config).await;
    let runtime = Arc::new(RoutePointRuntime::new(&[]).with_current_app("ivr"));
    session.app_runtime = runtime.clone();

    // The runtime has returned from a queue into IVR, while CallMeta still
    // carries the historical queue application and queue name.
    session.meta.app_name = Some("queue".to_string());
    session.meta.queue_name = Some("support".to_string());
    session.session_ext_set("ivr", "main-ivr");
    session.session_ext_set("ivr_node", "menu-1");

    let result = execute_route_point_transfer(&mut session).await;

    assert!(
        result.success,
        "toivr transfer should succeed: {:?}",
        result
    );
    assert_eq!(
        runtime
            .started_apps()
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        vec!["ivr".to_string()]
    );
    let vars = runtime.route_variables();
    assert_eq!(vars.len(), 1);
    assert_eq!(
        vars[0].get("transferred_from").map(String::as_str),
        Some("ivr")
    );
    assert_eq!(
        vars[0].get("source_ivr").map(String::as_str),
        Some("main-ivr")
    );
    assert_eq!(
        vars[0].get("source_node").map(String::as_str),
        Some("menu-1")
    );
}

#[tokio::test]
async fn ivr_exec_toivr_handoff_rebinds_the_successor_generation() {
    use crate::proxy::proxy_call::ivr_exec_hook::{IvrExecResult, IvrExecState};
    use crate::proxy::routing::RouteAction;

    let config = route_point_config(RouteAction {
        action: Some("application".to_string()),
        app: Some("ivr".to_string()),
        ..Default::default()
    });
    let mut session = build_session_with_config(route_point_dialplan(), config).await;
    let mut runtime = RoutePointRuntime::new(&[]).with_current_app("ivr");
    runtime.invocation = Some(AppInvocationContext {
        app_execution_id: 2,
        callee: "39230".to_string(),
        sip_headers: HashMap::new(),
        variables: HashMap::new(),
    });
    session.app_runtime = Arc::new(runtime);
    {
        let mut extensions = session.extensions.write();
        extensions.insert(IvrExecState {
            app_execution_id: Some(1),
            request_id: "request-resume".to_string(),
            held_leg: None,
            initiator_leg: LegId::from("callee"),
            webhook_url: None,
            webhook_allow_private_hosts: false,
            app_name: "ivr".to_string(),
            metadata: serde_json::Value::Null,
        });
        extensions.insert(IvrExecResult {
            app_execution_id: Some(1),
            status: "transferred".to_string(),
            reason: "transfer_to_ivr".to_string(),
            routing_target: Some("toivr:39230".to_string()),
            collected: [("dtmf_input".to_string(), "7".to_string())]
                .into_iter()
                .collect(),
            trace: Vec::new(),
            duration_ms: 0,
            completion_time: "2026-09-29T00:00:00Z".to_string(),
        });
    }
    assert!(session.update_leg_state(&LegId::from("caller"), LegState::Connected));
    let (_callee_tx, mut callee_rx) = mpsc::unbounded_channel();

    let result = session
        .execute_command(
            CallCommand::Transfer {
                leg_id: LegId::from("caller"),
                target: "toivr:39230?_ivr_resume=1".to_string(),
                attended: false,
            },
            Some(&mut callee_rx),
        )
        .await;

    assert!(result.success, "resumable toivr transfer must succeed");
    {
        let extensions = session.extensions.read();
        assert_eq!(
            extensions
                .get::<IvrExecState>()
                .expect("logical ivr.exec invocation must survive")
                .app_execution_id,
            Some(2),
            "the successor app must own the logical ivr.exec invocation"
        );
    }
    let previous_result =
        crate::proxy::proxy_call::ivr_exec_hook::combined_ivr_exec_result(
            &session.extensions,
            Some(1),
        );
    assert_eq!(
        previous_result
            .as_ref()
            .and_then(|result| result.collected.get("dtmf_input"))
            .map(String::as_str),
        Some("7"),
        "handoff must preserve values collected by the previous segment"
    );
}

/// Remembered IVR metadata must not hide the queue currently serving the call.
/// This is the normal IVR -> queue -> agent shape before an agent sends REFER.
#[tokio::test]
async fn toivr_transfer_from_queue_agent_detaches_old_leg_and_redacts_event() {
    use crate::call::domain::HangupCommand;
    use crate::proxy::routing::RouteAction;
    use crate::rwi::gateway::RwiGateway;

    let config = route_point_config(RouteAction {
        action: Some("application".to_string()),
        app: Some("ivr".to_string()),
        ..Default::default()
    });
    let gateway = RwiGateway::new();
    let mut events = gateway.subscribe_events();
    let (server, _) =
        create_test_server_with_rwi_gateway(config, Arc::new(parking_lot::RwLock::new(gateway)))
            .await;
    let mut session = build_session_on_server(server, route_point_dialplan()).await;
    let mut runtime = RoutePointRuntime::new(&[]);
    runtime.invocation = Some(AppInvocationContext {
        app_execution_id: 1,
        callee: "queue".to_string(),
        sip_headers: HashMap::from([
            ("X-Route-Metadata".to_string(), "route-default".to_string()),
            (
                "X-Unchanged-Context".to_string(),
                "route-default-retained".to_string(),
            ),
        ]),
        variables: HashMap::new(),
    });
    let runtime = Arc::new(runtime);
    session.app_runtime = runtime.clone();
    session.session_ext_set("ivr", "remembered-ivr");
    session.meta.queue_name = Some("support".to_string());
    assert!(session.update_leg_state(&LegId::from("caller"), LegState::Connected));
    let agent = LegId::from("agent-leg");
    session.legs.insert(agent.clone(), Leg::new(agent.clone()));
    assert!(session.update_leg_state(&agent, LegState::Connected));
    let mut media = playable_bridge_with_peer("refer-egress", agent.as_str()).await;
    media.accept(crate::media::media_bridge::LegSide::A).await;
    media.accept(crate::media::media_bridge::LegSide::B).await;
    session.legs.set_media_leg(
        &LegId::from("caller"),
        media
            .leg_for_id(&crate::media::leg_id::LegId::from("caller"))
            .unwrap(),
    );
    session.legs.set_media_leg(
        &agent,
        media
            .leg_for_id(&crate::media::leg_id::LegId::from(agent.as_str()))
            .unwrap(),
    );
    session.bridge = BridgeConfig::bridge(LegId::from("caller"), agent.clone());
    session.media.bridge = Some(media);
    let agent_dialog = rsipstack::dialog::DialogId {
        call_id: "agent-dialog".into(),
        local_tag: "local".into(),
        remote_tag: "remote".into(),
    };
    session.meta.connected_callee = Some("sip:agent@rustpbx.test".to_string());
    session.meta.connected_callee_dialog_id = Some(agent_dialog.clone());
    session.callee_dialogs.insert(agent_dialog.clone(), ());
    let (_callee_tx, mut callee_rx) = mpsc::unbounded_channel();

    let result = session.handle_transfer(
        agent.clone(),
        "toivr:39230?private_context=secret-value".to_string(),
        false,
        crate::proxy::proxy_call::sip_session::TransferDisposition::Detach,
        &mut callee_rx,
        HashMap::from([
            ("X-Route-Metadata".to_string(), "workflow=feedback".to_string()),
            ("X-Trace-Context".to_string(), "trace-test".to_string()),
        ]),
        crate::call::domain::TransferTimeouts::default(),
    ).await;
    assert!(result.is_ok(), "toivr transfer should succeed: {:?}", result);
    assert_eq!(
        runtime.route_variables()[0]
            .get("transferred_from")
            .map(String::as_str),
        Some("queue")
    );
    assert_eq!(
        runtime.route_sip_headers()[0]
            .get("X-Route-Metadata")
            .map(String::as_str),
        Some("workflow=feedback")
    );
    assert_eq!(
        runtime.route_sip_headers()[0]
            .get("X-Trace-Context")
            .map(String::as_str),
        Some("trace-test")
    );
    assert_eq!(
        runtime.route_sip_headers()[0]
            .get("X-Unchanged-Context")
            .map(String::as_str),
        Some("route-default-retained")
    );
    assert!(session.meta.transferred);
    assert!(!session.legs.contains_key(&agent));
    assert!(session.meta.connected_callee_dialog_id.is_none());
    assert!(session.pending_hangup.contains(&agent_dialog));
    assert!(!session.callee_dialogs.contains_key(&agent_dialog));
    assert!(!session.pending_hangup.contains(&session.caller_dialog_id()));

    let entry = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let entry = events.recv().await.expect("event tap must stay open");
            if entry.event.event_type == "call_transferred" {
                return entry;
            }
        }
    })
    .await
    .expect("call_transferred must be emitted");
    assert_eq!(entry.event.payload["transfer_target"], "toivr:39230");
    assert_eq!(entry.event.payload["transfer_target_type"], "route_point");
    assert_eq!(
        entry.event.payload["transfer_source"]["source_type"],
        "queue"
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let prompt = write_silence_wav(dir.path(), "survey.wav", 8000, 800);
    let (app_event_tx, mut app_event_rx) = mpsc::unbounded_channel();
    session
        .app_event_bridge
        .set_app_event_sender(Some(app_event_tx));
    let play = session
        .execute_command(
            CallCommand::Play {
                leg_id: None,
                source: crate::call::domain::MediaSource::File {
                    path: prompt.to_str().unwrap().to_string(),
                },
                options: Some(crate::call::domain::PlayOptions {
                    track_id: Some("survey-prompt".to_string()),
                    ..Default::default()
                }),
            },
            None,
        )
        .await;
    assert!(
        play.success,
        "successor IVR prompt must play: {:?}",
        play.message
    );

    let audio_complete = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            match app_event_rx.recv().await.expect("app event channel open") {
                crate::call::app::ControllerEvent::AudioComplete {
                    track_id,
                    interrupted,
                } if track_id == "survey-prompt" => break interrupted,
                _ => {}
            }
        }
    })
    .await
    .expect("successor IVR must receive playback completion");
    assert!(!audio_complete, "survey prompt must finish naturally");

    let hangup = session
        .execute_command(CallCommand::Hangup(HangupCommand::all(None, None)), None)
        .await;
    assert!(hangup.success, "successor hangup must remain executable");
    assert!(session.pending_hangup.contains(&session.caller_dialog_id()));
}

/// Remembered IVR metadata must not hide the agent currently transferring the call.
#[tokio::test]
async fn toivr_transfer_prefers_current_agent_over_remembered_ivr() {
    use crate::proxy::routing::RouteAction;

    let config = route_point_config(RouteAction {
        action: Some("application".to_string()),
        app: Some("ivr".to_string()),
        ..Default::default()
    });
    let mut session = build_session_with_config(route_point_dialplan(), config).await;
    let runtime = Arc::new(RoutePointRuntime::new(&[]));
    session.app_runtime = runtime.clone();
    session.session_ext_set("ivr", "remembered-ivr");
    session.session_ext_set("resolved_agent_id", "1001");

    let result = execute_route_point_transfer(&mut session).await;

    assert!(
        result.success,
        "toivr transfer should succeed: {:?}",
        result
    );
    assert_eq!(
        runtime.route_variables()[0]
            .get("transferred_from")
            .map(String::as_str),
        Some("agent")
    );
}

#[tokio::test]
async fn file_output_policy_applies_to_automatic_and_on_demand_recording() {
    use crate::config::RecordingPolicy;
    use crate::call::domain::RecordConfig;
    use crate::media::recorder::RecorderOption;
    use rustrtc::rtp::{RtpHeader, RtpPacket};
    use rustrtc::peer_connection::RtpObserver;
    for automatic in [false, true] {
        for override_mode in 0..3 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("output.wav");
            let (server, _) = create_test_server().await;
            let policy: RecordingPolicy = toml::from_str(
                "samplerate = 16000\nptime = 20\nstereo_swap = true",
            ).unwrap();
            server.recording_policy.store(Arc::new(Some(policy)));
            let mut dialplan = build_dialplan_with_mode(MediaProxyMode::All);
            if override_mode > 0 {
                dialplan.recording_policy = Some(RecordingPolicy {
                    samplerate: Some(48000),
                    stereo_swap: Some(override_mode == 2),
                    // Partial overrides must inherit global ptime.
                    ..Default::default()
                });
            }
            if automatic || override_mode == 2 {
                let mut option = RecorderOption::new(path.to_string_lossy().into_owned());
                if override_mode == 2 {
                    option.samplerate = Some(8000);
                    option.ptime = Some(30);
                    option.stereo_swap = Some(false);
                }
                dialplan.recording.option = Some(option);
            }
            let mut session = build_session_on_server(server, dialplan).await;
            session.media_profile.path = MediaPathMode::Anchored;
            setup_recording_test_media(&mut session).await;
            if automatic {
                session.set_auto_recorder().await.unwrap();
            } else {
                let result = session.execute_command(CallCommand::StartRecording {
                    config: RecordConfig {
                        path: path.to_string_lossy().into_owned(),
                        ..Default::default()
                    },
                }, None).await;
                assert!(result.success, "{result:?}");
            }
            let peer = session.legs.media_leg(&LegId::from("caller")).unwrap();
            let tap = peer.ingress_tap();
            let mut encoder = audio_codec::create_encoder(audio_codec::CodecType::PCMU);
            let addr = "127.0.0.1:12345".parse().unwrap();
            for seq in 0..10u16 {
                let ingress = RtpPacket::new(RtpHeader::new(0, seq, seq as u32 * 160, 1234),
                    encoder.encode(&vec![8000; 160]).to_vec());
                let egress = RtpPacket::new(RtpHeader::new(0, seq, seq as u32 * 160, 5678),
                    encoder.encode(&vec![-8000; 160]).to_vec());
                tap.on_ingress(&ingress, addr);
                tap.on_egress(&egress, addr);
            }
            session.finalize_recording_for_app_shutdown().await;
            let wav = std::fs::read(path).unwrap();
            assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()),
                [16000, 48000, 8000][override_mode]);
            assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1);
            let samples: Vec<i16> = wav[44..].chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
            assert!(!samples.is_empty());
            let middle = samples.len() / 4 * 2;
            if override_mode > 0 {
                assert!(samples[middle] > 6000 && samples[middle + 1] < -6000);
            } else {
                assert!(samples[middle] < -6000 && samples[middle + 1] > 6000);
            }
        }
    }
}

/// End-to-end: a global `stereo_mode = "external_left"` policy swaps the
/// channels on an outbound call so the callee (external party, fed as the
/// egress stream here) lands on the left channel of the WAV.
#[tokio::test]
async fn file_output_external_left_swaps_outbound_call_channels() {
    use crate::config::RecordingPolicy;
    use rustrtc::rtp::{RtpHeader, RtpPacket};
    use rustrtc::peer_connection::RtpObserver;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("external-left.wav");
    let (server, _) = create_test_server().await;
    let policy: RecordingPolicy =
        toml::from_str("stereo_mode = \"external_left\"\nsamplerate = 16000").unwrap();
    server.recording_policy.store(Arc::new(Some(policy)));
    let mut dialplan = build_dialplan_with_mode(MediaProxyMode::All);
    // Extension-dialed outbound: the external party is the callee (leg B).
    dialplan.direction = DialDirection::Outbound;
    dialplan.recording.option = Some(crate::media::recorder::RecorderOption::new(
        path.to_string_lossy().into_owned(),
    ));
    let mut session = build_session_on_server(server, dialplan).await;
    session.media_profile.path = MediaPathMode::Anchored;
    setup_recording_test_media(&mut session).await;
    session.set_auto_recorder().await.unwrap();
    let peer = session.legs.media_leg(&LegId::from("caller")).unwrap();
    let tap = peer.ingress_tap();
    let mut encoder = audio_codec::create_encoder(audio_codec::CodecType::PCMU);
    let addr = "127.0.0.1:12345".parse().unwrap();
    for seq in 0..10u16 {
        let ingress = RtpPacket::new(RtpHeader::new(0, seq, seq as u32 * 160, 1234),
            encoder.encode(&vec![8000; 160]).to_vec());
        let egress = RtpPacket::new(RtpHeader::new(0, seq, seq as u32 * 160, 5678),
            encoder.encode(&vec![-8000; 160]).to_vec());
        tap.on_ingress(&ingress, addr);
        tap.on_egress(&egress, addr);
    }
    session.finalize_recording_for_app_shutdown().await;
    let wav = std::fs::read(path).unwrap();
    let samples: Vec<i16> = wav[44..].chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    assert!(!samples.is_empty());
    let middle = samples.len() / 4 * 2;
    // External (egress, -8000) must be the LEFT channel.
    assert!(samples[middle] < -6000, "left must carry the external party");
    assert!(samples[middle + 1] > 6000, "right must carry the caller");
}

#[test]
fn recording_option_preserves_legacy_json_and_output_settings() {
    use crate::media::recorder::RecorderOption;
    let old = serde_json::json!({"recorderFile": "call.wav"});
    let option: RecorderOption = serde_json::from_value(old.clone()).unwrap();
    assert!(option.samplerate.is_none());
    assert!(option.ptime.is_none());
    assert!(option.stereo_swap.is_none());
    assert_eq!(serde_json::to_value(&option).unwrap(), old);
    let option: RecorderOption = serde_json::from_value(serde_json::json!({
        "recorderFile": "call.wav", "samplerate": 16000, "ptime": 20,
        "stereo_swap": false,
    })).unwrap();
    let roundtrip: RecorderOption = serde_json::from_value(
        serde_json::to_value(option).unwrap(),
    ).unwrap();
    assert_eq!(roundtrip.samplerate, Some(16000));
    assert_eq!(roundtrip.ptime, Some(20));
    assert_eq!(roundtrip.stereo_swap, Some(false));
}

/// `stereo_mode = "external_left"` (and its mirror `external_right`) resolves
/// the effective channel swap from the call shape: trunk/realm-derived
/// direction, inbound trunk context, originate (UAC) topology, and the legacy
/// `stereo_swap` override.
#[tokio::test]
async fn stereo_external_left_resolves_swap_per_call_shape() {
    use crate::call::{OutboundTrunkContext, TransactionCookie, TrunkContext};
    use crate::media::recorder::{RecorderOption, StereoChannelMode};

    async fn build_uas_session(
        direction: DialDirection,
        cookie: TransactionCookie,
        dialplan_extensions: Option<http::Extensions>,
    ) -> SipSession {
        let (server, _) = create_test_server().await;
        let request = create_test_request(
            rsipstack::sip::Method::Invite,
            "alice",
            None,
            "rustpbx.com",
            None,
        );
        let (tx, _) = create_transaction(request).await;
        let (state_tx, _state_rx) = mpsc::unbounded_channel();
        let server_dialog = server
            .dialog_layer
            .get_or_create_server_invite(&tx, state_tx, None, None)
            .expect("server dialog");
        let mut dialplan = Dialplan::new(
            "test-session".to_string(),
            create_test_request(
                rsipstack::sip::Method::Invite,
                "alice",
                None,
                "rustpbx.com",
                None,
            ),
            direction,
        );
        if let Some(extensions) = dialplan_extensions {
            dialplan.extensions = extensions;
        }
        let context = CallContext {
            session_id: "test-session".to_string(),
            dialplan: Arc::new(dialplan),
            cookie,
            start_time: Instant::now(),
            original_caller: "sip:alice@rustpbx.com".to_string(),
            original_callee: "sip:ivr@rustpbx.com".to_string(),
            max_forwards: 70,
            created_at: chrono::Utc::now().to_rfc3339(),
            metadata: None,
        };
        let use_media_proxy =
            SipSession::check_media_proxy(&context, &context.dialplan.media.proxy_mode);
        let (session, _handle, _cmd_rx) = SipSession::new(
            server,
            CancellationToken::new(),
            None,
            context,
            server_dialog,
            use_media_proxy,
        );
        session
    }

    async fn build_uac_session(direction: DialDirection) -> SipSession {
        let (server, _) = create_test_server().await;
        let request = create_test_request(
            rsipstack::sip::Method::Invite,
            "alice",
            None,
            "rustpbx.com",
            None,
        );
        let dialplan =
            Dialplan::new("test-session".to_string(), request, direction);
        let context = CallContext {
            session_id: "test-session".to_string(),
            dialplan: Arc::new(dialplan),
            cookie: TransactionCookie::default(),
            start_time: Instant::now(),
            original_caller: "sip:1001@rustpbx.com".to_string(),
            original_callee: "sip:+862155550100@trunk.example".to_string(),
            max_forwards: 70,
            created_at: chrono::Utc::now().to_rfc3339(),
            metadata: None,
        };
        let (session, _handle, _cmd_rx) =
            SipSession::new_uac(server, CancellationToken::new(), None, context, true);
        session
    }

    fn resolved_swap(session: &SipSession) -> bool {
        let mut option = RecorderOption::new("a.wav".into());
        option.stereo_mode = Some(StereoChannelMode::ExternalLeft);
        resolved_swap_with(session, option)
    }

    fn resolved_swap_with(session: &SipSession, option: RecorderOption) -> bool {
        let mut option = option;
        session.resolve_stereo_assignment(&mut option, None, None);
        option.stereo_swap.unwrap_or(false)
    }

    // Inbound (external caller → internal callee): caller leg already left.
    let session = build_uas_session(
        DialDirection::Inbound,
        TransactionCookie::default(),
        None,
    ).await;
    assert!(!resolved_swap(&session));

    // Extension-dialed outbound (internal caller → external callee): the
    // external party is on leg B → swap.
    let session = build_uas_session(
        DialDirection::Outbound,
        TransactionCookie::default(),
        None,
    ).await;
    assert!(resolved_swap(&session));

    // Internal-to-internal: indistinguishable → caller stays left.
    let session = build_uas_session(
        DialDirection::Internal,
        TransactionCookie::default(),
        None,
    ).await;
    assert!(!resolved_swap(&session));

    // Same-realm caller arriving from a trunk: the caller leg is the external
    // party even though direction says Outbound (realm lied).
    let cookie = TransactionCookie::default();
    cookie.insert_extension(TrunkContext {
        id: Some(1),
        name: "inbound-trunk".to_string(),
        did_numbers: vec![],
    });
    let session = build_uas_session(
        DialDirection::Outbound,
        cookie,
        None,
    ).await;
    assert!(!resolved_swap(&session));

    // Internal call forwarded out through a trunk: callee leg is external.
    let mut extensions = http::Extensions::new();
    extensions.insert(OutboundTrunkContext {
        id: Some(2),
        name: "outbound-trunk".to_string(),
        dest: None,
        tenant_id: None,
    });
    let session = build_uas_session(
        DialDirection::Internal,
        TransactionCookie::default(),
        Some(extensions),
    ).await;
    assert!(resolved_swap(&session));

    // RWI/CC originate: leg A is the dialed destination — external customer
    // sits on the left without a swap.
    let session = build_uac_session(DialDirection::Outbound).await;
    assert!(!resolved_swap(&session));

    // Deprecated stereo_swap is honoured only when no layer configures a
    // stereo mode — a configured mode supersedes it (including legacy true).
    let session = build_uas_session(
        DialDirection::Inbound,
        TransactionCookie::default(),
        None,
    ).await;
    let mut option = RecorderOption::new("a.wav".into());
    option.stereo_mode = Some(StereoChannelMode::ExternalLeft);
    option.stereo_swap = Some(true);
    assert!(!resolved_swap_with(&session, option));

    // Legacy stereo_swap still applies when no mode is configured anywhere.
    let session = build_uas_session(
        DialDirection::Inbound,
        TransactionCookie::default(),
        None,
    ).await;
    let mut option = RecorderOption::new("a.wav".into());
    option.stereo_swap = Some(true);
    assert!(resolved_swap_with(&session, option));

    // callee_left without any legacy swap flips the channels.
    let session = build_uas_session(
        DialDirection::Inbound,
        TransactionCookie::default(),
        None,
    ).await;
    let mut option = RecorderOption::new("a.wav".into());
    option.stereo_mode = Some(StereoChannelMode::CalleeLeft);
    assert!(resolved_swap_with(&session, option));

    // `external_right` is the mirror of `external_left`: it negates the
    // resolved external-party classification for every call shape.
    fn resolved_external_right(session: &SipSession) -> bool {
        let mut option = RecorderOption::new("a.wav".into());
        option.stereo_mode = Some(StereoChannelMode::ExternalRight);
        resolved_swap_with(session, option)
    }

    // Inbound (external caller → internal callee): external on the right, so
    // the caller leg swaps to the right.
    let session = build_uas_session(
        DialDirection::Inbound,
        TransactionCookie::default(),
        None,
    ).await;
    assert!(resolved_external_right(&session));

    // Extension-dialed outbound (internal caller → external callee): the
    // external callee already sits on the right → no swap.
    let session = build_uas_session(
        DialDirection::Outbound,
        TransactionCookie::default(),
        None,
    ).await;
    assert!(!resolved_external_right(&session));

    // Internal-to-internal: indistinguishable → caller-right fallback.
    let session = build_uas_session(
        DialDirection::Internal,
        TransactionCookie::default(),
        None,
    ).await;
    assert!(resolved_external_right(&session));

    // Trunk inbound caller under an Outbound realm: still external caller on
    // the right.
    let cookie = TransactionCookie::default();
    cookie.insert_extension(TrunkContext {
        id: Some(1),
        name: "inbound-trunk".to_string(),
        did_numbers: vec![],
    });
    let session = build_uas_session(
        DialDirection::Outbound,
        cookie,
        None,
    ).await;
    assert!(resolved_external_right(&session));

    // RWI/CC originate: the external customer rides leg A → swap to the right.
    let session = build_uac_session(DialDirection::Outbound).await;
    assert!(resolved_external_right(&session));
}

/// The trunk black-hole regression: a connected bridge whose legs receive
/// ZERO inbound RTP (firewall dropping the peer→PBX UDP direction, or an
/// answer SDP advertising an address the peer cannot reach) must surface
/// `proxy.media_stalled` mid-call — periodic `media_health` trace entries +
/// one `ReportCallError` per silent leg — instead of the problem only being
/// discoverable at hangup (`leg_media_incomplete`) or by grepping logs.
#[tokio::test]
async fn media_stalled_fires_when_connected_leg_receives_nothing() {
    let dialplan =
        build_dialplan_with_mode(MediaProxyMode::Auto).with_application("ivr".to_string(), None, true);
    let (mut session, _handle, mut cmd_rx) = build_session_with_cmd_rx(dialplan).await;
    // Negotiate each leg with a separate, stopped endpoint. Connecting the
    // bridge legs to each other can circulate startup RTP indefinitely, so
    // that fixture does not represent a peer that sends no inbound RTP.
    use crate::media::leg::{LegConfig, LegInner};
    use crate::media::media_bridge::{LegSide, MediaBridge};
    let mut mb = MediaBridge::new("media-stalled-test");
    for (side, name) in [(LegSide::A, "caller"), (LegSide::B, "callee")] {
        let local = LegInner::new(name, &LegConfig::rtp_pcmu(), None).unwrap();
        let remote = LegInner::new(format!("remote-{name}"), &LegConfig::rtp_pcmu(), None)
            .unwrap();
        let offer = local.create_offer().await.unwrap();
        let answer = remote.answer(&offer).await.unwrap();
        local.apply_remote_sdp(&answer, rustrtc::SdpType::Answer).await.unwrap();
        remote.stop();
        mb.replace_leg(side, local).await;
    }
    mb.accept(crate::media::media_bridge::LegSide::A).await;
    mb.accept(crate::media::media_bridge::LegSide::B).await;
    assert!(mb.is_bridged(), "route active before arming the monitor");
    for (id, side) in [("caller", "caller"), ("callee", "callee")] {
        let id = LegId::from(id);
        session
            .legs
            .set_media_leg(&id, mb.leg_for_id(&crate::media::leg_id::LegId::from(side)).unwrap());
        session.update_leg_state(&id, LegState::Connected);
    }
    session.media.bridge = Some(mb);

    // stall_detect_secs = Some(1): the first sampler snapshot (5s tick)
    // already exceeds the window, and no RTP flows in unit context — both
    // legs must be flagged stalled.
    session.media.bridge.as_ref().unwrap().spawn_health_monitor(
        Some(1),
        Some(5),
        SipSession::forward_media_health_event(
            session.cmd_tx.clone(),
            "media-stalled-test".to_string(),
        ),
    );

    let mut seen_stall = false;
    let mut seen_health_trace = false;
    for _ in 0..8 {
        let cmd = tokio::time::timeout(std::time::Duration::from_secs(15), cmd_rx.recv())
            .await
            .expect("health monitor should emit commands")
            .expect("session command channel must stay open");
        match &cmd {
            CallCommand::Trace { event } => {
                assert_eq!(
                    event.kind,
                    crate::call_errors::TraceKind::MediaHealth,
                    "periodic trace entries are media_health snapshots"
                );
                seen_health_trace = true;
            }
            CallCommand::ReportCallError { code, detail, .. } => {
                assert_eq!(code.as_str(), "proxy.media_stalled");
                assert!(detail.is_some(), "stall carries the health snapshot");
                seen_stall = true;
            }
            other => panic!("unexpected command from health monitor: {other:?}"),
        }
        let result = session.execute_command(cmd, None).await;
        assert!(result.success, "health commands must execute cleanly");
        if seen_stall && seen_health_trace {
            break;
        }
    }
    let health = session.meta.trace.iter()
        .find(|event| event.kind == crate::call_errors::TraceKind::MediaHealth)
        .expect("health sample reaches persistent trace metadata");
    let detail = health.detail.as_ref().unwrap();
    assert_eq!(detail["relay_mode"], true);
    let legs = detail["legs"].as_array().unwrap();
    assert_eq!(legs.len(), 2);
    for leg in legs {
        assert!(matches!(leg["leg_id"].as_str(), Some("caller" | "callee")));
        assert_eq!(leg["transport_rx_packets"], 0, "silent peers must send no RTP");
        assert_eq!(leg["egress_mode"], "direct_rtp_forwarding");
        assert!(leg.get("volume_egress").is_none(), "disabled or direct media has no PCM volume");
    }
    assert!(seen_health_trace, "periodic media_health trace entry expected");
    assert!(seen_stall, "proxy.media_stalled call_error expected for silent legs");
    assert!(
        session
            .meta
            .trace
            .iter()
            .any(|e| e.code.as_deref() == Some("proxy.media_stalled")),
        "stall must be recorded in the call trace"
    );
}

/// The leg-level stall watcher reaches the CDR/RWI error path as
/// `proxy.ingress_stalled` — exactly ONCE per leg — when media stops after
/// flowing, and stays silent for resume edges. This is the mid-call
/// counterpart of `proxy.media_stalled` (lifetime RX == 0): the watcher
/// only arms after the leg HAS received media, so the two can never
/// double-report. Lives on the leg itself, so it covers the pre-bridge
/// IVR/queue phase the bridge health monitor cannot see.
#[tokio::test]
async fn ingress_stalled_fires_once_per_leg_when_media_stops_after_flowing() {
    let dialplan =
        build_dialplan_with_mode(MediaProxyMode::Auto).with_application("ivr".to_string(), None, true);
    let (mut session, _handle, mut cmd_rx) = build_session_with_cmd_rx(dialplan).await;

    // Real caller leg with a 1s stall threshold + a loopback phone feeding
    // it RTP (quality stats on so the stall event carries packet anchors).
    let mut leg_cfg = crate::media::leg::LegConfig::rtp_pcmu();
    leg_cfg.ingress_stall_warn_secs = 1;
    leg_cfg.quality_stats.enabled = true;
    let caller = crate::media::leg::LegInner::new("caller", &leg_cfg, None).unwrap();
    let phone = crate::media::leg::LegInner::new("phone", &leg_cfg, None).unwrap();
    let offer = caller.create_offer().await.unwrap();
    let answer = phone.answer(&offer).await.unwrap();
    caller
        .apply_remote_sdp(&answer, rustrtc::SdpType::Answer)
        .await
        .unwrap();
    caller.accept();
    phone.accept();
    session
        .legs
        .set_media_leg(&LegId::from("caller"), caller.clone());
    phone
        .play_media(
            Box::new(
                crate::media::audio_source::ToneAudioSource::new(
                    440,
                    std::time::Duration::from_secs(30),
                    8000,
                )
                .unwrap(),
            ),
            true,
        )
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while caller.pc().received_rtp_packets() < 20 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "caller never received media"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // The forwarder must arm exactly once (a second call is a no-op — the
    // leg owns the guard, so reconnect-time re-spawns cannot double-report).
    assert!(session.spawn_leg_ingress_stall_forwarder(&LegId::from("caller")).is_some());
    assert!(
        session.spawn_leg_ingress_stall_forwarder(&LegId::from("caller")).is_none(),
        "second forwarder arming for the same leg must be a no-op"
    );

    // Phone drops off the wire → the watcher's 1s window completes → the
    // forwarder reports `proxy.ingress_stalled` with the leg's stall facts.
    phone.stop();
    let mut seen = false;
    for _ in 0..3 {
        let cmd = tokio::time::timeout(std::time::Duration::from_secs(10), cmd_rx.recv())
            .await
            .expect("ingress stall should surface within the threshold + slack")
            .expect("session command channel must stay open");
        match &cmd {
            CallCommand::ReportCallError { code, detail, .. } => {
                assert_eq!(code.as_str(), "proxy.ingress_stalled");
                let detail = detail.as_ref().expect("stall carries the watcher facts");
                assert_eq!(detail["leg_id"], "caller");
                assert_eq!(detail["kind"], "stalled");
                let accepted = detail["lifetime_accepted"].as_u64().unwrap();
                assert!(accepted >= 20);
                assert_eq!(
                    detail["tap_ingress"].as_u64(),
                    Some(accepted),
                    "pipeline consumed every wire packet"
                );
                assert!(detail["last_seq"].is_u64() || detail["last_seq"].is_null());
                seen = true;
            }
            other => panic!("unexpected command: {other:?}"),
        }
        let result = session.execute_command(cmd, None).await;
        assert!(result.success, "ingress stall report must execute cleanly");
        break;
    }
    assert!(seen, "proxy.ingress_stalled call_error expected");

    // Media returns → a resumed edge exists on the leg's channel, but the
    // forwarder stays quiet (once per leg) and a SECOND stall never
    // produces another ReportCallError.
    caller
        .pc()
        .get_transceivers()
        .into_iter()
        .find(|t| t.kind() == rustrtc::MediaKind::Audio)
        .and_then(|t| t.sender())
        .and_then(|s| s.transport())
        .expect("audio transport")
        .feed_packet(
            bytes::Bytes::from({
                let mut b = vec![0x80u8, 0];
                b.extend_from_slice(&1u16.to_be_bytes());
                b.extend_from_slice(&160u32.to_be_bytes());
                b.extend_from_slice(&999u32.to_be_bytes());
                b.extend_from_slice(&[0u8; 160]);
                b
            }),
            "127.0.0.1:5000".parse().unwrap(),
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    let drained = tokio::time::timeout(std::time::Duration::from_millis(1500), async {
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let CallCommand::ReportCallError { code, .. } = &cmd {
                panic!("unexpected second report: {code}");
            }
        }
    })
    .await;
    assert!(drained.is_ok(), "no second ReportCallError may appear");
}

/// Installing the process-wide runtime is irreversible; use the same test
/// executable as a subprocess so other SIP tests keep their ambient runtime.
#[test]
fn media_legs_forward_on_the_configured_runtime() {
    const CHILD: &str = "RUSTPBX_RUNTIME_ISOLATION_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(std::thread::current().name().unwrap())
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(result.success());
        return;
    }
    let runtime = |name| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_stack_size(8 * 1024 * 1024)
            .thread_name(name)
            .enable_all()
            .build()
            .unwrap()
    };
    let media = runtime("media-wire-test");
    let sip = runtime("sip-wire-test");
    crate::utils::set_media_runtime(media.handle().clone());
    sip.block_on(sip.spawn(async {
        use crate::media::media_bridge::{LegSide, MediaBridge};
        use rustrtc::peer_connection::RtpObserver;
        use rustrtc::rtp::{RtpHeader, RtpPacket};
        use tokio::time::{Duration, timeout};

        struct Observe {
            stage: &'static str,
            ingress: bool,
            blocked_sip: Option<std::sync::mpsc::SyncSender<u8>>,
            tx: mpsc::UnboundedSender<(&'static str, String)>,
        }
        impl Observe {
            fn note(&self, packet: &RtpPacket, ingress: bool) {
                if ingress
                    && (packet.payload.as_ref() == [0xa4; 160]
                        || packet.payload.as_ref() == [0xa5; 160])
                    && let Some(done) = &self.blocked_sip
                {
                    let _ = done.try_send(packet.payload[0]);
                }
                if self.ingress == ingress && packet.payload.as_ref() == [0xa3; 160] {
                    self.tx
                        .send((
                            self.stage,
                            std::thread::current().name().unwrap().to_owned(),
                        ))
                        .ok();
                }
            }
        }
        impl RtpObserver for Observe {
            fn on_ingress(&self, p: &RtpPacket, _: std::net::SocketAddr) {
                self.note(p, true)
            }
            fn on_egress(&self, p: &RtpPacket, _: std::net::SocketAddr) {
                self.note(p, false)
            }
        }

        let mut bridge = MediaBridge::new("runtime-isolation-wire");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (stall_tx, stall_rx) = std::sync::mpsc::sync_channel(1);
        let mut peers = Vec::new();
        let mut sessions = Vec::new();
        for side in [LegSide::A, LegSide::B] {
            let mut session = build_session(build_dialplan_with_mode(MediaProxyMode::Auto)).await;
            let codec = crate::media::negotiate::MediaNegotiator::codec_info_for_type(
                audio_codec::CodecType::PCMU,
            );
            let offer = session
                .prepare_originate_caller_leg(vec![codec.clone()])
                .await
                .unwrap();
            let leg = session.legs.media_leg(&LegId::from("caller")).unwrap();
            let peer = crate::media::RtpTrackBuilder::new(format!("runtime-refer-{side:?}"))
                .with_codec_info(vec![codec])
                .build();
            let answer = peer
                .handshake(offer, rustrtc::SdpType::Answer)
                .await
                .unwrap();
            leg.apply_remote_sdp(&answer, rustrtc::SdpType::Answer)
                .await
                .unwrap();
            let pc = peer.get_peer_connection().await.unwrap();
            pc.wait_for_connected().await.unwrap();
            leg.pc().wait_for_connected().await.unwrap();
            leg.pc().add_observer(Arc::new(Observe {
                stage: if side == LegSide::A {
                    "A socket ingress"
                } else {
                    "B rewrite egress"
                },
                ingress: side == LegSide::A,
                blocked_sip: None,
                tx: tx.clone(),
            }));
            if side == LegSide::B {
                pc.add_observer(Arc::new(Observe {
                    stage: "REFER socket ingress",
                    ingress: true,
                    blocked_sip: Some(stall_tx.clone()),
                    tx: tx.clone(),
                }));
            }
            bridge.replace_leg(side, leg).await;
            peers.push((peer, pc));
            sessions.push(session);
        }
        bridge.accept(LegSide::A).await;
        bridge.accept(LegSide::B).await;
        assert!(bridge.leg(LegSide::A).unwrap().egress_is_relay());
        let sender = peers[0].1.get_transceivers()[0].sender().unwrap();
        let mut seen = std::collections::BTreeMap::new();
        timeout(Duration::from_secs(3), async {
            let mut seq = 0u16;
            while seen.len() != 3 {
                peers[0]
                    .1
                    .send_raw_rtp(RtpPacket::new(
                        RtpHeader::new(0, seq, u32::from(seq) * 160, sender.ssrc()),
                        vec![0xa3; 160],
                    ))
                    .await
                    .unwrap();
                seq += 1;
                tokio::time::sleep(Duration::from_millis(10)).await;
                while let Ok((which, worker)) = rx.try_recv() {
                    seen.insert(which, worker);
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing wire observations: {seen:?}"));
        eprintln!("received RTP on {seen:?}");
        assert!(
            seen.values().all(|worker| worker == "media-wire-test"),
            "{seen:?}"
        );
        // Hold the only SIP worker while a new packet goes over both UDP
        // sockets. A socket driven by the SIP reactor also fails this test.
        peers[0]
            .1
            .send_raw_rtp(RtpPacket::new(
                RtpHeader::new(0, 6, 960, sender.ssrc()),
                vec![0xa4; 160],
            ))
            .await
            .unwrap();
        assert_eq!(
            stall_rx
                .recv_timeout(Duration::from_millis(500))
                .expect("forwarding must continue while the SIP worker is blocked"),
            0xa4
        );
        // Exercise the paced sender as well as the inline relay. The encoded
        // frame must be pulled, packetized and delivered with SIP still busy.
        let (inject, input) = mpsc::channel(1);
        bridge
            .leg(LegSide::B)
            .unwrap()
            .set_egress_source(crate::media::egress::EgressSource::Inject {
                rx: parking_lot::Mutex::new(input),
            })
            .await
            .unwrap();
        inject
            .try_send(rustrtc::media::MediaSample::Audio(
                rustrtc::media::AudioFrame {
                    data: vec![0xa5; 160].into(),
                    payload_type: Some(0),
                    clock_rate: 8000,
                    ..Default::default()
                },
            ))
            .unwrap();
        assert_eq!(
            stall_rx
                .recv_timeout(Duration::from_millis(500))
                .expect("paced RTP must continue while the SIP worker is blocked"),
            0xa5
        );
        bridge.close();
        for (peer, _) in peers {
            peer.stop().await;
        }
    }))
    .unwrap();
}

/// Regression (field 2026-12-09, call u9au4ifmda8ponobmn1l): concurrent
/// hangup paths must never re-queue a dialog whose BYE has already been
/// sent. The RTP-inactivity watchdog fired first and the drain sent BYE
/// (CSeq 6) to the callee; the remote's own BYE arrived mid-teardown and
/// the second hangup path re-queued the same dialog, so the drain emitted
/// a second BYE with a fresh CSeq (CSeq 7) — the remote processed the pair
/// out of order and answered CSeq 6 with `481 Call/Transaction Does Not
/// Exist` (visible on the AI leg's sipflow as a red 481 row).
#[tokio::test]
async fn concurrent_hangup_never_requeues_a_bye_sent_dialog() {
    use crate::call::domain::HangupCommand;
    use std::collections::HashSet;

    let mut session = build_session(build_dialplan_with_mode(MediaProxyMode::Bypass)).await;
    session.bridge.active = true;
    let caller_dialog_id = session.caller_dialog_id();

    // Path 1: the RTP-inactivity watchdog (first hangup path).
    let result = session
        .execute_command(CallCommand::Hangup(HangupCommand::all(None, None)), None)
        .await;
    assert!(result.success, "first hangup must succeed");
    assert!(
        session.pending_hangup.contains(&caller_dialog_id),
        "first hangup must queue the caller dialog for BYE"
    );

    // Main-loop drain: the BYE goes on the wire — mark it as sent.
    let drained: HashSet<_> = session.pending_hangup.drain().collect();
    assert!(drained.contains(&caller_dialog_id));
    for d in &drained {
        session.bye_sent.insert(d.clone());
    }

    // Path 2: the remote's own BYE arrives mid-teardown — a second hangup
    // path with the same cascade.
    let result2 = session
        .execute_command(CallCommand::Hangup(HangupCommand::all(None, None)), None)
        .await;
    assert!(result2.success, "concurrent hangup must not error");

    // Invariant: a BYE-sent dialog may never be re-queued for a second BYE.
    for d in &session.pending_hangup {
        assert!(
            !session.bye_sent.contains(d),
            "dialog {d:?} re-queued after its BYE was already sent (would draw a 481)"
        );
    }
}

/// Regression (field 2026-12-09): after a fast-path relay arm failure the
/// session used to stay "connected" but silent until the generic RTP
/// watchdog (~70 s) — the caller heard nothing while the AI leg kept the
/// call alive. Now handling `RelayArmFailure` arms a shortened 30 s
/// inactivity watchdog, so a media-less call hangs up with the standard
/// `rtpTimeout` semantics in half the time.
#[tokio::test]
async fn relay_arm_failure_arms_short_media_watchdog() {
    use crate::media::leg::{LegConfig, LegInner};
    use crate::media::media_bridge::MediaBridge;

    let dialplan =
        build_dialplan_with_mode(MediaProxyMode::Auto).with_application("ivr".to_string(), None, true);
    let (mut session, _handle, mut cmd_rx) = build_session_with_cmd_rx(dialplan).await;

    // Two negotiated-but-stopped legs: no RTP will ever flow, which is the
    // exact field condition (browser with only private host candidates).
    let mut mb = MediaBridge::new("relay-arm-grace-test");
    for (side, name) in [(crate::media::media_bridge::LegSide::A, "caller"),
                         (crate::media::media_bridge::LegSide::B, "callee")] {
        let local = LegInner::new(name, &LegConfig::rtp_pcmu(), None).unwrap();
        let remote = LegInner::new(format!("remote-{name}"), &LegConfig::rtp_pcmu(), None).unwrap();
        let offer = local.create_offer().await.unwrap();
        let answer = remote.answer(&offer).await.unwrap();
        local.apply_remote_sdp(&answer, rustrtc::SdpType::Answer).await.unwrap();
        remote.stop();
        mb.replace_leg(side, local).await;
    }
    mb.accept(crate::media::media_bridge::LegSide::A).await;
    mb.accept(crate::media::media_bridge::LegSide::B).await;
    for (id, side) in [("caller", crate::media::media_bridge::LegSide::A),
                       ("callee", crate::media::media_bridge::LegSide::B)] {
        let id = LegId::from(id);
        let media_leg_id = if side == crate::media::media_bridge::LegSide::A {
            crate::media::leg_id::LegId::from("caller")
        } else {
            crate::media::leg_id::LegId::from("callee")
        };
        session
            .legs
            .set_media_leg(&id, mb.leg_for_id(&media_leg_id).unwrap());
        session.update_leg_state(&id, LegState::Connected);
    }
    session.media.bridge = Some(mb);
    session.update_leg_state(&LegId::from("caller"), LegState::Connected);
    session.update_leg_state(&LegId::from("callee"), LegState::Connected);

    let result = session
        .execute_command(CallCommand::RelayArmFailure, None)
        .await;
    assert!(result.success, "RelayArmFailure must handle cleanly");
    assert!(session.meta.relay_arm_failure_handled, "transcode latch set");
    assert!(
        session.meta.relay_arm_grace_armed,
        "the 30 s media grace watchdog must be armed on arm failure"
    );

    // The watchdog fires within its 30 s grace (+tick slack) and tears the
    // session down with rtpTimeout semantics.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
    let mut hangup_seen = false;
    while std::time::Instant::now() < deadline {
        let cmd = match tokio::time::timeout(
            std::time::Duration::from_secs(35),
            cmd_rx.recv(),
        ).await {
            Ok(Some(cmd)) => cmd,
            _ => break,
        };
        if let CallCommand::Hangup(_) = &cmd {
            hangup_seen = true;
            let result = session.execute_command(cmd, None).await;
            assert!(result.success);
            break;
        }
        let _ = session.execute_command(cmd, None).await;
    }
    assert!(hangup_seen, "30 s grace watchdog must send a Hangup for the silent legs");
    assert!(
        session.meta.hangup_reason
            == Some(crate::callrecord::CallRecordHangupReason::RtpTimeout)
            || session.meta.rtp_timeout_fired,
        "hangup must carry rtpTimeout semantics, got {:?}",
        session.meta.hangup_reason
    );
}
