//! Vendor repro 2026-12-22 (inbound statistics, root `talk_secs = 0`):
//! a plain INBOUND call routed to a step IVR whose step is a `voip_bridge`
//! hop (bridge to an external app endpoint, then `return_app` back to the
//! IVR) must NOT mark the call as transferred.
//!
//! Defect: the `TransferTarget::Bridge` branch stamped the sticky
//! `transferred` flag BEFORE any human ever answered. Downstream, the CC
//! hook's re-entry arm (`queue + transferred + agent`) then treated the
//! FIRST queue answer as a post-transfer re-entry: the answer was stamped
//! into `ReentryAnswerSessions`, a phantom receiver row was written, and
//! the root row's talk window (`takeover − first answer`) collapsed to
//! zero because the takeover stamp WAS the first answer.
//!
//! Contract: an IVR Bridge hop swaps the caller's media to an app endpoint
//! and returns — nobody leaves the call. No session-hook callback of this
//! call may ever observe `transferred == true`. The bridge itself must
//! still run and the step tree must still continue after it closes.

use anyhow::Result;
use futures::StreamExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::sleep;

use rustpbx::config::ProxyConfig;
use rustpbx::proxy::proxy_call::session_hooks::{CallSessionContext, CallSessionHook};
use rustpbx::proxy::routing::{MatchConditions, RouteAction, RouteRule};

use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::test_ua::{TestUa, TestUaConfig, TestUaEvent, create_test_sdp};

const IVR_NAME: &str = "bridge-not-transfer-ivr";
const IVR_NUMBER: &str = "8890";
const BRIDGE_HOLD_MS: u64 = 1200;

/// Records `(callback, ctx.transferred)` for EVERY hook callback the call
/// produces, so the assertion can name the offending callback on failure.
#[derive(Clone)]
struct TransferFlagRecorder {
    seen: Arc<Mutex<Vec<(&'static str, bool)>>>,
}

impl TransferFlagRecorder {
    fn record(&self, callback: &'static str, ctx: &CallSessionContext) {
        self.seen
            .lock()
            .unwrap()
            .push((callback, ctx.transferred));
    }
}

#[async_trait::async_trait]
impl CallSessionHook for TransferFlagRecorder {
    async fn on_call_ringing(&self, ctx: &CallSessionContext, _early_media: bool) {
        self.record("ringing", ctx);
    }

    async fn on_call_connected(&self, ctx: &CallSessionContext) {
        self.record("connected", ctx);
    }

    async fn on_call_held(&self, ctx: &CallSessionContext, _leg_id: &str) {
        self.record("held", ctx);
    }

    async fn on_call_unheld(&self, ctx: &CallSessionContext, _leg_id: &str) {
        self.record("unheld", ctx);
    }

    async fn on_call_ended(
        &self,
        ctx: &CallSessionContext,
        _reason: Option<&rustpbx::callrecord::CallRecordHangupReason>,
        _duration_secs: u64,
    ) {
        self.record("ended", ctx);
    }
}

// ── step provider mock ────────────────────────────────────────────────────

struct StepProviderMock {
    url: String,
    requests: Arc<Mutex<usize>>,
}

impl StepProviderMock {
    fn request_count(&self) -> usize {
        *self.requests.lock().unwrap()
    }
}

async fn start_step_provider(script: Vec<serde_json::Value>) -> StepProviderMock {
    let idx = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(0usize));
    let script = Arc::new(script);

    let idx_step = idx.clone();
    let script_step = script.clone();
    let requests_step = requests.clone();
    let app = axum::Router::new()
        .route(
            "/ivr/step",
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let idx = idx_step.clone();
                let script = script_step.clone();
                let requests = requests_step.clone();
                async move {
                    *requests.lock().unwrap() += 1;
                    let _ = body;
                    let i = idx.fetch_add(1, Ordering::SeqCst);
                    let action = script
                        .get(i)
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({"type": "hangup"}));
                    axum::Json(action)
                }
            }),
        )
        .route(
            "/ivr/step/start",
            axum::routing::post(|| async { axum::Json(serde_json::json!({"status": "ok"})) }),
        )
        .route(
            "/ivr/step/end",
            axum::routing::post(|| async { axum::Json(serde_json::json!({"status": "ok"})) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    StepProviderMock {
        url: format!("http://127.0.0.1:{port}/ivr/step"),
        requests,
    }
}

// ── WS bridge mock (holds the bridge open, then closes it) ────────────────

async fn start_ws_bridge(hold_ms: u64) -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let conns = Arc::new(AtomicUsize::new(0));
    let c = conns.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            c.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                    let _ = tokio::time::timeout(Duration::from_millis(hold_ms), async {
                        while let Some(Ok(_)) = ws.next().await {}
                    })
                    .await;
                    let _ = ws.close(None).await;
                }
            });
        }
    });
    (port, conns)
}

// ── harness ───────────────────────────────────────────────────────────────

fn step_ivr_toml(provider_url: &str) -> String {
    format!(
        r#"[ivr]
name = "{IVR_NAME}"
ivr_mode = "step"

[ivr.provider]
url = "{provider_url}"
max_retries = 2
retry_delay_ms = 200
timeout_secs = 5
"#
    )
}

async fn start_harness(
    ivr_dir: &Path,
    ivr_file: &Path,
    recorder: TransferFlagRecorder,
) -> Result<E2eTestServer> {
    let mut proxy_config = ProxyConfig {
        addr: "127.0.0.1".to_string(),
        udp_port: Some(0),
        modules: Some(vec![
            "auth".to_string(),
            "registrar".to_string(),
            "call".to_string(),
        ]),
        ..Default::default()
    };
    proxy_config.ensure_user = Some(false);
    proxy_config.enable_latching = false;
    // Anchored media — the voip_bridge needs a per-leg media object to play
    // into; a direct-relay harness creates none.
    proxy_config.media_proxy = rustpbx::config::MediaProxyMode::All;
    proxy_config.ivr_dir = Some(ivr_dir.to_string_lossy().to_string());
    proxy_config.routes = Some(vec![RouteRule {
        name: "route_to_bridge_ivr".to_string(),
        priority: 10,
        match_conditions: MatchConditions {
            to_user: Some(IVR_NUMBER.to_string()),
            ..Default::default()
        },
        action: RouteAction {
            app: Some("ivr".to_string()),
            app_params: Some(serde_json::json!({
                "file": ivr_file.to_string_lossy(),
            })),
            ..Default::default()
        },
        ..Default::default()
    }]);

    let users = vec![rustpbx::call::user::SipUser {
        id: 1,
        username: "alice".to_string(),
        password: Some("password".to_string()),
        enabled: true,
        realm: Some("127.0.0.1".to_string()),
        ..Default::default()
    }];

    E2eTestServer::start_with_inject(
        proxy_config,
        E2eTestServerInject {
            users,
            session_hook: Some(Arc::new(recorder)),
            ..Default::default()
        },
    )
    .await
}

async fn make_registered_ua(server: &E2eTestServer, username: &str) -> Result<TestUa> {
    let port = portpicker::pick_unused_port().unwrap_or(28400);
    let mut ua = TestUa::new(TestUaConfig {
        webrtc: false,
        username: username.to_string(),
        password: "password".to_string(),
        realm: "127.0.0.1".to_string(),
        local_port: port,
        proxy_addr: server.proxy_addr,
    });
    ua.start().await?;
    ua.register().await?;
    sleep(Duration::from_millis(300)).await;
    Ok(ua)
}

#[tokio::test]
async fn ivr_bridge_hop_must_not_mark_the_call_transferred() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();

    // ── script: announcement bridge (returns to the IVR) -> hangup ────
    let (ws_port, ws_conns) = start_ws_bridge(BRIDGE_HOLD_MS).await;
    let step0 = serde_json::json!({
        "type": "voip_bridge",
        "create_room_uri": format!("ws://127.0.0.1:{ws_port}/tts"),
        "return_app": "ivr",
        "return_target": IVR_NAME,
        "timeout_ms": 60000,
    });
    let step1 = serde_json::json!({"type": "hangup"});
    let provider = start_step_provider(vec![step0, step1]).await;

    let ivr_dir = std::env::temp_dir().join(format!(
        "bridge-not-transfer-{}",
        portpicker::pick_unused_port().unwrap_or(43200)
    ));
    std::fs::create_dir_all(&ivr_dir)?;
    let ivr_file = ivr_dir.join(format!("{IVR_NAME}.toml"));
    std::fs::write(&ivr_file, step_ivr_toml(&provider.url))?;

    let recorder = TransferFlagRecorder {
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let server = start_harness(&ivr_dir, &ivr_file, recorder.clone()).await?;
    let alice = make_registered_ua(&server, "alice").await?;
    let sdp = create_test_sdp(
        "127.0.0.1",
        portpicker::pick_unused_port().unwrap_or(30500),
        false,
    );

    // ── plain inbound call into the IVR (no transfer of any kind) ─────
    let dial = rustpbx::utils::spawn({
        let a = alice.clone();
        let sdp = sdp.clone();
        async move { a.make_call(IVR_NUMBER, Some(sdp)).await.unwrap() }
    });
    let _alice_dialog = dial.await.expect("inbound ivr dial must complete");

    // The announcement bridge must be entered — positive control that the
    // Bridge branch actually executed (the flag assertion below is only
    // meaningful if the hop really happened).
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while ws_conns.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
        sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        ws_conns.load(Ordering::SeqCst),
        1,
        "the ivr bridge must connect"
    );

    // ── wait for the bridge close, then for the resumed step ─────────
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while provider.request_count() < 2 && std::time::Instant::now() < deadline {
        sleep(Duration::from_millis(100)).await;
    }
    assert!(
        provider.request_count() >= 2,
        "the step tree must CONTINUE after the bridge closes; got {} request(s)",
        provider.request_count()
    );

    // ── the call ends via the resumed tree's hangup step ─────────────
    let mut terminated = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    while !terminated && std::time::Instant::now() < deadline {
        for event in alice.process_dialog_events().await? {
            if matches!(event, TestUaEvent::CallTerminated(_)) {
                terminated = true;
            }
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert!(
        terminated,
        "the caller must be released by the resumed tree's hangup step"
    );

    // ── the contract: a Bridge hop is NOT a transfer ─────────────────
    let seen = recorder.seen.lock().unwrap().clone();
    assert!(
        !seen.is_empty(),
        "the call must produce at least one hook callback"
    );
    let offenders: Vec<_> = seen.iter().filter(|(_, t)| *t).collect();
    assert!(
        offenders.is_empty(),
        "an IVR Bridge hop must never mark the call transferred; \
         callbacks that saw transferred=true: {offenders:?} (all: {seen:?})"
    );

    server.stop();
    Ok(())
}
