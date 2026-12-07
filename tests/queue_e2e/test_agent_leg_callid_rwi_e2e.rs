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
/// The caller announces the local-merge edge over the queue-dispatched agent
/// call. The PBX never creates a room — the terminal-hop queue session
/// synthesizes the conference event trio onto the REAL webhook JSON stream:
/// `conference_created` (call_id-routed, so `send_to_owner` accepts it), one
/// `conference_member_joined` per live leg with leg identity + role, and
/// per-leg `conference_member_left` as the call tears down. Agent
/// attribution (agent_id) rides the enrichment like on every call-scoped
/// event.
#[tokio::test]
async fn test_local_three_way_marker_synthesizes_conference_events() -> Result<()> {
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

    // alice → queue → bob answers.
    let offer = create_test_sdp(
        "127.0.0.1",
        portpicker::pick_unused_port().unwrap_or(30250),
        false,
    );
    let dialog = alice.make_call(QUEUE_NUMBER, Some(offer)).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while bob_call_ids.lock().unwrap().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "queue never dispatched bob"
        );
        sleep(Duration::from_millis(50)).await;
    }
    sleep(Duration::from_millis(500)).await;
    let session_id = harness
        .server
        .wait_for_active_call(Duration::from_secs(5))
        .await
        .expect("queue call must be active");
    let conf_id = format!("consult-{}", session_id);

    // The legacy presentation marker is also sent by the server-room path.
    alice.send_update_with_headers(&dialog, vec![
        rsipstack::sip::Header::UserToUser("consult-state=merged".into()),
    ]).await?;
    assert!(wait_webhook_event(&capture, "conference_created", Duration::from_millis(400))
        .await.is_none(), "the presentation marker alone cannot establish a local room");

    // The caller announces the local 3-way merge edge (bodyless in-dialog
    // UPDATE carrying the restsend marker).
    alice
        .send_update_with_headers(
            &dialog,
            vec![rsipstack::sip::Header::UserToUser(
                "consult-state=merged;conference-scope=local".into(),
            )],
        )
        .await?;

    // `conference_created` — routed by call_id (this is the field that keeps
    // `send_to_owner` from dropping the event) with the mixer-shaped conf id.
    let created = wait_webhook_event(&capture, "conference_created", Duration::from_secs(10))
        .await
        .expect("webhook must receive conference_created for the local 3-way merge");
    assert_eq!(
        created["event"]["conf_id"].as_str(),
        Some(conf_id.as_str()),
        "conf_id must be consult-{session_id}: {created}"
    );
    assert_eq!(
        created["event"]["call_id"].as_str(),
        Some(session_id.as_str()),
        "conference_created must carry the call id: {created}"
    );
    assert_eq!(
        created["call_id"].as_str(),
        Some(session_id.as_str()),
        "top-level call_id must be set (owner routing): {created}"
    );

    // One `conference_member_joined` per live leg: the caller leg and the
    // dispatched agent leg — with leg identity, role, and CC attribution.
    let caller_joined = wait_webhook_matching(
        &capture,
        "conference_member_joined",
        |v| v["event"]["leg_role"].as_str() == Some("caller"),
        Duration::from_secs(10),
    )
    .await
    .expect("webhook must receive the caller-leg member_joined");
    assert_eq!(caller_joined["event"]["conf_id"].as_str(), Some(conf_id.as_str()));
    assert_eq!(
        caller_joined["event"]["call_id"].as_str(),
        Some(session_id.as_str())
    );
    assert!(
        caller_joined["event"]["leg_id"].is_string(),
        "synthesized member carries leg_id: {caller_joined}"
    );
    let agent_joined = wait_webhook_matching(
        &capture,
        "conference_member_joined",
        |v| v["event"]["leg_role"].as_str() == Some("agent"),
        Duration::from_secs(10),
    )
    .await
    .expect("webhook must receive the agent-leg member_joined");
    assert_eq!(agent_joined["event"]["conf_id"].as_str(), Some(conf_id.as_str()));
    assert_eq!(
        agent_joined["event"]["agent_id"].as_str(),
        Some("bob"),
        "agent attribution enriches the synthesized event: {agent_joined}"
    );
    {
        let events = capture.received.lock().unwrap();
        let joined = events
            .iter()
            .filter(|v| v["event_type"].as_str() == Some("conference_member_joined"))
            .count();
        assert_eq!(joined, 2, "exactly one member_joined per leg: {joined}");
    }

    // The softphone returns to two separate dialogs without hanging up.
    alice.send_update_with_headers(&dialog, vec![
        rsipstack::sip::Header::UserToUser("consult-state=talk".into()),
    ]).await?;
    for role in ["caller", "agent"] {
        wait_webhook_matching(
            &capture,
            "conference_member_left",
            |v| v["event"]["leg_role"].as_str() == Some(role),
            Duration::from_secs(3),
        ).await.unwrap_or_else(|| panic!("retrieve must end membership for {role}"));
    }
    capture.received.lock().unwrap().retain(|v| {
        !v["event_type"].as_str().is_some_and(|event| event.starts_with("conference_"))
    });
    alice.send_update_with_headers(&dialog, vec![
        rsipstack::sip::Header::UserToUser("consult-state=merged;conference-scope=local".into()),
    ]).await?;
    wait_webhook_event(&capture, "conference_created", Duration::from_secs(3))
        .await.expect("re-merge on the same dialog must create a room again");

    // Teardown: per-leg `conference_member_left` (LegEnded handler and/or the
    // session-teardown sweep — exactly once per member either way).
    alice.hangup(&dialog).await?;
    for role in ["caller", "agent"] {
        let left = wait_webhook_matching(
            &capture,
            "conference_member_left",
            |v| v["event"]["leg_role"].as_str() == Some(role),
            Duration::from_secs(10),
        )
        .await
        .unwrap_or_else(|| {
            panic!("webhook must receive the {role}-leg conference_member_left")
        });
        assert_eq!(left["event"]["conf_id"].as_str(), Some(conf_id.as_str()));
        assert_eq!(left["event"]["call_id"].as_str(), Some(session_id.as_str()));
    }
    {
        let events = capture.received.lock().unwrap();
        let lefts = events
            .iter()
            .filter(|v| v["event_type"].as_str() == Some("conference_member_left"))
            .count();
        assert_eq!(lefts, 2, "exactly one member_left per member: {lefts}");
    }

    bob_pump.abort();
    let _ = bob.stop();
    let _ = alice.stop();
    harness.server.stop();
    Ok(())
}

/// 2026-12-02 vendor report acceptance #1-#3 over a REAL agent consult:
/// a busy queue agent self-dials the consult (UUI `leg=consult`), the queue
/// dispatches the consulted agent, and the originator's phone announces the
/// local 3-way merge on the consult dialog. The delivered webhook face must
/// then show `call_consultation_origin` stage=merged (chairman) and
/// `call_consultation_outcome` merged (consulted agent) BEFORE the room
/// events, and the synthesized family attributed to the chairman with the
/// MAIN call's (inbound) direction — winning over the meta enrichment that
/// would fill the consulted agent with the consult's outbound direction.
#[tokio::test]
async fn test_local_three_way_agent_consult_reports_merged_facts_and_chairman() -> Result<()> {
    let _ = tracing_subscriber::fmt().try_init();
    let capture = WebhookCapture::start().await;
    let harness = start_harness(&capture).await?;
    let proxy_addr = harness.server.proxy_addr;

    let mut bob = make_ua(proxy_addr, "bob");
    bob.start().await?;
    bob.register().await?;
    let bob_seen: SeenCallIds = Arc::new(Mutex::new(Vec::new()));
    let bob_pump = spawn_answer_pump(bob.clone(), bob_seen.clone());

    let mut alice = make_ua(proxy_addr, "alice");
    alice.start().await?;
    alice.register().await?;
    sleep(Duration::from_millis(300)).await;

    // 1) Main call: customer alice → queue → bob answers → bob busy.
    let offer =
        create_test_sdp("127.0.0.1", portpicker::pick_unused_port().unwrap_or(30270), false);
    alice.make_call(QUEUE_NUMBER, Some(offer)).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while bob_seen.lock().unwrap().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "queue never dispatched bob"
        );
        sleep(Duration::from_millis(50)).await;
    }
    wait_webhook_matching(
        &capture,
        "queue_agent_connected",
        |v| v["event"]["agent_id"].as_str() == Some("bob"),
        Duration::from_secs(10),
    )
    .await
    .expect("bob must be connected on the main call");
    let main_call_id = {
        let events = capture.received.lock().unwrap();
        events
            .iter()
            .find(|v| v["event_type"].as_str() == Some("queue_agent_connected"))
            .and_then(|v| v["call_id"].as_str().map(str::to_string))
            .expect("connected webhook carries the main call id")
    };
    // Presence lifecycle (Ringing → Busy) is owned by the CC session hooks
    // and covered by the cc addon's own tests; this e2e seeds the settled
    // Busy state so the consult flow starts from the production shape.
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
    // dispatch deterministically hit bob.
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
    let dave_pump = spawn_answer_pump(dave.clone(), dave_seen.clone());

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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while dave_seen.lock().unwrap().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "queue never dispatched dave on the consult"
        );
        sleep(Duration::from_millis(50)).await;
    }
    wait_webhook_matching(
        &capture,
        "call_consultation_origin",
        |v| v["event"]["consultation_stage"].as_str() == Some("connected"),
        Duration::from_secs(10),
    )
    .await
    .expect("consult connected stage must be reported");
    sleep(Duration::from_millis(400)).await;

    // 4) The merge announcement rides the consult dialog.
    bob.send_update_with_headers(
        &consult_dialog,
        vec![rsipstack::sip::Header::UserToUser(
            "consult-state=merged;conference-scope=local".into(),
        )],
    )
    .await?;

    // 5) merged facts before the room events, attribution to the chairman.
    let origin_merged = wait_webhook_matching(
        &capture,
        "call_consultation_origin",
        |v| v["event"]["consultation_stage"].as_str() == Some("merged"),
        Duration::from_secs(10),
    )
    .await
    .expect("the merge must advance the originator's dialog to stage=merged");
    assert_eq!(
        origin_merged["event"]["agent_id"].as_str(),
        Some("bob"),
        "chairman attribution on the merged stage: {origin_merged}"
    );
    let outcome_merged = wait_webhook_matching(
        &capture,
        "call_consultation_outcome",
        |v| v["event"]["consultation_outcome"].as_str() == Some("merged"),
        Duration::from_secs(10),
    )
    .await
    .expect("the consulted agent's merged disposition");
    assert_eq!(
        outcome_merged["event"]["agent_id"].as_str(),
        Some("dave"),
        "the consulted agent owns the merged disposition: {outcome_merged}"
    );

    // The main call's own direction is the expected conference direction —
    // whatever the topology (trunk-inbound customer or registered user
    // dialing the queue) reads back faithfully.
    let main_call_id = origin_merged["event"]["consult_parent_session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let expected_direction = {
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

    let created = wait_webhook_event(&capture, "conference_created", Duration::from_secs(10))
        .await
        .expect("room creation must be reported");
    assert_eq!(
        created["event"]["agent_id"].as_str(),
        Some("bob"),
        "chairman wins over the consulted-agent enrichment: {created}"
    );
    assert_eq!(
        created["event"]["direction"].as_str(),
        Some(expected_direction.as_str()),
        "the conference direction must be the MAIN call direction: {created}"
    );
    let consult_call_id = created["event"]["call_id"].as_str().unwrap().to_string();
    assert_ne!(
        main_call_id, consult_call_id,
        "the conference family must link the MAIN call, not itself"
    );

    // Capture-order: merged facts strictly before the room creation.
    {
        let events = capture.received.lock().unwrap();
        let position_of = |t: &str, stage: &str| {
            events
                .iter()
                .position(|v| {
                    v["event_type"].as_str() == Some(t)
                        && v["event"]["consultation_stage"].as_str() == Some(stage)
                        || (t == "call_consultation_outcome"
                            && v["event_type"].as_str() == Some(t)
                            && v["event"]["consultation_outcome"].as_str() == Some(stage))
                })
                .unwrap_or_else(|| panic!("{t}:{stage} missing from the capture"));
            events
                .iter()
                .position(|v| {
                    (v["event_type"].as_str() == Some("call_consultation_origin")
                        && v["event"]["consultation_stage"].as_str() == Some(stage))
                        || (v["event_type"].as_str() == Some("call_consultation_outcome")
                            && v["event"]["consultation_outcome"].as_str() == Some(stage))
                })
                .expect("{t}:{stage} missing")
        };
        let created_at = events
            .iter()
            .position(|v| v["event_type"].as_str() == Some("conference_created"))
            .expect("conference_created missing");
        let origin_at = position_of("call_consultation_origin", "merged");
        let outcome_at = position_of("call_consultation_outcome", "merged");
        assert!(
            origin_at < created_at && outcome_at < created_at,
            "merged facts must precede the room events: origin={origin_at} outcome={outcome_at} created={created_at}"
        );
    }

    // Member joins: one per live leg, chairman attribution on each.
    let joined: Vec<serde_json::Value> = {
        let events = capture.received.lock().unwrap();
        events
            .iter()
            .filter(|v| v["event_type"].as_str() == Some("conference_member_joined"))
            .cloned()
            .collect()
    };
    assert_eq!(joined.len(), 2, "one member_joined per live leg: {joined:?}");
    for event in &joined {
        assert_eq!(
            event["event"]["agent_id"].as_str(),
            Some("bob"),
            "joins are the chairman's business action: {event}"
        );
        assert_eq!(
            event["event"]["direction"].as_str(),
            Some(expected_direction.as_str()),
            "joins carry the main-call direction: {event}"
        );
    }

    bob_pump.abort();
    dave_pump.abort();
    let _ = bob.stop();
    let _ = alice.stop();
    let _ = dave.stop();
    harness.server.stop();
    Ok(())
}
