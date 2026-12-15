//! E2E: agent-leg identity contract over the full SIP + RWI webhook path.
//!
//! Covers the three agent-leg creation scenarios introduced with
//! `LegPurpose` + `leg_role`:
//!
//! 1. **queue → agent** — the agent-leg INVITE carries the ROOT session id as
//!    its SIP Call-ID (first agent-facing leg of the session); the leg-level
//!    `call_ringing` reports `leg_role: "agent"` and the SAME id as
//!    `call_id` / `session_id`; `queue_agent_offered` joins via `leg_id`.
//! 2. **agent-initiated call** — the caller (a registered CC agent) gets its
//!    caller leg stamped, observable as `leg_role: "agent"` on `call_held` /
//!    `call_unheld`, while the customer (callee) leg stays `"callee"`.
//! 3. **agent → BC consult** — `LegAdd(purpose: Consult)` (the exact command
//!    the owner-anchored consult flow sends) dials the first consult leg with
//!    the session id and a follow-up consult with `{session_id}-r2`; an
//!    unregistered target reports `leg_role: "consult"`.

use anyhow::{Result, anyhow};
use rustpbx::addons::cc::acd::AcdConfig;
use rustpbx::addons::cc::acd::AcdEngine;
use rustpbx::addons::cc::agent::AgentRegistry as CcAgentRegistry;
use rustpbx::addons::cc::agent_registry_adapter::CcAgentRegistryAdapter;
use rustpbx::addons::cc::skill_group::CreateSkillGroupRequest;
use rustpbx::call::domain::{CallCommand, LegId, LegPurpose};
use rustpbx::call::user::SipUser;
use rustpbx::config::{LocatorWebhookConfig, ProxyConfig};
use rustpbx::proxy::routing::{
    MatchConditions, QueueDialMode, RouteAction, RouteQueueConfig, RouteQueueFallbackConfig,
    RouteQueueStrategyConfig, RouteQueueTargetConfig, RouteRule,
};
use rustpbx::rwi::{RwiGateway, RwiGatewayRef, webhook::start_rwi_webhook_handler};
use sea_orm::Database;
use sea_orm_migration::MigratorTrait;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::sleep;

use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::test_ua::{
    TestUa, TestUaConfig, TestUaEvent, create_test_sdp, create_test_sdp_answer,
};
use crate::common::webhook_capture::WebhookCapture;

const QUEUE_NUMBER: &str = "9301";
const QUEUE_NAME: &str = "callid_contract_q";
const SKILL_GROUP: &str = "sg_callid_contract";

const WEBHOOK_EVENTS: &[&str] = &[
    "call_created",
    "call_ringing",
    "call_answered",
    "call_hangup",
    "call_held",
    "call_unheld",
    "queue_joined",
    "queue_agent_offered",
    "queue_agent_connected",
    "queue_left",
    "call_consultation_origin",
    "call_consultation_released",
    "call_consultation_outcome",
    "conference_created",
    "conference_member_joined",
    "conference_member_left",
];

/// Call-IDs seen on incoming INVITEs, per UA — filled by the answer pumps.
type SeenCallIds = Arc<Mutex<Vec<String>>>;

fn queue_contract_proxy_config() -> ProxyConfig {
    let mut config = ProxyConfig {
        addr: "127.0.0.1".to_string(),
        udp_port: Some(0),
        modules: Some(vec![
            "auth".to_string(),
            "registrar".to_string(),
            "call".to_string(),
        ]),
        ..Default::default()
    };

    let queue_config = RouteQueueConfig {
        name: Some(QUEUE_NAME.to_string()),
        strategy: RouteQueueStrategyConfig {
            mode: QueueDialMode::Sequential,
            wait_timeout_secs: Some(20),
            targets: vec![RouteQueueTargetConfig {
                uri: format!("skill-group:{SKILL_GROUP}"),
                label: None,
            }],
        },
        accept_immediately: false,
        fallback: Some(RouteQueueFallbackConfig {
            failure_code: Some(486),
            failure_reason: Some("All agents busy".to_string()),
            redirect: None,
        }),
        ..Default::default()
    };
    config.queues.insert(QUEUE_NAME.to_string(), queue_config);

    config.routes = Some(vec![RouteRule {
        name: "route_to_callid_contract_queue".to_string(),
        priority: 10,
        match_conditions: MatchConditions {
            to_user: Some(QUEUE_NUMBER.to_string()),
            ..Default::default()
        },
        action: RouteAction {
            queue: Some(QUEUE_NAME.to_string()),
            ..Default::default()
        },
        ..Default::default()
    }]);

    config
}

struct ContractHarness {
    server: E2eTestServer,
    cc_registry: Arc<CcAgentRegistry>,
}

async fn start_harness(capture: &WebhookCapture) -> Result<ContractHarness> {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    rustpbx::addons::cc::migration::Migrator::up(&db, None)
        .await
        .unwrap();

    rustpbx::addons::cc::skill_group::create_skill_group(
        &db,
        CreateSkillGroupRequest {
            skill_group_id: SKILL_GROUP.to_string(),
            display_name: Some("CallId Contract Q".to_string()),
            skills_required: vec!["support".to_string()],
            overflow_groups: vec![],
            sla_target_secs: 30,
            max_wait_secs: 60,
            metadata: None,
        },
    )
    .await
    .unwrap();

    // `bob` is the queue agent AND the agent in the agent-initiated scenario;
    // charlie/dave are plain users (consult targets → leg_role "consult").
    let cc_registry = Arc::new(CcAgentRegistry::with_db(db.clone()));
    cc_registry
        .register("bob".to_string(), vec!["support".to_string()], 1)
        .await
        .unwrap();
    cc_registry
        .update_status("bob", rustpbx::addons::cc::agent::AgentStatus::Idle)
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

    let mut proxy_config = queue_contract_proxy_config();
    proxy_config.ensure_user = Some(false);
    proxy_config.enable_latching = false;

    let users = vec![
        SipUser {
            id: 1,
            username: "bob".to_string(),
            password: Some("password".to_string()),
            enabled: true,
            realm: Some("127.0.0.1".to_string()),
            ..Default::default()
        },
        SipUser {
            id: 2,
            username: "alice".to_string(),
            password: Some("password".to_string()),
            enabled: true,
            realm: Some("127.0.0.1".to_string()),
            ..Default::default()
        },
        SipUser {
            id: 3,
            username: "charlie".to_string(),
            password: Some("password".to_string()),
            enabled: true,
            realm: Some("127.0.0.1".to_string()),
            ..Default::default()
        },
        SipUser {
            id: 4,
            username: "dave".to_string(),
            password: Some("password".to_string()),
            enabled: true,
            realm: Some("127.0.0.1".to_string()),
            ..Default::default()
        },
    ];

    let server = E2eTestServer::start_with_inject(
        proxy_config,
        E2eTestServerInject {
            queue_enricher: None,
            users,
            session_hook: None,
            agent_registry: Some(adapter),
            rwi_gateway: Some(gateway),
            #[cfg(feature = "addon-cc")]
            cc_policy_db: None,
        },
    )
    .await?;

    Ok(ContractHarness {
        server,
        cc_registry,
    })
}

fn make_ua(proxy_addr: std::net::SocketAddr, username: &str) -> TestUa {
    TestUa::new(TestUaConfig {
        webrtc: false,
        username: username.to_string(),
        password: "password".to_string(),
        realm: "127.0.0.1".to_string(),
        local_port: portpicker::pick_unused_port().unwrap_or(28000),
        proxy_addr,
    })
}

/// Answer every incoming call (180 first — a real phone rings), recording the
/// SIP Call-ID of each received INVITE into `seen`.
fn spawn_answer_pump(ua: TestUa, seen: SeenCallIds) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match ua.process_dialog_events().await {
                Ok(events) => {
                    for ev in events {
                        if let TestUaEvent::IncomingCall(dialog_id, offer) = ev {
                            seen.lock().unwrap().push(dialog_id.call_id.clone());
                            let _ = ua.ring_call(&dialog_id).await;
                            sleep(Duration::from_millis(200)).await;
                            let sdp = offer
                                .as_deref()
                                .map(|o| create_test_sdp_answer(o, "127.0.0.1", 0))
                                .unwrap_or_else(|| create_test_sdp("127.0.0.1", 0, false));
                            let _ = ua.answer_call(&dialog_id, Some(sdp)).await;
                        }
                    }
                }
                Err(_) => break,
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
}

/// Like [`spawn_answer_pump`], but models the ACD miss flow: the FIRST
/// agent-leg INVITE (Call-ID = the bare root session id) rings unanswered —
/// the queue's ring timeout fires — while a RE-DIAL INVITE (Call-ID with the
/// `-r{n}` retry suffix) is answered. This keeps the scenario deterministic
/// regardless of which agent the dispatcher offers first.
fn spawn_miss_then_answer_pump(ua: TestUa, seen: SeenCallIds) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match ua.process_dialog_events().await {
                Ok(events) => {
                    for ev in events {
                        if let TestUaEvent::IncomingCall(dialog_id, offer) = ev {
                            let call_id = dialog_id.call_id.clone();
                            seen.lock().unwrap().push(call_id.clone());
                            let _ = ua.ring_call(&dialog_id).await;
                            if call_id.contains("-r") {
                                sleep(Duration::from_millis(200)).await;
                                let sdp = offer
                                    .as_deref()
                                    .map(|o| create_test_sdp_answer(o, "127.0.0.1", 0))
                                    .unwrap_or_else(|| create_test_sdp("127.0.0.1", 0, false));
                                let _ = ua.answer_call(&dialog_id, Some(sdp)).await;
                            }
                            // First dial: keep ringing — never answer.
                        }
                    }
                }
                Err(_) => break,
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
}

async fn wait_webhook_event(
    capture: &WebhookCapture,
    event_type: &str,
    timeout: Duration,
) -> Option<serde_json::Value> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        {
            let events = capture.received.lock().unwrap();
            if let Some(ev) = events
                .iter()
                .find(|v| v["event_type"].as_str() == Some(event_type))
            {
                return Some(ev.clone());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        sleep(Duration::from_millis(50)).await;
    }
}

/// First webhook event matching `pred`, waiting up to `timeout`.
async fn wait_webhook_matching(
    capture: &WebhookCapture,
    event_type: &str,
    pred: impl Fn(&serde_json::Value) -> bool,
    timeout: Duration,
) -> Option<serde_json::Value> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        {
            let events = capture.received.lock().unwrap();
            if let Some(ev) = events.iter().find(|v| {
                v["event_type"].as_str() == Some(event_type) && pred(v)
            }) {
                return Some(ev.clone());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        sleep(Duration::from_millis(50)).await;
    }
}

fn render_timeline(capture: &WebhookCapture, call_id: &str) -> String {
    let events = capture.received.lock().unwrap();
    events
        .iter()
        .filter(|v| v["call_id"].as_str() == Some(call_id))
        .map(|v| {
            let p = if v["event"].is_object() {
                &v["event"]
            } else {
                v
            };
            format!(
                "  {} leg_id={:?} leg_role={:?} agent_id={:?} call_id={:?} session_id={:?}",
                v["event_type"].as_str().unwrap_or(""),
                p["leg_id"].as_str(),
                p["leg_role"].as_str(),
                p["agent_id"].as_str(),
                p["call_id"].as_str(),
                p["session_id"].as_str(),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// ── Scenario ①: caller → queue → agent ─────────────────────────────────────
///
/// The agent-leg INVITE must carry the root session id as its SIP Call-ID,
/// and the RWI events must identify the agent leg (`leg_role: "agent"`) with
/// the same id on `call_id` / `session_id` / `queue_agent_offered.leg_id`.
#[tokio::test]
async fn test_queue_agent_leg_callid_equals_session_id_with_leg_role() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();

    let capture = WebhookCapture::start().await;
    let harness = start_harness(&capture).await?;
    let proxy_addr = harness.server.proxy_addr;

    let mut bob = make_ua(proxy_addr, "bob");
    bob.start().await?;
    bob.register().await?;
    sleep(Duration::from_millis(300)).await;

    let bob_call_ids: SeenCallIds = Arc::new(Mutex::new(Vec::new()));
    let bob_pump = spawn_answer_pump(bob.clone(), bob_call_ids.clone());

    let mut caller = make_ua(proxy_addr, "alice");
    caller.start().await?;
    let offer = create_test_sdp(
        "127.0.0.1",
        portpicker::pick_unused_port().unwrap_or(30210),
        false,
    );
    let call = {
        let ua = caller.clone();
        tokio::spawn(async move { ua.make_call(QUEUE_NUMBER, Some(offer)).await })
    };
    let dialog = tokio::time::timeout(Duration::from_secs(15), call)
        .await
        .map_err(|_| anyhow!("caller did not settle within 15s"))?
        .map_err(|e| anyhow!("caller task failed: {e}"))?
        .expect("caller should reach the queue");

    // The active session id — this is the root session id `S`.
    let session_id = harness
        .server
        .wait_for_active_call(Duration::from_secs(5))
        .await
        .expect("queue call must be active");

    // ── CORE: the agent leg's SIP Call-ID == the root session id ─────────
    let agent_call_id = loop {
        let seen = bob_call_ids.lock().unwrap().clone();
        if let Some(id) = seen.first().cloned() {
            break id;
        }
        if tokio::time::Instant::now()
            >= tokio::time::Instant::now() + Duration::from_secs(10)
        {
            panic!("bob never received the agent-leg INVITE");
        }
        sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        agent_call_id.as_str(), session_id.as_str(),
        "agent-leg INVITE Call-ID must equal the root session id.\n timeline:\n{}",
        render_timeline(&capture, &session_id)
    );

    // ── Leg-level call_ringing: leg_role "agent" + one id across the board ─
    let ringing = wait_webhook_matching(
        &capture,
        "call_ringing",
        |v| !v["event"]["leg_id"].is_null(),
        Duration::from_secs(10),
    )
    .await
    .expect("webhook must receive the agent-leg call_ringing");
    let ringing_payload = &ringing["event"];
    assert_eq!(
        ringing_payload["leg_role"].as_str(),
        Some("agent"),
        "agent-leg call_ringing must carry leg_role=agent: {ringing}"
    );
    assert_eq!(
        ringing_payload["agent_id"].as_str(),
        Some("bob"),
        "agent-leg call_ringing must pin the agent: {ringing}"
    );
    assert_eq!(
        ringing_payload["call_id"].as_str(),
        Some(session_id.as_str()),
        "leg event call_id must be the session id: {ringing}"
    );
    assert_eq!(
        ringing_payload["session_id"].as_str(),
        Some(session_id.as_str()),
        "enriched session_id must be the root session id: {ringing}"
    );
    let agent_leg_id = ringing_payload["leg_id"]
        .as_str()
        .expect("leg-level ringing carries leg_id")
        .to_string();

    // ── queue_agent_offered joins via leg_id ─────────────────────────────
    let offered = wait_webhook_event(&capture, "queue_agent_offered", Duration::from_secs(10))
        .await
        .expect("webhook must receive queue_agent_offered");
    assert_eq!(
        offered["event"]["leg_id"].as_str(),
        Some(agent_leg_id.as_str()),
        "queue_agent_offered.leg_id must join with the agent-leg call_ringing: {offered}"
    );

    wait_webhook_event(&capture, "queue_agent_connected", Duration::from_secs(10))
        .await
        .expect("bob answers → queue_agent_connected");

    // ── Hangup: session-level event still correlates by session_id ───────
    caller.hangup(&dialog).await?;
    let hangup = wait_webhook_event(&capture, "call_hangup", Duration::from_secs(10))
        .await
        .expect("webhook must receive call_hangup");
    assert_eq!(
        hangup["event"]["session_id"].as_str(),
        Some(session_id.as_str()),
        "call_hangup must correlate by the root session id: {hangup}"
    );

    bob_pump.abort();
    let _ = bob.stop();
    let _ = caller.stop();
    harness.server.stop();
    Ok(())
}

/// ── Scenario ③: agent-initiated call ───────────────────────────────────────
///
/// `bob` (a registered CC agent) dials a plain extension. The caller leg is
/// the agent leg: its RWI events (`call_held` / `call_unheld` on the caller
/// leg) must report `leg_role: "agent"` while the customer (callee) leg stays
/// `"callee"`, and everything correlates by the root session id.
#[tokio::test]
async fn test_agent_initiated_call_caller_leg_reports_agent_role() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();

    let capture = WebhookCapture::start().await;
    let harness = start_harness(&capture).await?;
    let proxy_addr = harness.server.proxy_addr;

    let mut alice = make_ua(proxy_addr, "alice");
    alice.start().await?;
    alice.register().await?;
    let alice_call_ids: SeenCallIds = Arc::new(Mutex::new(Vec::new()));
    let alice_pump = spawn_answer_pump(alice.clone(), alice_call_ids.clone());

    let mut bob = make_ua(proxy_addr, "bob");
    bob.start().await?;
    bob.register().await?;
    // bob is the CALLER — his pump is still required so the UA answers the
    // server-initiated hold re-INVITE (otherwise the Hold command times out).
    let bob_call_ids: SeenCallIds = Arc::new(Mutex::new(Vec::new()));
    let bob_pump = spawn_answer_pump(bob.clone(), bob_call_ids.clone());
    sleep(Duration::from_millis(300)).await;

    // bob (agent) → alice (customer), plain extension call.
    let offer = create_test_sdp(
        "127.0.0.1",
        portpicker::pick_unused_port().unwrap_or(30220),
        false,
    );
    let bob_offer_sdp = offer.clone();
    let call = {
        let ua = bob.clone();
        tokio::spawn(async move { ua.make_call("alice", Some(offer)).await })
    };
    let dialog = tokio::time::timeout(Duration::from_secs(15), call)
        .await
        .map_err(|_| anyhow!("bob's call did not settle within 15s"))?
        .map_err(|e| anyhow!("bob's call task failed: {e}"))?
        .expect("agent call established");

    // The UA's re-INVITE auto-answer replies with the dialog's stored answer
    // SDP; the caller-side dialog has none unless we set it. Without it the
    // hold re-INVITE gets a bodyless 200 and times out.
    bob.set_answer_sdp(&dialog, &bob_offer_sdp).await;

    let session_id = harness
        .server
        .wait_for_active_call(Duration::from_secs(5))
        .await
        .expect("agent-initiated call must be active");

    // The customer's UA must have seen the customer (callee) leg — a plain
    // random proxy Call-ID, NOT the session id (only agent-facing dials are
    // session-aligned; this leg is the dialplan B-leg).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let callee_call_id = loop {
        let seen = alice_call_ids.lock().unwrap().clone();
        if let Some(id) = seen.first().cloned() {
            break id;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "alice never received the call"
        );
        sleep(Duration::from_millis(50)).await;
    };
    assert_ne!(
        callee_call_id.as_str(), session_id.as_str(),
        "dialplan B-leg keeps its own Call-ID (not session-aligned)"
    );

    // call_created correlates by the root session id.
    let created = wait_webhook_event(&capture, "call_created", Duration::from_secs(10))
        .await
        .expect("webhook must receive call_created");
    assert_eq!(
        created["call_id"].as_str(),
        Some(session_id.as_str()),
        "call_created call_id must be the root session id: {created}"
    );
    assert_eq!(created["event"]["direction"], "internal");

    // The customer (callee) leg rings with the plain "callee" role.
    let ringing = wait_webhook_matching(
        &capture,
        "call_ringing",
        |v| v["event"]["leg_id"].as_str() == Some("callee"),
        Duration::from_secs(10),
    )
    .await
    .expect("webhook must receive the callee-leg call_ringing");
    assert_eq!(
        ringing["event"]["leg_role"].as_str(),
        Some("callee"),
        "customer leg must stay leg_role=callee: {ringing}"
    );

    // Wait for the answer (200 OK → ACK confirmed) before holding — the
    // caller dialog must be Confirmed or rsipstack refuses the re-INVITE
    // (Ok(None) → "re-INVITE timed out"). `call_answered` now arrives per
    // leg (the agent caller leg + the deprecated session duplicate); the
    // FIRST one already proves the dialog confirmed.
    wait_webhook_event(&capture, "call_answered", Duration::from_secs(10))
        .await
        .expect("webhook must receive call_answered");
    sleep(Duration::from_millis(500)).await;

    // Hold the CALLER leg (bob = agent) via the production command path and
    // observe `call_held { leg_id: "caller", leg_role: "agent" }`. Retry a
    // few times in case the dialog confirmation races the first attempt.
    let handle = harness
        .server
        .registry
        .get_handle(&session_id)
        .expect("session handle must be registered");
    let mut held = None;
    for _ in 0..5 {
        let _ = handle.send_command(CallCommand::Hold {
            leg_id: LegId::from("caller"),
            music: None,
        });
        if let Some(ev) = wait_webhook_matching(
            &capture,
            "call_held",
            |v| v["event"]["leg_id"].as_str() == Some("caller"),
            Duration::from_secs(3),
        )
        .await
        {
            held = Some(ev);
            break;
        }
        sleep(Duration::from_millis(400)).await;
    }
    let held = held.expect("webhook must receive call_held for the caller leg");
    assert_eq!(
        held["event"]["leg_role"].as_str(),
        Some("agent"),
        "agent-initiated caller leg must report leg_role=agent: {held}"
    );
    assert_eq!(
        held["event"]["call_id"].as_str(),
        Some(session_id.as_str()),
        "call_held correlates by the root session id (registry session_id={:?}): {held}",
        session_id
    );

    bob.hangup(&dialog).await?;
    let hangup = wait_webhook_matching(
        &capture,
        "call_hangup",
        |event| event["event"]["scope"] == "call" && event["call_id"] == session_id.as_str(),
        Duration::from_secs(10),
    )
    .await
    .expect("webhook must receive the session hangup");
    assert_eq!(hangup["event"]["hangup_by"], "caller");

    bob_pump.abort();
    alice_pump.abort();
    let _ = bob.stop();
    let _ = alice.stop();
    harness.server.stop();
    Ok(())
}

#[tokio::test]
async fn test_internal_agent_to_agent_keeps_caller_role_through_first_bye() -> Result<()> {
    let capture = WebhookCapture::start().await;
    let harness = start_harness(&capture).await?;
    let proxy = harness.server.proxy_addr;
    harness
        .cc_registry
        .register("alice".into(), vec![], 1)
        .await?;
    harness
        .cc_registry
        .update_status("alice", rustpbx::addons::cc::agent::AgentStatus::Idle)
        .await?;

    let mut alice = make_ua(proxy, "alice");
    alice.start().await?;
    alice.register().await?;
    let pump = spawn_answer_pump(alice.clone(), Arc::new(Mutex::new(Vec::new())));
    let mut bob = make_ua(proxy, "bob");
    bob.start().await?;
    bob.register().await?;
    let sdp = create_test_sdp(
        "127.0.0.1",
        portpicker::pick_unused_port().unwrap_or(30221),
        false,
    );
    let dialog =
        tokio::time::timeout(Duration::from_secs(15), bob.make_call("alice", Some(sdp))).await??;
    let created = wait_webhook_event(&capture, "call_created", Duration::from_secs(10))
        .await
        .expect("internal call must emit call_created");
    assert_eq!(created["event"]["direction"], "internal");
    assert_eq!(created["event"]["leg_role"], "agent");
    bob.hangup(&dialog).await?;
    let hangup = wait_webhook_matching(
        &capture,
        "call_hangup",
        |event| event["event"]["scope"] == "call" && event["call_id"] == created["call_id"],
        Duration::from_secs(10),
    )
    .await
    .expect("internal call must emit call_hangup");
    assert_eq!(hangup["event"]["hangup_by"], "agent");
    pump.abort();
    let _ = bob.stop();
    let _ = alice.stop();
    harness.server.stop();
    Ok(())
}

/// ── Scenario ②: agent → BC consult ─────────────────────────────────────────
///
/// Establish A→B, then send the exact owner-anchored consult command
/// (`LegAdd` with `purpose: Consult`, as `cluster_owner::consult_start`
/// does). The first consult leg dials with the session id as its Call-ID; a
/// follow-up consult (after removing the first) gets `{session_id}-r2`.
/// charlie/dave are NOT registered agents → `leg_role: "consult"`.
#[tokio::test]
async fn test_consult_leg_callid_session_aligned_and_leg_role() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();

    let capture = WebhookCapture::start().await;
    let harness = start_harness(&capture).await?;
    let proxy_addr = harness.server.proxy_addr;

    let mut bob = make_ua(proxy_addr, "bob");
    bob.start().await?;
    bob.register().await?;
    let bob_call_ids: SeenCallIds = Arc::new(Mutex::new(Vec::new()));
    let bob_pump = spawn_answer_pump(bob.clone(), bob_call_ids.clone());

    let mut charlie = make_ua(proxy_addr, "charlie");
    charlie.start().await?;
    charlie.register().await?;
    let charlie_call_ids: SeenCallIds = Arc::new(Mutex::new(Vec::new()));
    let charlie_pump = spawn_answer_pump(charlie.clone(), charlie_call_ids.clone());

    let mut dave = make_ua(proxy_addr, "dave");
    dave.start().await?;
    dave.register().await?;
    let dave_call_ids: SeenCallIds = Arc::new(Mutex::new(Vec::new()));
    let dave_pump = spawn_answer_pump(dave.clone(), dave_call_ids.clone());

    let mut alice = make_ua(proxy_addr, "alice");
    alice.start().await?;
    alice.register().await?;
    let offer = create_test_sdp(
        "127.0.0.1",
        portpicker::pick_unused_port().unwrap_or(30230),
        false,
    );
    let call = {
        let ua = alice.clone();
        tokio::spawn(async move { ua.make_call("bob", Some(offer)).await })
    };
    tokio::time::timeout(Duration::from_secs(15), call)
        .await
        .map_err(|_| anyhow!("A→B call did not settle within 15s"))?
        .map_err(|e| anyhow!("A→B call failed: {e}"))?
        .expect("A→B established");

    // Wait for bob's UA to actually receive the established B-leg INVITE so
    // the "callee" leg exists before consulting.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while bob_call_ids.lock().unwrap().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "bob never received the A→B INVITE"
        );
        sleep(Duration::from_millis(50)).await;
    }
    sleep(Duration::from_millis(500)).await;

    let session_id = harness
        .server
        .wait_for_active_call(Duration::from_secs(5))
        .await
        .expect("A→B call must be active");
    let handle = harness
        .server
        .registry
        .get_handle(&session_id)
        .expect("session handle must be registered");

    // ── Consult #1 → charlie: first agent-facing leg dials with `S` ──────
    handle
        .send_command(CallCommand::LegAdd {
            source_leg: Some(LegId::from("callee")),
            target: "charlie".to_string(),
            leg_id: Some(LegId::new("consult-1")),
            headers: vec![],
            purpose: Some(LegPurpose::Consult),
        })
        .map_err(|e| anyhow!("consult LegAdd failed: {e}"))?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let charlie_call_id = loop {
        let seen = charlie_call_ids.lock().unwrap().clone();
        if let Some(id) = seen.first().cloned() {
            break id;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "charlie never received the consult INVITE"
        );
        sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        charlie_call_id.as_str(), session_id.as_str(),
        "first consult leg INVITE Call-ID must equal the root session id.\n timeline:\n{}",
        render_timeline(&capture, &session_id)
    );

    // charlie is NOT a registered agent → leg_role "consult" on leg events.
    let consult_ringing = wait_webhook_matching(
        &capture,
        "call_ringing",
        |v| v["event"]["leg_id"].as_str() == Some("consult-1"),
        Duration::from_secs(10),
    )
    .await
    .expect("webhook must receive the consult-leg call_ringing");
    assert_eq!(
        consult_ringing["event"]["leg_role"].as_str(),
        Some("consult"),
        "unregistered consult target must report leg_role=consult: {consult_ringing}"
    );
    assert_eq!(
        consult_ringing["event"]["call_id"].as_str(),
        Some(session_id.as_str()),
        "consult leg events correlate by the root session id: {consult_ringing}"
    );

    // The pump auto-answers → the consult leg connects. Its answer must keep
    // the leg's OWN identity (leg_role "consult", exactly once) — a second
    // emission or a re-claimed agent role is the cascade regression class.
    let consult_answered = wait_webhook_matching(
        &capture,
        "call_answered",
        |v| v["event"]["leg_id"].as_str() == Some("consult-1"),
        Duration::from_secs(10),
    )
    .await
    .expect("webhook must receive the consult-leg call_answered");
    assert_eq!(
        consult_answered["event"]["leg_role"].as_str(),
        Some("consult"),
        "consult-leg answer must keep leg_role=consult (never the agent role): {consult_answered}"
    );

    // ── Consult #2 → dave: second agent-facing leg dials with `{S}-r2` ───
    handle
        .send_command(CallCommand::LegRemove {
            leg_id: LegId::from("consult-1"),
            reason: None,
        })
        .map_err(|e| anyhow!("consult leg remove failed: {e}"))?;
    sleep(Duration::from_millis(500)).await;

    handle
        .send_command(CallCommand::LegAdd {
            source_leg: Some(LegId::from("callee")),
            target: "dave".to_string(),
            leg_id: Some(LegId::new("consult-2")),
            headers: vec![],
            purpose: Some(LegPurpose::Consult),
        })
        .map_err(|e| anyhow!("consult #2 LegAdd failed: {e}"))?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let dave_call_id = loop {
        let seen = dave_call_ids.lock().unwrap().clone();
        if let Some(id) = seen.first().cloned() {
            break id;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "dave never received the consult INVITE"
        );
        sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        dave_call_id.as_str(),
        format!("{}-r2", session_id).as_str(),
        "follow-up consult leg must use the retry suffix `-r2`.\n timeline:\n{}",
        render_timeline(&capture, &session_id)
    );

    let consult2_ringing = wait_webhook_matching(
        &capture,
        "call_ringing",
        |v| v["event"]["leg_id"].as_str() == Some("consult-2"),
        Duration::from_secs(10),
    )
    .await
    .expect("webhook must receive the consult-2 call_ringing");
    assert_eq!(
        consult2_ringing["event"]["leg_role"].as_str(),
        Some("consult"),
        "consult-2 must also report leg_role=consult: {consult2_ringing}"
    );
    let consult2_answered = wait_webhook_matching(
        &capture,
        "call_answered",
        |v| v["event"]["leg_id"].as_str() == Some("consult-2"),
        Duration::from_secs(10),
    )
    .await
    .expect("webhook must receive the consult-2 call_answered");
    assert_eq!(
        consult2_answered["event"]["leg_role"].as_str(),
        Some("consult"),
        "consult-2 answer must keep leg_role=consult: {consult2_answered}"
    );

    // ── Whole-timeline role contract for this plain-call consult flow ────
    // Let trailing events (leg removes, teardown sweep) land, then pin the
    // per-leg counts over the full stream: presence checks pass on
    // double-emission, counts do not.
    sleep(Duration::from_millis(800)).await;
    let timeline: Vec<serde_json::Value> = capture
        .received
        .lock()
        .unwrap()
        .iter()
        .filter(|v| v["call_id"].as_str() == Some(session_id.as_str()))
        .cloned()
        .collect();
    assert!(
        !timeline.is_empty(),
        "no webhook events captured for the consult session {session_id}"
    );
    // 1. Agent-role claims are CONFINED to the registered agent's answered
    //    callee leg (b4 served-agent stamping, prd 2026-11-10): bob is the
    //    only CC agent in this harness, so his confirmed callee leg
    //    legitimately claims leg_role=agent — that attribution is exactly
    //    what fixed the zero-row agent CDR. No leak onto the caller leg
    //    (alice — not an agent) or the consult legs (charlie/dave — plain
    //    extensions): a blanket child-role stamping regression still shows
    //    up here as an agent claim outside bob's leg.
    let agent_claimed: Vec<&serde_json::Value> = timeline
        .iter()
        .filter(|v| v["event"]["leg_role"].as_str() == Some("agent"))
        .collect();
    assert!(
        !agent_claimed.is_empty(),
        "the registered agent's confirmed leg must claim leg_role=agent (b4 stamping):\n{}",
        render_timeline(&capture, &session_id)
    );
    for claim in &agent_claimed {
        let leg_id = claim["event"]["leg_id"].as_str().unwrap_or("");
        assert!(
            leg_id == "callee",
            "agent role claim outside the registered agent's callee leg: {claim}"
        );
    }
    // 2. Exactly ONE answered (and one ringing) per consult leg, each keeping
    //    its own role — `find`-style presence checks would pass on doubles.
    for leg in ["consult-1", "consult-2"] {
        let ringing = timeline
            .iter()
            .filter(|v| {
                v["event_type"].as_str() == Some("call_ringing")
                    && v["event"]["leg_id"].as_str() == Some(leg)
            })
            .count();
        assert_eq!(
            ringing, 1,
            "call_ringing for {leg} must be emitted exactly once, got {ringing}:\n{}",
            render_timeline(&capture, &session_id)
        );
        let answered: Vec<&serde_json::Value> = timeline
            .iter()
            .filter(|v| {
                v["event_type"].as_str() == Some("call_answered")
                    && v["event"]["leg_id"].as_str() == Some(leg)
            })
            .collect();
        assert_eq!(
            answered.len(),
            1,
            "call_answered for {leg} must be emitted exactly once, got {}:\n{}",
            answered.len(),
            render_timeline(&capture, &session_id)
        );
        assert_eq!(
            answered[0]["event"]["leg_role"].as_str(),
            Some("consult"),
            "consult leg {leg} answered must keep leg_role=consult: {:?}",
            answered[0]
        );
    }

    bob_pump.abort();
    charlie_pump.abort();
    dave_pump.abort();
    let _ = bob.stop();
    let _ = alice.stop();
    let _ = charlie.stop();
    let _ = dave.stop();
    harness.server.stop();
    Ok(())
}

/// ── Scenario ④: plain (non-agent) extension → registered agent ─────────────
///
/// `alice` is an ordinary extension (NOT a registered CC agent); `bob` IS a
/// registered CC agent. alice dials bob directly — a plain dialplan B-leg,
/// NOT a queue dispatch and NOT a consult. The RWI webhook must show:
///   * the caller leg (alice) as `leg_role: "caller"`, and
///   * the RINGING callee leg still as `leg_role: "callee"` (the b4 served-
///     agent stamp lands at dialog CONFIRM, not at ringing), and
///   * bob's ANSWERED leg claiming `leg_role: "agent"` — he is a registered
///     agent and served the call, which is exactly the attribution that
///     fixed the zero-row agent CDR (prd 2026-11-10 b4).
/// The hard invariant: **no** agent claim may leak onto the non-agent caller
/// leg.
#[tokio::test]
async fn test_non_agent_extension_calling_agent_has_no_agent_leg_role() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();

    let capture = WebhookCapture::start().await;
    let harness = start_harness(&capture).await?;
    let proxy_addr = harness.server.proxy_addr;

    // bob is the CALLED agent — answer pump so the call actually connects.
    let mut bob = make_ua(proxy_addr, "bob");
    bob.start().await?;
    bob.register().await?;
    let bob_call_ids: SeenCallIds = Arc::new(Mutex::new(Vec::new()));
    let bob_pump = spawn_answer_pump(bob.clone(), bob_call_ids.clone());
    sleep(Duration::from_millis(300)).await;

    // alice is a plain extension (NOT a registered agent).
    let mut alice = make_ua(proxy_addr, "alice");
    alice.start().await?;
    alice.register().await?;
    let alice_offer = create_test_sdp(
        "127.0.0.1",
        portpicker::pick_unused_port().unwrap_or(30240),
        false,
    );
    let alice_call = {
        let ua = alice.clone();
        tokio::spawn(async move { ua.make_call("bob", Some(alice_offer)).await })
    };
    let dialog = tokio::time::timeout(Duration::from_secs(15), alice_call)
        .await
        .map_err(|_| anyhow!("alice's call did not settle within 15s"))?
        .map_err(|e| anyhow!("alice's call task failed: {e}"))?
        .expect("alice→bob call established");

    let session_id = harness
        .server
        .wait_for_active_call(Duration::from_secs(5))
        .await
        .expect("internal call must be active");

    // The called agent's leg rings as a plain "callee" (purpose=None).
    let callee_ringing = wait_webhook_matching(
        &capture,
        "call_ringing",
        |v| v["event"]["leg_id"].as_str() == Some("callee"),
        Duration::from_secs(10),
    )
    .await
    .expect("webhook must receive the callee-leg call_ringing");
    assert_eq!(
        callee_ringing["event"]["leg_role"].as_str(),
        Some("callee"),
        "plain internal B-leg must report leg_role=callee: {callee_ringing}"
    );
    assert_ne!(
        callee_ringing["event"]["leg_role"].as_str(),
        Some("agent"),
        "the called agent's plain B-leg must NOT be attributed as agent"
    );

    // Confirm the answer before holding the caller leg.
    wait_webhook_event(&capture, "call_answered", Duration::from_secs(10))
        .await
        .expect("webhook must receive call_answered");
    sleep(Duration::from_millis(500)).await;

    // Hold the CALLER leg (alice) → `call_held` must report leg_role "caller".
    let handle = harness
        .server
        .registry
        .get_handle(&session_id)
        .expect("session handle must be registered");
    let mut held = None;
    for _ in 0..5 {
        let _ = handle.send_command(CallCommand::Hold {
            leg_id: LegId::from("caller"),
            music: None,
        });
        if let Some(ev) = wait_webhook_matching(
            &capture,
            "call_held",
            |v| v["event"]["leg_id"].as_str() == Some("caller"),
            Duration::from_secs(3),
        )
        .await
        {
            held = Some(ev);
            break;
        }
        sleep(Duration::from_millis(400)).await;
    }
    let held = held.expect("webhook must receive call_held for the caller leg");
    assert_eq!(
        held["event"]["leg_role"].as_str(),
        Some("caller"),
        "non-agent caller leg must report leg_role=caller: {held}"
    );

    // ── THE invariant (b4 served-agent stamping) ─────────────────────────
    // bob's answered leg claims leg_role=agent (registered agent, served
    // the call); the non-agent caller side never claims agent.
    {
        let events = capture.received.lock().unwrap();
        let agent_events: Vec<&serde_json::Value> = events
            .iter()
            .filter(|v| v["event"]["leg_role"].as_str() == Some("agent"))
            .collect();
        assert!(
            !agent_events.is_empty(),
            "the called registered agent's answered leg must claim leg_role=agent.\n timeline:\n{}",
            render_timeline(&capture, &session_id)
        );
        for claim in &agent_events {
            let leg_id = claim["event"]["leg_id"].as_str().unwrap_or("");
            assert!(
                leg_id != "caller",
                "agent role must never be claimed for the non-agent caller leg: {claim:#?}"
            );
        }
    }

    // Show the real captured webhook data (run with --nocapture).
    eprintln!(
        "RWI webhook timeline for session {session_id}:\n{}",
        render_timeline(&capture, &session_id)
    );

    let _ = alice.hangup(&dialog).await;
    bob_pump.abort();
    let _ = bob.stop();
    let _ = alice.stop();
    harness.server.stop();
    Ok(())
}

/// ── Scenario ⑤: first offered agent misses → the re-dial keeps the contract
///
/// Sequential dispatch offers an agent; it rings but never answers (ring
/// timeout), and the queue re-dials the NEXT agent. The identity contract
/// must survive the retry:
///
/// 1. the FIRST agent INVITE carries the root session id as its SIP Call-ID;
/// 2. the RE-DIAL INVITE carries `{root}-r2` — a phone may refuse a Call-ID
///    it already declined (Linphone), so retries must not reuse it;
/// 3. the whole webhook timeline keeps ONE `call_id` (the root session id)
///    across the missed leg AND the answered leg, and the answered leg keeps
///    `leg_role: "agent"`.
#[tokio::test]
async fn test_queue_miss_then_redial_keeps_callid_contract() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();

    let capture = WebhookCapture::start().await;
    let harness = start_harness(&capture).await?;
    let proxy_addr = harness.server.proxy_addr;

    // charlie joins the skill group as a second agent: whoever is offered
    // first misses, the queue re-dials the other one.
    harness
        .cc_registry
        .register("charlie".to_string(), vec!["support".to_string()], 1)
        .await
        .unwrap();
    harness
        .cc_registry
        .update_status("charlie", rustpbx::addons::cc::agent::AgentStatus::Idle)
        .await
        .unwrap();

    let mut bob = make_ua(proxy_addr, "bob");
    bob.start().await?;
    bob.register().await?;
    let mut charlie = make_ua(proxy_addr, "charlie");
    charlie.start().await?;
    charlie.register().await?;
    sleep(Duration::from_millis(300)).await;

    let bob_call_ids: SeenCallIds = Arc::new(Mutex::new(Vec::new()));
    let charlie_call_ids: SeenCallIds = Arc::new(Mutex::new(Vec::new()));
    let bob_pump = spawn_miss_then_answer_pump(bob.clone(), bob_call_ids.clone());
    let charlie_pump = spawn_miss_then_answer_pump(charlie.clone(), charlie_call_ids.clone());

    let mut caller = make_ua(proxy_addr, "alice");
    caller.start().await?;
    let offer = create_test_sdp(
        "127.0.0.1",
        portpicker::pick_unused_port().unwrap_or(30220),
        false,
    );
    let call = {
        let ua = caller.clone();
        tokio::spawn(async move { ua.make_call(QUEUE_NUMBER, Some(offer)).await })
    };
    let dialog = tokio::time::timeout(Duration::from_secs(15), call)
        .await
        .map_err(|_| anyhow!("caller did not settle within 15s"))?
        .map_err(|e| anyhow!("caller task failed: {e}"))?
        .expect("caller should reach the queue");

    let session_id = harness
        .server
        .wait_for_active_call(Duration::from_secs(5))
        .await
        .expect("queue call must be active");

    fn seen_invite_calls(seen: &[SeenCallIds]) -> Vec<String> {
        seen.iter()
            .flat_map(|s| s.lock().unwrap().clone())
            .collect()
    }
    let pumps = [bob_call_ids.clone(), charlie_call_ids.clone()];

    // ── 1. the FIRST INVITE carries the bare root id ─────────────────────
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let first_call_id = loop {
        let seen = seen_invite_calls(&pumps);
        if let Some(id) = seen.first() {
            break id.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no agent INVITE arrived; bob={:?} charlie={:?}",
            bob_call_ids.lock().unwrap(),
            charlie_call_ids.lock().unwrap()
        );
        sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        first_call_id, session_id,
        "the first agent-leg INVITE must carry the root session id as its SIP Call-ID"
    );

    // ── 2. the RE-DIAL INVITE carries `{root}-r2` ────────────────────────
    let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
    let redial_call_id = loop {
        let seen = seen_invite_calls(&pumps);
        if let Some(id) = seen.iter().find(|id| id.contains("-r")) {
            break id.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "queue never re-dialed after the miss; seen={seen:?}"
        );
        sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        redial_call_id,
        format!("{session_id}-r2"),
        "the re-dial INVITE must carry the -r2 Call-ID variant of the root session id"
    );

    // ── 3. the re-dialed agent answers and the queue bridges ─────────────
    wait_webhook_event(&capture, "queue_agent_connected", Duration::from_secs(30))
        .await
        .expect("the re-dialed agent answers → queue_agent_connected");
    let answered = wait_webhook_matching(
        &capture,
        "call_answered",
        |v| v["event"]["leg_role"].as_str() == Some("agent"),
        Duration::from_secs(10),
    )
    .await
    .expect("webhook must receive the answered leg's call_answered");
    assert_eq!(
        answered["call_id"].as_str(),
        Some(session_id.as_str()),
        "the answered (re-dialed) leg must report the root call_id: {answered}"
    );

    // ── 4. ONE call_id across the whole timeline (missed leg included) ───
    sleep(Duration::from_millis(800)).await;
    let drift: Vec<(String, String)> = {
        let events = capture.received.lock().unwrap();
        events
            .iter()
            .filter_map(|v| {
                let id = v["call_id"].as_str()?;
                (id != session_id).then(|| {
                    (
                        v["event_type"].as_str().unwrap_or("").to_string(),
                        id.to_string(),
                    )
                })
            })
            .collect()
    };
    assert!(
        drift.is_empty(),
        "every webhook must carry the root call_id, drifted={drift:?}:\n{}",
        render_timeline(&capture, &session_id)
    );

    eprintln!(
        "RWI webhook timeline for session {session_id} (miss → re-dial):\n{}",
        render_timeline(&capture, &session_id)
    );

    let _ = caller.hangup(&dialog).await;
    bob_pump.abort();
    charlie_pump.abort();
    let _ = bob.stop();
    let _ = charlie.stop();
    let _ = caller.stop();
    harness.server.stop();
    Ok(())
}

/// ── Scenario ⑤: client-side local 3-way merge (`consult-state=merged`) ─────
///
/// Contract (2026-12-08 vendor timing spec) over a REAL agent consult on the
/// real SIP + webhook path: the merge releases each consulted seat
/// (`call_consultation_released`, chairman + consulted agent) BEFORE the room
/// events; the room hangs on the MAIN call (`conference_created` + exactly
/// one `conference_member_joined`, `conference_mode=client_local`) attributed
/// to the chairman with the main call's direction; the existing consultation
/// enums stay untouched; and the room ends with ONE
/// `conference_member_left` whose `left_reason` names the business action.

/// Dialogs a UA answered, in arrival order — filled by the answer pump.
type DialogLog = Arc<Mutex<Vec<rsipstack::dialog::DialogId>>>;
/// `(SIP Call-ID, instant)` of every BYE a UA received — who ended the leg
/// and when (the safety net's evidence).
type EndedLog = Arc<Mutex<Vec<(String, std::time::Instant)>>>;

/// [`spawn_answer_pump`] that also records the answered dialogs and every
/// incoming BYE. It never hangs a call up on its own.
#[allow(clippy::type_complexity)]
fn spawn_answer_pump_logging(
    ua: TestUa,
    seen: SeenCallIds,
    dialogs: DialogLog,
    ended: EndedLog,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match ua.process_dialog_events().await {
                Ok(events) => {
                    for ev in events {
                        match ev {
                            TestUaEvent::IncomingCall(dialog_id, offer) => {
                                seen.lock().unwrap().push(dialog_id.call_id.clone());
                                dialogs.lock().unwrap().push(dialog_id.clone());
                                let _ = ua.ring_call(&dialog_id).await;
                                sleep(Duration::from_millis(200)).await;
                                let sdp = offer
                                    .as_deref()
                                    .map(|o| create_test_sdp_answer(o, "127.0.0.1", 0))
                                    .unwrap_or_else(|| create_test_sdp("127.0.0.1", 0, false));
                                let _ = ua.answer_call(&dialog_id, Some(sdp)).await;
                            }
                            TestUaEvent::CallTerminated(dialog_id) => {
                                ended.lock().unwrap().push((
                                    dialog_id.call_id.clone(),
                                    std::time::Instant::now(),
                                ));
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

async fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(50)).await;
    }
}

fn webhook_events_of(capture: &WebhookCapture, event_type: &str) -> Vec<serde_json::Value> {
    capture
        .received
        .lock()
        .unwrap()
        .iter()
        .filter(|v| v["event_type"].as_str() == Some(event_type))
        .cloned()
        .collect()
}

/// The display name the trusted `queue_agent_connected` event carries for an
/// agent — the reference for "agent_name must be this person or absent".
fn agent_display_name(capture: &WebhookCapture, agent_id: &str) -> Option<String> {
    capture
        .received
        .lock()
        .unwrap()
        .iter()
        .find(|v| {
            v["event_type"].as_str() == Some("queue_agent_connected")
                && v["event"]["agent_id"].as_str() == Some(agent_id)
        })
        .and_then(|v| v["event"]["agent_name"].as_str().map(str::to_string))
}

struct Local3WayRig {
    main_call_id: String,
    main_direction: String,
    consult_call_id: String,
    alice_main_dialog: rsipstack::dialog::DialogId,
    bob_main_dialog: rsipstack::dialog::DialogId,
    consult_dialog: rsipstack::dialog::DialogId,
    dave_ended: EndedLog,
    _bob_pump: tokio::task::JoinHandle<()>,
    _dave_pump: tokio::task::JoinHandle<()>,
}

/// A connected agent consult before any merge announcement: customer alice →
/// queue → bob (main call); busy bob self-dials the consult (UUI `leg=consult`)
/// → queue → dave. The merge edge is the caller's to drive.
struct StagedConsult {
    harness: ContractHarness,
    bob: TestUa,
    alice: TestUa,
    dave: TestUa,
    main_call_id: String,
    main_direction: String,
    consult_call_id: String,
    alice_main_dialog: rsipstack::dialog::DialogId,
    consult_dialog: rsipstack::dialog::DialogId,
    /// Dialogs bob answered, in arrival order: the main call is the first.
    bob_dialogs: DialogLog,
    dave_ended: EndedLog,
    _bob_pump: tokio::task::JoinHandle<()>,
    _dave_pump: tokio::task::JoinHandle<()>,
    bob_name: Option<String>,
    dave_name: Option<String>,
}

/// Steps ①–③ of [`merge_real_agent_consult`]: the calls up to the connected
/// consult, with nothing announced yet.
async fn stage_real_agent_consult(capture: &WebhookCapture) -> Result<StagedConsult> {

    let harness = start_harness(capture).await?;
    let proxy_addr = harness.server.proxy_addr;

    let mut bob = make_ua(proxy_addr, "bob");
    bob.start().await?;
    bob.register().await?;
    let bob_seen: SeenCallIds = Arc::new(Mutex::new(Vec::new()));
    let bob_dialogs: DialogLog = Arc::new(Mutex::new(Vec::new()));
    let bob_pump = spawn_answer_pump_logging(
        bob.clone(),
        bob_seen.clone(),
        bob_dialogs.clone(),
        Arc::new(Mutex::new(Vec::new())),
    );

    let mut alice = make_ua(proxy_addr, "alice");
    alice.start().await?;
    alice.register().await?;
    sleep(Duration::from_millis(300)).await;

    // 1) Main call: customer alice → queue → bob answers → bob busy.
    let offer =
        create_test_sdp("127.0.0.1", portpicker::pick_unused_port().unwrap_or(30270), false);
    let alice_main_dialog = alice.make_call(QUEUE_NUMBER, Some(offer)).await?;
    assert!(
        wait_until(Duration::from_secs(15), || !bob_seen.lock().unwrap().is_empty()).await,
        "queue never dispatched bob"
    );
    let connected = wait_webhook_matching(
        capture,
        "queue_agent_connected",
        |v| v["event"]["agent_id"].as_str() == Some("bob"),
        Duration::from_secs(10),
    )
    .await
    .expect("bob must be connected on the main call");
    let main_call_id = connected["call_id"].as_str().unwrap().to_string();
    harness
        .cc_registry
        .update_status(
            "bob",
            rustpbx::addons::cc::agent::AgentStatus::Busy {
                call_id: main_call_id.clone(),
                since: std::time::Instant::now(),
            },
        )
        .await?;

    // 2) The consulted agent joins the skill group only now, so the first
    // dispatch deterministically hits bob.
    harness
        .cc_registry
        .register("dave".to_string(), vec!["support".to_string()], 1)
        .await?;
    harness
        .cc_registry
        .update_status("dave", rustpbx::addons::cc::agent::AgentStatus::Idle)
        .await?;
    let mut dave = make_ua(proxy_addr, "dave");
    dave.start().await?;
    dave.register().await?;
    let dave_seen: SeenCallIds = Arc::new(Mutex::new(Vec::new()));
    let dave_dialogs: DialogLog = Arc::new(Mutex::new(Vec::new()));
    let dave_ended: EndedLog = Arc::new(Mutex::new(Vec::new()));
    let dave_pump =
        spawn_answer_pump_logging(dave.clone(), dave_seen.clone(), dave_dialogs.clone(), dave_ended.clone());

    // 3) Busy bob self-dials the consult (device UUI `leg=consult`) → queue
    // dispatches dave → the originator's stage reaches `connected`.
    let consult_offer =
        create_test_sdp("127.0.0.1", portpicker::pick_unused_port().unwrap_or(30271), false);
    let consult_dialog = bob
        .make_call_with_headers(
            QUEUE_NUMBER,
            Some(consult_offer),
            vec![(
                "User-to-User".to_string(),
                "self-dial;encoding=ascii;purpose=call-center;leg=consult".to_string(),
            )],
        )
        .await?;
    assert!(
        wait_until(Duration::from_secs(15), || !dave_seen.lock().unwrap().is_empty()).await,
        "queue never dispatched dave on the consult"
    );
    let origin_connected = wait_webhook_matching(
        capture,
        "call_consultation_origin",
        |v| v["event"]["consultation_stage"].as_str() == Some("connected"),
        Duration::from_secs(10),
    )
    .await
    .expect("consult connected stage must be reported");
    let consult_call_id = origin_connected["event"]["call_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(main_call_id, consult_call_id, "consult connection is its own call");
    wait_webhook_matching(
        capture,
        "queue_agent_connected",
        |v| v["event"]["agent_id"].as_str() == Some("dave"),
        Duration::from_secs(10),
    )
    .await
    .expect("dave must be connected on the consult");
    let main_direction = {
        let events = capture.received.lock().unwrap();
        events
            .iter()
            .find(|v| {
                v["event_type"].as_str() == Some("call_created")
                    && v["call_id"].as_str() == Some(main_call_id.as_str())
            })
            .and_then(|v| v["event"]["direction"].as_str().map(str::to_string))
            .expect("the main call's call_created carries its direction")
    };
    let bob_name = agent_display_name(capture, "bob");
    let dave_name = agent_display_name(capture, "dave");
    assert_ne!(bob_name.as_deref(), dave_name.as_deref(), "distinct display names");
    sleep(Duration::from_millis(400)).await;
    Ok(StagedConsult {
        harness,
        bob,
        alice,
        dave,
        main_call_id,
        main_direction,
        consult_call_id,
        alice_main_dialog,
        consult_dialog,
        bob_dialogs,
        dave_ended,
        _bob_pump: bob_pump,
        _dave_pump: dave_pump,
        bob_name,
        dave_name,
    })
}

/// Steps ①–② of the vendor flow on a real agent consult, with the merge-edge
/// contract asserted: customer alice → queue → bob (main call); busy bob
/// self-dials the consult (UUI `leg=consult`) → queue → dave; the merge
/// marker rides the consult dialog.
async fn merge_real_agent_consult(
    capture: &WebhookCapture,
) -> Result<(ContractHarness, TestUa, TestUa, TestUa, Local3WayRig)> {
    let StagedConsult {
        harness,
        bob,
        alice,
        dave,
        main_call_id,
        main_direction,
        consult_call_id,
        alice_main_dialog,
        consult_dialog,
        bob_dialogs,
        dave_ended,
        _bob_pump: bob_pump,
        _dave_pump: dave_pump,
        bob_name,
        dave_name,
    } = stage_real_agent_consult(capture).await?;

    // 4) The merge announcement rides the consult dialog.
    bob.send_update_with_headers(
        &consult_dialog,
        vec![rsipstack::sip::Header::UserToUser(
            "consult-state=merged;conference-scope=local".into(),
        )],
    )
    .await?;

    // 2.1 — one seat release per consulted seat, on the consult face.
    assert!(
        wait_until(Duration::from_secs(10), || {
            webhook_events_of(capture, "call_consultation_released").len() >= 2
        })
        .await,
        "the merge must release both seats"
    );
    let releases = webhook_events_of(capture, "call_consultation_released");
    assert_eq!(releases.len(), 2, "exactly one release per seat: {releases:?}");
    let mut seats = Vec::new();
    for event in &releases {
        let e = &event["event"];
        for key in ["call_id", "session_id", "consult_session_id"] {
            assert_eq!(e[key].as_str(), Some(consult_call_id.as_str()), "{key}: {event}");
        }
        assert_eq!(e["consult_parent_session_id"].as_str(), Some(main_call_id.as_str()));
        assert_eq!(e["leg_role"].as_str(), Some("agent"), "vendor 2.1 leg_role: {event}");
        assert_eq!(e["direction"].as_str(), Some("outbound"), "vendor 2.1 direction: {event}");
        assert_eq!(e["release_reason"].as_str(), Some("conference_merge"));
        let agent = e["agent_id"].as_str().unwrap().to_string();
        let expected_name = if agent == "bob" { &bob_name } else { &dave_name };
        if let Some(name) = e["agent_name"].as_str() {
            assert_eq!(
                expected_name.as_deref(),
                Some(name),
                "agent_name must be the same person as agent_id: {event}"
            );
        }
        seats.push(agent);
    }
    seats.sort();
    assert_eq!(seats, vec!["bob".to_string(), "dave".to_string()]);

    // 2.2 — the room hangs on the MAIN call, attributed to the chairman.
    let created = wait_webhook_event(capture, "conference_created", Duration::from_secs(10))
        .await
        .expect("room creation must be reported");
    let room = &created["event"];
    assert_eq!(room["call_id"].as_str(), Some(main_call_id.as_str()), "{created}");
    assert_eq!(room["session_id"].as_str(), Some(main_call_id.as_str()));
    assert_eq!(room["consult_session_id"].as_str(), Some(consult_call_id.as_str()));
    assert_eq!(room["consult_parent_session_id"].as_str(), Some(main_call_id.as_str()));
    assert_eq!(room["conference_mode"].as_str(), Some("client_local"));
    assert_eq!(room["agent_id"].as_str(), Some("bob"), "chairman attribution: {created}");
    if let (Some(expected), Some(name)) = (&bob_name, room["agent_name"].as_str()) {
        assert_eq!(expected, name, "agent_name pairs with agent_id: {created}");
    }
    assert_eq!(
        room["direction"].as_str(),
        Some(main_direction.as_str()),
        "the room carries the MAIN call direction: {created}"
    );
    assert_eq!(
        room["conf_id"].as_str(),
        Some(format!("consult-{consult_call_id}").as_str())
    );
    assert_eq!(
        created["call_id"].as_str(),
        Some(main_call_id.as_str()),
        "top-level call_id is the main call (owner routing): {created}"
    );
    sleep(Duration::from_millis(500)).await;
    let joined = webhook_events_of(capture, "conference_member_joined");
    assert_eq!(joined.len(), 1, "exactly one member add per merge: {joined:?}");
    let member = &joined[0]["event"];
    assert_eq!(member["call_id"].as_str(), Some(main_call_id.as_str()));
    assert_eq!(member["session_id"].as_str(), Some(main_call_id.as_str()));
    assert_eq!(member["agent_id"].as_str(), Some("bob"));
    assert_eq!(member["direction"].as_str(), Some(main_direction.as_str()));
    assert_eq!(member["member_role"].as_str(), Some("third_party"));
    assert_eq!(member["member_agent_id"].as_str(), Some("dave"));
    assert_eq!(member["leg_role"].as_str(), Some("agent"));
    assert!(member["leg_id"].is_string(), "the member leg is identified: {joined:?}");
    assert_eq!(member["conference_mode"].as_str(), Some("client_local"));

    // Enum guard (P0-1) + ordering (releases strictly before the room).
    {
        let events = capture.received.lock().unwrap();
        for v in events.iter() {
            assert_ne!(v["event"]["consultation_stage"].as_str(), Some("merged"), "{v}");
            assert_ne!(v["event"]["consultation_outcome"].as_str(), Some("merged"), "{v}");
        }
        let created_at = events
            .iter()
            .position(|v| v["event_type"].as_str() == Some("conference_created"))
            .expect("created");
        for (at, v) in events.iter().enumerate() {
            if v["event_type"].as_str() == Some("call_consultation_released") {
                assert!(at < created_at, "releases precede the room events: at={at} created={created_at}");
            }
        }
    }

    let bob_main_dialog = bob_dialogs.lock().unwrap()[0].clone();
    Ok((
        harness,
        bob,
        alice,
        dave,
        Local3WayRig {
            main_call_id,
            main_direction,
            consult_call_id,
            alice_main_dialog,
            bob_main_dialog,
            consult_dialog,
            dave_ended,
            _bob_pump: bob_pump,
            _dave_pump: dave_pump,
        },
    ))
}

/// The single room deletion of a scenario: exactly one `conference_member_left`,
/// on the main call, with the action's reason and attribution, self-contained
/// ids and direction.
#[allow(clippy::too_many_arguments)]
fn assert_room_deletion(
    capture: &WebhookCapture,
    rig: &Local3WayRig,
    left_reason: &str,
    agent_id: &str,
    agent_name: Option<&str>,
    member_leg: bool,
) -> serde_json::Value {
    let lefts = webhook_events_of(capture, "conference_member_left");
    assert_eq!(lefts.len(), 1, "exactly one member_left: {lefts:?}");
    let e = &lefts[0]["event"];
    assert_eq!(e["left_reason"].as_str(), Some(left_reason), "{lefts:?}");
    assert_eq!(e["agent_id"].as_str(), Some(agent_id));
    if let Some(name) = agent_name {
        assert_eq!(e["agent_name"].as_str(), Some(name), "paired name: {lefts:?}");
    }
    for key in ["call_id", "session_id"] {
        assert_eq!(e[key].as_str(), Some(rig.main_call_id.as_str()), "{key}: {lefts:?}");
    }
    assert_eq!(e["consult_session_id"].as_str(), Some(rig.consult_call_id.as_str()));
    assert_eq!(e["consult_parent_session_id"].as_str(), Some(rig.main_call_id.as_str()));
    assert_eq!(e["direction"].as_str(), Some(rig.main_direction.as_str()));
    assert_eq!(e["conference_mode"].as_str(), Some("client_local"));
    if member_leg {
        assert!(e["leg_id"].is_string(), "member leg identified: {lefts:?}");
    } else {
        assert!(e.get("leg_id").is_none(), "room-level deletion carries no leg: {lefts:?}");
    }
    lefts[0].clone()
}

/// The consulted agent's real leg release: present and NOT marked as a
/// duplicate (vendor P1-1: B's release must survive the suppression).
async fn wait_third_party_leg_release(
    capture: &WebhookCapture,
    rig: &Local3WayRig,
) -> serde_json::Value {
    let release = wait_webhook_matching(
        capture,
        "call_hangup",
        |v| {
            v["event"]["agent_id"].as_str() == Some("dave")
                && v["event"]["scope"].as_str() == Some("leg")
                && v["event"]["leg_role"].as_str() == Some("agent")
        },
        Duration::from_secs(10),
    )
    .await
    .unwrap_or_else(|| panic!("dave's real leg release must be reported"));
    assert_ne!(
        release["event"]["consult_released_at_merge"],
        serde_json::Value::Bool(true),
        "the third party's real release is never suppressed: {release}"
    );
    assert_eq!(
        release["event"]["call_id"].as_str(),
        Some(rig.consult_call_id.as_str())
    );
    release
}

/// The chairman's physical consult-leg facts after the merge are duplicates
/// of the merge-edge release: marked for consumer-side suppression, and the
/// event's agent_name (when present) is the chairman's own.
async fn wait_marked_chairman_origin_release(
    capture: &WebhookCapture,
    bob_name: Option<&str>,
) -> serde_json::Value {
    let released = wait_webhook_matching(
        capture,
        "call_consultation_origin",
        |v| v["event"]["consultation_stage"].as_str() == Some("released"),
        Duration::from_secs(10),
    )
    .await
    .expect("the chairman's physical consult-leg release must be reported");
    assert_eq!(released["event"]["agent_id"].as_str(), Some("bob"));
    assert_eq!(
        released["event"]["consult_released_at_merge"],
        serde_json::Value::Bool(true),
        "marked as a duplicate of the merge-edge release: {released}"
    );
    if let (Some(expected), Some(name)) = (bob_name, released["event"]["agent_name"].as_str()) {
        assert_eq!(expected, name, "same person or blank: {released}");
    }
    released
}

/// 2.1/2.2 over the real path: both seats released before the room, the room
/// on the main call, the enums untouched.
#[tokio::test]
async fn test_local_three_way_agent_consult_releases_seats_and_hangs_the_room_on_the_main_call() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();
    let capture = WebhookCapture::start().await;
    let (harness, bob, alice, dave, rig) = merge_real_agent_consult(&capture).await?;
    assert!(
        rig.dave_ended.lock().unwrap().is_empty(),
        "the merge keeps both physical calls up"
    );
    let _ = alice.hangup(&rig.alice_main_dialog).await;
    let _ = bob.hangup(&rig.consult_dialog).await;
    let _ = bob.stop();
    let _ = alice.stop();
    let _ = dave.stop();
    harness.server.stop();
    Ok(())
}

/// The announcement order of a device that declares the merge BEFORE resuming
/// its held main leg (restsend-call): over the real SIP + webhook path the
/// seat releases and the room go out first, and the chairman's resume is the
/// merge's retrieve — after the room, under the main call's id, with its
/// reason.
#[tokio::test]
async fn test_local_three_way_merge_first_resume_reports_the_reasoned_unheld_last() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();
    let capture = WebhookCapture::start().await;
    let StagedConsult {
        harness,
        bob,
        alice,
        dave,
        main_call_id,
        consult_call_id,
        alice_main_dialog,
        consult_dialog,
        bob_dialogs,
        ..
    } = stage_real_agent_consult(&capture).await?;
    let bob_main_dialog = bob_dialogs.lock().unwrap()[0].clone();

    // The chairman holds the main leg, then announces the merge.
    let hold_sdp = create_test_sdp(
        "127.0.0.1",
        portpicker::pick_unused_port().unwrap_or(30272),
        false,
    )
    .replace("a=sendrecv", "a=sendonly");
    bob.send_reinvite(&bob_main_dialog, Some(hold_sdp)).await?;
    wait_webhook_matching(
        &capture,
        "call_held",
        |v| v["call_id"].as_str() == Some(main_call_id.as_str()),
        Duration::from_secs(10),
    )
    .await
    .expect("the chairman's hold on the main call is reported");

    bob.send_update_with_headers(
        &consult_dialog,
        vec![rsipstack::sip::Header::UserToUser(
            "consult-state=merged;conference-scope=local".into(),
        )],
    )
    .await?;
    wait_webhook_event(&capture, "conference_member_joined", Duration::from_secs(10))
        .await
        .expect("the room is reported on the announcement");
    assert!(
        !webhook_events_of(&capture, "call_unheld")
            .iter()
            .any(|v| v["call_id"].as_str() == Some(main_call_id.as_str())),
        "no retrieve of the main call precedes its resume"
    );

    // The chairman resumes the main leg: the merge's own retrieve.
    let resume_sdp = create_test_sdp(
        "127.0.0.1",
        portpicker::pick_unused_port().unwrap_or(30273),
        false,
    );
    bob.send_reinvite(&bob_main_dialog, Some(resume_sdp)).await?;
    let unheld = wait_webhook_matching(
        &capture,
        "call_unheld",
        |v| v["event"]["unhold_reason"].as_str() == Some("conference_merge"),
        Duration::from_secs(10),
    )
    .await
    .expect("the merge retrieve is reported with its reason");
    let e = &unheld["event"];
    for key in ["call_id", "session_id"] {
        assert_eq!(e[key].as_str(), Some(main_call_id.as_str()), "{key}: {unheld}");
    }
    assert_eq!(unheld["call_id"].as_str(), Some(main_call_id.as_str()));
    assert_eq!(e["leg_role"].as_str(), Some("agent"));
    assert_eq!(e["merge_consult_session_id"].as_str(), Some(consult_call_id.as_str()));
    assert_eq!(e["conference_mode"].as_str(), Some("client_local"));
    assert_eq!(e["agent_id"].as_str(), Some("bob"));
    assert!(
        e["media_resumed_at"].as_str().is_some_and(|at| !at.is_empty()),
        "{unheld}"
    );
    {
        let events = capture.received.lock().unwrap();
        let at = |event_type: &str| {
            events
                .iter()
                .position(|v| v["event_type"].as_str() == Some(event_type))
                .unwrap_or_else(|| panic!("{event_type} must be reported"))
        };
        assert!(
            at("conference_member_joined") < at("call_unheld"),
            "the retrieve follows the room: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|v| v["event_type"].as_str() == Some("call_unheld"))
                .count(),
            1,
            "exactly one retrieve: {events:?}"
        );
    }

    let _ = alice.hangup(&alice_main_dialog).await;
    let _ = bob.hangup(&consult_dialog).await;
    let _ = bob.stop();
    let _ = alice.stop();
    let _ = dave.stop();
    harness.server.stop();
    Ok(())
}

/// A device that announced the merge, failed to resume its main leg and
/// retracts with `talk` (restsend-call compensation): the announced room ends
/// as a split, and a later resume of the main leg is a plain retrieve.
#[tokio::test]
async fn test_local_three_way_merge_announcement_retracted_by_talk_leaves_no_merge_retrieve() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();
    let capture = WebhookCapture::start().await;
    let StagedConsult {
        harness,
        bob,
        alice,
        dave,
        main_call_id,
        alice_main_dialog,
        consult_dialog,
        bob_dialogs,
        ..
    } = stage_real_agent_consult(&capture).await?;
    let bob_main_dialog = bob_dialogs.lock().unwrap()[0].clone();

    let hold_sdp = create_test_sdp(
        "127.0.0.1",
        portpicker::pick_unused_port().unwrap_or(30274),
        false,
    )
    .replace("a=sendrecv", "a=sendonly");
    bob.send_reinvite(&bob_main_dialog, Some(hold_sdp)).await?;
    wait_webhook_matching(
        &capture,
        "call_held",
        |v| v["call_id"].as_str() == Some(main_call_id.as_str()),
        Duration::from_secs(10),
    )
    .await
    .expect("the chairman's hold on the main call is reported");

    // The announcement, then the retraction: the resume never happened.
    bob.send_update_with_headers(
        &consult_dialog,
        vec![rsipstack::sip::Header::UserToUser(
            "consult-state=merged;conference-scope=local".into(),
        )],
    )
    .await?;
    wait_webhook_event(&capture, "conference_member_joined", Duration::from_secs(10))
        .await
        .expect("the room is reported on the announcement");
    bob.send_update_with_headers(
        &consult_dialog,
        vec![rsipstack::sip::Header::UserToUser(
            "consult-state=talk".into(),
        )],
    )
    .await?;
    let left = wait_webhook_event(&capture, "conference_member_left", Duration::from_secs(10))
        .await
        .expect("the retracted announcement ends the room");
    assert_eq!(
        left["event"]["left_reason"].as_str(),
        Some("conference_split"),
        "{left}"
    );
    assert_eq!(left["event"]["call_id"].as_str(), Some(main_call_id.as_str()));

    // A resume after the retraction is an ordinary retrieve.
    let resume_sdp = create_test_sdp(
        "127.0.0.1",
        portpicker::pick_unused_port().unwrap_or(30275),
        false,
    );
    bob.send_reinvite(&bob_main_dialog, Some(resume_sdp)).await?;
    let unheld = wait_webhook_matching(
        &capture,
        "call_unheld",
        |v| v["call_id"].as_str() == Some(main_call_id.as_str()),
        Duration::from_secs(10),
    )
    .await
    .expect("the later resume is reported");
    assert!(
        unheld["event"].get("unhold_reason").is_none(),
        "a retrieve after a retracted announcement is a plain one: {unheld}"
    );

    let _ = alice.hangup(&alice_main_dialog).await;
    let _ = bob.hangup(&consult_dialog).await;
    let _ = bob.stop();
    let _ = alice.stop();
    let _ = dave.stop();
    harness.server.stop();
    Ok(())
}

/// Fail closed: a merge marker on a call that is NOT a consult (no parent
/// linkage, no third party) synthesizes nothing — with or without the
/// client-local scope marker.
#[tokio::test]
async fn test_local_three_way_marker_without_a_consult_synthesizes_nothing() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();
    let capture = WebhookCapture::start().await;
    let harness = start_harness(&capture).await?;
    let proxy_addr = harness.server.proxy_addr;

    let mut bob = make_ua(proxy_addr, "bob");
    bob.start().await?;
    bob.register().await?;
    let bob_call_ids: SeenCallIds = Arc::new(Mutex::new(Vec::new()));
    let bob_pump = spawn_answer_pump(bob.clone(), bob_call_ids.clone());

    let mut alice = make_ua(proxy_addr, "alice");
    alice.start().await?;
    alice.register().await?;
    sleep(Duration::from_millis(300)).await;

    let offer = create_test_sdp(
        "127.0.0.1",
        portpicker::pick_unused_port().unwrap_or(30250),
        false,
    );
    let dialog = alice.make_call(QUEUE_NUMBER, Some(offer)).await?;
    assert!(
        wait_until(Duration::from_secs(15), || !bob_call_ids.lock().unwrap().is_empty()).await,
        "queue never dispatched bob"
    );
    sleep(Duration::from_millis(500)).await;
    for marker in [
        "consult-state=merged",
        "consult-state=merged;conference-scope=local",
    ] {
        alice
            .send_update_with_headers(
                &dialog,
                vec![rsipstack::sip::Header::UserToUser(marker.into())],
            )
            .await?;
    }
    sleep(Duration::from_millis(1200)).await;
    let synthesized: Vec<String> = capture
        .received
        .lock()
        .unwrap()
        .iter()
        .filter(|v| {
            v["event_type"]
                .as_str()
                .is_some_and(|t| t.starts_with("conference_") || t == "call_consultation_released")
        })
        .map(|v| v["event_type"].as_str().unwrap().to_string())
        .collect();
    assert!(
        synthesized.is_empty(),
        "no consult connection, no room: {synthesized:?}"
    );

    let _ = alice.hangup(&dialog).await;
    bob_pump.abort();
    let _ = bob.stop();
    let _ = alice.stop();
    harness.server.stop();
    Ok(())
}

/// Branch ③-1: the chairman pulls the third party out (hangs the consult
/// dialog only). ONE deletion attributed to the removed agent, B's real leg
/// release kept, the chairman's physical consult facts marked as duplicates,
/// the main call untouched — then U hangs up and the chairman is released on
/// the main call (vendor scenario A, end to end).
#[tokio::test]
async fn test_local_three_way_chairman_removes_the_third_party() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();
    let capture = WebhookCapture::start().await;
    let (harness, bob, alice, dave, rig) = merge_real_agent_consult(&capture).await?;
    let dave_name = agent_display_name(&capture, "dave");
    let bob_name = agent_display_name(&capture, "bob");

    bob.hangup(&rig.consult_dialog).await?;
    wait_webhook_event(&capture, "conference_member_left", Duration::from_secs(10))
        .await
        .expect("the removal must be reported");
    sleep(Duration::from_millis(800)).await;
    assert_room_deletion(&capture, &rig, "third_party_removed", "dave", dave_name.as_deref(), true);
    wait_third_party_leg_release(&capture, &rig).await;
    wait_marked_chairman_origin_release(&capture, bob_name.as_deref()).await;
    assert!(
        wait_until(Duration::from_secs(5), || !rig.dave_ended.lock().unwrap().is_empty()).await,
        "the removed third party must receive the BYE"
    );
    {
        let events = capture.received.lock().unwrap();
        let chairman_released_on_main = events.iter().any(|v| {
            v["event_type"].as_str() == Some("call_hangup")
                && v["event"]["call_id"].as_str() == Some(rig.main_call_id.as_str())
                && v["event"]["agent_id"].as_str() == Some("bob")
        });
        assert!(!chairman_released_on_main, "A stays on the main call after removing B");
        assert_eq!(
            events
                .iter()
                .filter(|v| v["event_type"].as_str() == Some("conference_member_joined"))
                .count(),
            1
        );
    }

    // U hangs up → the chairman's release on the main call.
    alice.hangup(&rig.alice_main_dialog).await?;
    let chairman_release = wait_webhook_matching(
        &capture,
        "call_hangup",
        |v| {
            v["event"]["call_id"].as_str() == Some(rig.main_call_id.as_str())
                && v["event"]["agent_id"].as_str() == Some("bob")
                && v["event"]["scope"].as_str() == Some("leg")
                && v["event"]["leg_role"].as_str() == Some("agent")
        },
        Duration::from_secs(10),
    )
    .await
    .expect("U's hangup releases the chairman on the main call");
    assert_eq!(chairman_release["event"]["hangup_by"].as_str(), Some("caller"));

    let _ = bob.stop();
    let _ = alice.stop();
    let _ = dave.stop();
    harness.server.stop();
    Ok(())
}

/// Branch ③-3: the chairman hangs the whole call up (both merged dialogs).
/// ONE room-level deletion attributed to the chairman with `chairman_exit`,
/// B's real leg release kept.
#[tokio::test]
async fn test_local_three_way_chairman_hangup_reports_chairman_exit() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();
    let capture = WebhookCapture::start().await;
    let (harness, bob, alice, dave, rig) = merge_real_agent_consult(&capture).await?;
    let bob_name = agent_display_name(&capture, "bob");

    bob.hangup(&rig.bob_main_dialog).await?;
    bob.hangup(&rig.consult_dialog).await?;
    wait_webhook_event(&capture, "conference_member_left", Duration::from_secs(10))
        .await
        .expect("the chairman's exit must be reported");
    sleep(Duration::from_millis(800)).await;
    assert_room_deletion(&capture, &rig, "chairman_exit", "bob", bob_name.as_deref(), false);
    wait_third_party_leg_release(&capture, &rig).await;
    assert!(
        wait_until(Duration::from_secs(5), || !rig.dave_ended.lock().unwrap().is_empty()).await,
        "B is released with the chairman's exit"
    );

    let _ = alice.hangup(&rig.alice_main_dialog).await;
    let _ = bob.stop();
    let _ = alice.stop();
    let _ = dave.stop();
    harness.server.stop();
    Ok(())
}

/// Branch ③-4 / P0-4: the user hangs up FIRST while all three are on. Nobody
/// else hangs anything up — the server-side safety net must end the
/// consultation itself, after its grace window (the BYE reaches B late
/// enough to be the net's, and it does reach B: no member left hanging).
#[tokio::test]
async fn test_local_three_way_user_hangup_first_is_torn_down_by_the_safety_net() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();
    let capture = WebhookCapture::start().await;
    let (harness, bob, alice, dave, rig) = merge_real_agent_consult(&capture).await?;
    let bob_name = agent_display_name(&capture, "bob");

    let user_hungup_at = std::time::Instant::now();
    alice.hangup(&rig.alice_main_dialog).await?;
    // The production device reacts to the main call dying by dropping back
    // to the consult-only state at once: a `talk` edge on the consult dialog
    // within ~100ms of the user's BYE — before the safety net has polled.
    // (prd-cc 2026-12-09: that edge used to retire the net and the consulted
    // party stayed on the line.)
    sleep(Duration::from_millis(100)).await;
    bob.send_update_with_headers(
        &rig.consult_dialog,
        vec![rsipstack::sip::Header::UserToUser("consult-state=talk".into())],
    )
    .await?;

    wait_webhook_event(&capture, "conference_member_left", Duration::from_secs(10))
        .await
        .expect("the room must end with the user's hangup");
    assert!(
        wait_until(Duration::from_secs(10), || !rig.dave_ended.lock().unwrap().is_empty()).await,
        "the safety net must hang the consulted party up"
    );
    sleep(Duration::from_millis(800)).await;
    let bye_at = rig.dave_ended.lock().unwrap()[0].1;
    let elapsed = bye_at.duration_since(user_hungup_at);
    assert!(
        elapsed >= Duration::from_millis(1300),
        "the net honors its grace window before tearing the leg down: {elapsed:?}"
    );
    assert!(
        elapsed <= Duration::from_secs(8),
        "the net fires within poll + grace, not on some later timer: {elapsed:?}"
    );
    assert_room_deletion(&capture, &rig, "parent_call_ended", "bob", bob_name.as_deref(), false);
    wait_third_party_leg_release(&capture, &rig).await;
    wait_marked_chairman_origin_release(&capture, bob_name.as_deref()).await;

    let _ = bob.hangup(&rig.consult_dialog).await;
    let _ = bob.stop();
    let _ = alice.stop();
    let _ = dave.stop();
    harness.server.stop();
    Ok(())
}
