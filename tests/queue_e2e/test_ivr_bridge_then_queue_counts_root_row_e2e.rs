//! Vendor repro 2026-12-22 (root `talk_secs = 0`), FULL-SHAPE counting
//! contract: `caller → step-IVR → voip_bridge hop → return IVR → queue →
//! agent answers → caller hangs up`.
//!
//! The bridge hop must NOT mark the call transferred (producer side pinned
//! by `step_ivr_trace_e2e::test_ivr_bridge_is_not_a_transfer_e2e`); the
//! counting contract asserted here, end to end on real `cc_calls` rows:
//!
//! 1. EXACTLY ONE statistics row for the logical call — the ROOT row. No
//!    phantom `{root}-{agent}-{tag}` receiver row: the bridge happened
//!    before any human answered, so the first answer is NOT a re-entry.
//! 2. The root row is attributed to the ANSWERER: `status = answered`,
//!    `direction = inbound`, `talk_time_secs >= 1` (the answer→end window —
//!    NOT truncated to 0 by its own answer being mistaken for a takeover).
//! 3. The agent's personal counters count the call exactly ONCE via the
//!    root row (`today_call_metrics`: total 1 / inbound 1 / talk = root).
//!
//! Before the fix this shape produced root talk_secs = 0 plus a phantom
//! child row that carried all personal talk time (vendor: three consecutive
//! answered root rows at 0, stats counting only via the phantom rows).

use anyhow::{Result, anyhow};
use rustpbx::addons::cc::acd::{AcdConfig, AcdEngine};
use rustpbx::addons::cc::agent::AgentRegistry as CcAgentRegistry;
use rustpbx::addons::cc::agent_registry_adapter::CcAgentRegistryAdapter;
use rustpbx::addons::cc::cc_call_session_hook::CcCallSessionHook;
use rustpbx::addons::cc::metrics::MetricsCollector;
use rustpbx::addons::cc::skill_group::CreateSkillGroupRequest;
use rustpbx::call::user::SipUser;
use rustpbx::config::{LocatorWebhookConfig, ProxyConfig};
use rustpbx::proxy::routing::{
    MatchConditions, QueueDialMode, RouteAction, RouteQueueConfig, RouteQueueStrategyConfig,
    RouteQueueTargetConfig, RouteRule,
};
use rustpbx::rwi::{RwiGateway, RwiGatewayRef, webhook::start_rwi_webhook_handler};
use sea_orm::Database;
use sea_orm_migration::MigratorTrait;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::time::sleep;

use futures::StreamExt;
use std::sync::atomic::AtomicBool;

use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::test_ua::{
    TestUa, TestUaConfig, TestUaEvent, create_test_sdp, create_test_sdp_answer,
};
use crate::common::webhook_capture::WebhookCapture;

const IVR_NUMBER: &str = "9210";
const IVR_NAME: &str = "bridge-counts-ivr";
const QUEUE_NAME: &str = "bridge_counts_q";
const SKILL_GROUP: &str = "sg_bridge_counts";
const AGENT: &str = "bob";
const CALLER: &str = "caller";
const TALK_SECS: u64 = 2;
/// How long the WS bridge mock holds the bridge open before closing it
/// (the "announcement finished" edge that returns the caller to the IVR).
const BRIDGE_HOLD_MS: u64 = 1200;

const WEBHOOK_EVENTS: &[&str] = &[
    "call_created",
    "call_ringing",
    "call_answered",
    "call_hangup",
    "queue_joined",
    "queue_agent_offered",
    "queue_agent_connected",
    "queue_left",
    "ivr_node_entered",
    "ivr_node_exited",
];

// ── step provider mock ────────────────────────────────────────────────────

struct StepProviderMock {
    url: String,
    requests: Arc<AtomicUsize>,
}

impl StepProviderMock {
    fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

async fn start_step_provider(script: Vec<serde_json::Value>) -> StepProviderMock {
    let idx = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let script = Arc::new(script);

    let idx_step = idx.clone();
    let script_step = script.clone();
    let requests_step = requests.clone();
    let app = axum::Router::new()
        .route(
            "/ivr/step",
            axum::routing::post(move |axum::Json(_body): axum::Json<serde_json::Value>| {
                let idx = idx_step.clone();
                let script = script_step.clone();
                let requests = requests_step.clone();
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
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

struct BridgeCountsHarness {
    server: E2eTestServer,
    db: sea_orm::DatabaseConnection,
    _ivr_dir: tempfile::TempDir,
}

async fn start_harness(
    capture: &WebhookCapture,
    provider_url: &str,
) -> Result<BridgeCountsHarness> {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    rustpbx::addons::cc::migration::Migrator::up(&db, None)
        .await
        .unwrap();

    rustpbx::addons::cc::skill_group::create_skill_group(
        &db,
        CreateSkillGroupRequest {
            skill_group_id: SKILL_GROUP.to_string(),
            display_name: Some("Bridge Counts Q".to_string()),
            skills_required: vec!["support".to_string()],
            overflow_groups: vec![],
            sla_target_secs: 30,
            max_wait_secs: 120,
            metadata: None,
        },
    )
    .await
    .unwrap();

    let cc_registry = Arc::new(CcAgentRegistry::with_db(db.clone()));
    cc_registry
        .register(AGENT.to_string(), vec!["support".to_string()], 1)
        .await
        .unwrap();
    cc_registry
        .update_status(AGENT, rustpbx::addons::cc::agent::AgentStatus::Idle)
        .await
        .unwrap();

    let adapter = Arc::new(CcAgentRegistryAdapter::new(
        cc_registry.clone(),
        Arc::new(AcdEngine::new(AcdConfig {
            enabled: false,
            ..AcdConfig::default()
        })),
        "localhost",
    ));

    let gateway: RwiGatewayRef = Arc::new(parking_lot::RwLock::new({
        let mut gw = RwiGateway::new();
        gw.set_webhook_tx(start_rwi_webhook_handler(
            LocatorWebhookConfig {
                url: capture.url.clone(),
                events: WEBHOOK_EVENTS.iter().map(|s| s.to_string()).collect(),
                headers: None,
                timeout_ms: Some(5000),
                retries: None,
                track_queue_latency: None,
                require_event_ack: None,
            },
            rustpbx::rwi::webhook::WEBHOOK_CHANNEL_SIZE,
        ));
        gw
    }));

    // The step IVR must resolve BY NAME for the bridge's return_app
    // (`return_target`), so the definition lives in an ivr_dir as
    // `<name>.toml` and the route references the same file path.
    let ivr_dir = tempfile::tempdir()?;
    let ivr_file = ivr_dir.path().join(format!("{IVR_NAME}.toml"));
    std::fs::write(&ivr_file, step_ivr_toml(provider_url))?;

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
    proxy_config.ivr_dir = Some(ivr_dir.path().to_string_lossy().to_string());
    proxy_config.queues.insert(
        QUEUE_NAME.to_string(),
        RouteQueueConfig {
            name: Some(QUEUE_NAME.to_string()),
            strategy: RouteQueueStrategyConfig {
                mode: QueueDialMode::Sequential,
                wait_timeout_secs: Some(30),
                targets: vec![RouteQueueTargetConfig {
                    uri: format!("skill-group:{SKILL_GROUP}"),
                    label: None,
                }],
            },
            accept_immediately: false,
            ..Default::default()
        },
    );

    proxy_config.routes = Some(vec![RouteRule {
        name: "route_to_bridge_counts_ivr".to_string(),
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

    let users = vec![
        SipUser {
            id: 1,
            username: AGENT.to_string(),
            password: Some("password".to_string()),
            enabled: true,
            realm: Some("127.0.0.1".to_string()),
            ..Default::default()
        },
        SipUser {
            id: 2,
            username: CALLER.to_string(),
            password: Some("password".to_string()),
            enabled: true,
            realm: Some("127.0.0.1".to_string()),
            ..Default::default()
        },
    ];

    let session_hook = CcCallSessionHook::new(cc_registry.clone(), Arc::new(MetricsCollector::new()))
        // The statistics rows under assertion here are written through this
        // db — the same one the registry and the metrics reads use.
        .with_db(db.clone());

    let server = E2eTestServer::start_with_inject(
        proxy_config,
        E2eTestServerInject {
            queue_enricher: None,
            users,
            session_hook: Some(Arc::new(session_hook)),
            agent_registry: Some(adapter),
            rwi_gateway: Some(gateway),
            #[cfg(feature = "addon-cc")]
            cc_policy_db: None,
        },
    )
    .await?;

    Ok(BridgeCountsHarness {
        server,
        db,
        _ivr_dir: ivr_dir,
    })
}

fn make_ua(proxy_addr: std::net::SocketAddr, username: &str) -> TestUa {
    TestUa::new(TestUaConfig {
        webrtc: false,
        username: username.to_string(),
        password: "password".to_string(),
        realm: "127.0.0.1".to_string(),
        local_port: portpicker::pick_unused_port().unwrap_or(29800),
        proxy_addr,
    })
}

fn spawn_agent_pump(
    ua: TestUa,
    answered: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match ua.process_dialog_events().await {
                Ok(events) => {
                    for ev in events {
                        match ev {
                            TestUaEvent::IncomingCall(dialog_id, offer) => {
                                let _ = ua.ring_call(&dialog_id).await;
                                sleep(Duration::from_millis(300)).await;
                                let sdp = offer
                                    .as_deref()
                                    .map(|o| create_test_sdp_answer(o, "127.0.0.1", 0))
                                    .unwrap_or_else(|| create_test_sdp("127.0.0.1", 0, false));
                                let _ = ua.answer_call(&dialog_id, Some(sdp)).await;
                                answered.store(true, Ordering::SeqCst);
                            }
                            _ => {}
                        }
                    }
                }
                Err(_) => break,
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
}

async fn wait_until(mut cond: impl FnMut() -> bool, secs: u64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        if cond() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(200)).await;
    }
}

fn today_midnight() -> chrono::NaiveDateTime {
    chrono::Utc::now().date_naive().and_hms_opt(0, 0, 0).unwrap()
}

/// The counting contract, end to end.
#[tokio::test]
async fn bridge_hop_then_queue_answer_counts_once_on_the_root_row() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();

    let capture = WebhookCapture::start().await;
    let (ws_port, ws_conns) = start_ws_bridge(BRIDGE_HOLD_MS).await;

    // step 0 = the announcement bridge (returns to this IVR);
    // step 1 = hand off to the queue (the vendor shape's second stage).
    let step0 = serde_json::json!({
        "type": "voip_bridge",
        "create_room_uri": format!("ws://127.0.0.1:{ws_port}/tts"),
        "return_app": "ivr",
        "return_target": IVR_NAME,
        "timeout_ms": 60000,
    });
    let step1 = serde_json::json!({
        "type": "transfer",
        "target": format!("queue:{QUEUE_NAME}"),
    });
    let provider = start_step_provider(vec![step0, step1]).await;

    let harness = start_harness(&capture, &provider.url).await?;
    let proxy_addr = harness.server.proxy_addr;

    // ── agent leg ────────────────────────────────────────────────────────
    let mut bob = make_ua(proxy_addr, AGENT);
    bob.start().await?;
    bob.register().await?;
    sleep(Duration::from_millis(300)).await;
    let answered = Arc::new(AtomicBool::new(false));
    let bob_pump = spawn_agent_pump(bob.clone(), answered.clone());

    // ── caller → step IVR → bridge hop → queue → agent answers ──────────
    let mut caller = make_ua(proxy_addr, CALLER);
    caller.start().await?;
    let offer = create_test_sdp(
        "127.0.0.1",
        portpicker::pick_unused_port().unwrap_or(30700),
        false,
    );
    let call = {
        let ua = caller.clone();
        tokio::spawn(async move { ua.make_call(IVR_NUMBER, Some(offer)).await })
    };
    let dialog = tokio::time::timeout(Duration::from_secs(15), call)
        .await
        .map_err(|_| anyhow!("caller did not settle within 15s"))??
        .map_err(|e| anyhow!("caller task failed: {e}"))?;
    sleep(Duration::from_millis(500)).await;

    // Positive control 1: the bridge hop really ran.
    assert!(
        wait_until(|| ws_conns.load(Ordering::SeqCst) >= 1, 15).await,
        "the ivr bridge must connect"
    );
    // Positive control 2: the tree CONTINUED after the bridge closed — the
    // provider is asked for the queue step.
    assert!(
        wait_until(|| provider.request_count() >= 2, 10).await,
        "the step tree must continue after the bridge closes"
    );

    // The agent must be offered and answer the dispatched call.
    assert!(
        wait_until(|| answered.load(Ordering::SeqCst), 20).await,
        "the queue must dispatch and the agent must answer"
    );

    // Personal service window with a measurable integer-second span.
    sleep(Duration::from_millis(TALK_SECS * 1000)).await;

    // ── caller hangs up ─────────────────────────────────────────────────
    caller.hangup(&dialog).await?;
    assert!(
        wait_until(
            || {
                capture
                    .received
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|v| v["event_type"].as_str() == Some("call_hangup"))
            },
            10,
        )
        .await,
        "the call must hang up"
    );
    let _ = bob_pump;

    // ── the counting contract on real cc_calls rows ─────────────────────
    use rustpbx::addons::cc::models::cc_call;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let db = harness.db.clone();
    // Leg rows land asynchronously — poll until the row converges (≤25s).
    let mut rows = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    loop {
        rows = cc_call::Entity::find()
            .filter(cc_call::Column::QueueId.eq(QUEUE_NAME))
            .all(&db)
            .await
            .unwrap_or_default();
        if !rows.is_empty() || tokio::time::Instant::now() >= deadline {
            break;
        }
        sleep(Duration::from_millis(300)).await;
    }
    assert!(
        !rows.is_empty(),
        "the call row must land within 25s of hangup"
    );

    assert_eq!(
        rows.len(),
        1,
        "one logical call = exactly ONE statistics row; got {:?}",
        rows.iter().map(|r| r.call_id.clone()).collect::<Vec<_>>()
    );
    let root = rows.first().unwrap();
    assert_eq!(
        root.agent_id.as_deref(),
        Some(AGENT),
        "the answerer keeps the root row"
    );
    assert_eq!(root.status, "answered");
    assert_eq!(root.direction.as_deref(), Some("inbound"));
    let talk = root.talk_time_secs.unwrap_or(0);
    assert!(
        talk >= 1,
        "root talk_secs must be the answer→end window, never truncated to 0 \
         by the bridge hop being mistaken for a takeover; got {talk:?}"
    );
    assert!(root.answered_at.is_some(), "the real answer anchor is set");

    // No phantom receiver row keyed {root}-{agent}-{tag}.
    let phantom = cc_call::Entity::find()
        .filter(cc_call::Column::CallId.starts_with(format!("{}-", root.call_id)))
        .all(&db)
        .await
        .unwrap();
    assert!(
        phantom.is_empty(),
        "a first answer must never be stamped as a re-entry receiver row: {:?}",
        phantom.iter().map(|r| r.call_id.clone()).collect::<Vec<_>>()
    );

    // The agent's personal counters count the call exactly once, from the
    // root row.
    let metrics = rustpbx::addons::cc::stats_writer::read_agent_today_call_metrics(
        &db,
        AGENT,
        today_midnight(),
    )
    .await;
    assert_eq!(metrics.total_calls, 1, "exactly one answer session");
    assert_eq!(metrics.inbound_calls, 1);
    assert_eq!(
        metrics.total_talk_secs, talk as u64,
        "personal talk comes from the root row"
    );

    harness.server.stop();
    Ok(())
}
