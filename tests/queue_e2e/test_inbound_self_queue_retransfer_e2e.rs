//! e2e: 呼入坐席 → 坐席接听 → **单步转自己的队列**，连续三轮。
//!
//! Scenario (production 2026-11-26, after the caller self-dispatch exclusion
//! was removed in a311308c): a customer calls the agent's extension DIRECTLY
//! (呼入), the agent answers, then single-step blind-transfers the customer
//! into their OWN skill-group queue. With the guard gone the queue dispatches
//! BACK to the transferor, who answers and transfers again — three rounds.
//!
//! Locked contracts (the regressions reported alongside the guard removal):
//!
//! 1. **Flow** — every cycle's dispatch reaches the transferor's own device
//!    (`queue_agent_connected` ×3, agent_id=bob), the whole thing stays ONE
//!    session (single CDR record, session_id constant across RWI events).
//! 2. **Recording per connect** — EVERY agent connect (the initial 呼入
//!    answer + each dispatch round) produces its own recording segment:
//!    4 connects → 4 `record_stopped` (`_bob.wav`), CDR `recorder[]` == 4,
//!    `recording_segments` == 4 × agent/bob, every file on disk.
//!    (Regression target: a mid-stream cycle losing the recording.)
//! 3. **Leg association per cycle** — every dispatched leg lands in the SAME
//!    call record: the CDR `legTimeline` carries events for each dispatched
//!    leg (distinct legs ≥ 4: customer + initial agent leg + 3 dispatch
//!    legs) and `sipLegRoles` is populated. (Regression target: the 3rd
//!    cycle losing the associated leg / sipflow.)

use anyhow::{Result, anyhow};
use rustpbx::addons::cc::acd::{AcdConfig, AcdEngine};
use rustpbx::addons::cc::agent::AgentRegistry as CcAgentRegistry;
use rustpbx::addons::cc::agent_registry_adapter::CcAgentRegistryAdapter;
use rustpbx::addons::cc::cc_call_session_hook::CcCallSessionHook;
use rustpbx::addons::cc::config::CcConfig;
use rustpbx::addons::cc::metrics::MetricsCollector;
use rustpbx::addons::cc::skill_group::CreateSkillGroupRequest;
use rustpbx::call::domain::CallCommand;
use rustpbx::call::user::SipUser;
use rustpbx::config::{LocatorWebhookConfig, ProxyConfig, RecordingPolicy};
use rustpbx::proxy::active_call_registry::ActiveProxyCallRegistry;
use rustpbx::proxy::routing::{
    MatchConditions, QueueDialMode, RouteAction, RouteQueueConfig, RouteQueueStrategyConfig,
    RouteQueueTargetConfig, RouteRule,
};
use rustpbx::rwi::{RwiGateway, RwiGatewayRef, webhook::start_rwi_webhook_handler};
use sea_orm::Database;
use sea_orm_migration::MigratorTrait;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::sleep;

use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::test_ua::{TestUa, TestUaEvent, create_test_sdp};
use crate::common::webhook_capture::WebhookCapture;

const QUEUE_NUMBER: &str = "9700";
const QUEUE_NAME: &str = "self_retransfer_q";
const SKILL_GROUP: &str = "sg_self_retransfer";
const AGENT: &str = "bob";
const CUSTOMER: &str = "caller";
/// 呼入后单步转自己队列的次数（第 1/2/3 次）。
const TRANSFER_ROUNDS: usize = 3;
/// 坐席连接（=录音段）总数：初始呼入接听 1 次 + 每轮回派接听 1 次。
const AGENT_CONNECTS: usize = 1 + TRANSFER_ROUNDS;
/// 事后整理时长：每轮转出后坐席进 wrapup，到期回 idle，队列的下一次
/// 轮询才会把电话派回给他（与生产"事后整理→空闲后派发"一致）。
const WRAPUP_SECS: u64 = 2;

const WEBHOOK_EVENTS: &[&str] = &[
    "call_created",
    "call_ringing",
    "call_answered",
    "call_hangup",
    "queue_joined",
    "queue_agent_offered",
    "queue_agent_connected",
    "queue_left",
    "call_transferred",
    "record_stopped",
];

fn proxy_config(record_path: &str) -> ProxyConfig {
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
    config.ensure_user = Some(false);
    config.enable_latching = false;
    // Anchored media, mirrors the acceptance topology.
    config.media_proxy = rustpbx::config::MediaProxyMode::All;
    // CTI transfer-target legs resolve through the route table.
    config.route_originated_calls = true;

    // Recording policy: enabled for cc agent segments, NO auto start —
    // every agent connect must open exactly one segment.
    config.recording = Some(RecordingPolicy {
        enabled: Some(true),
        auto_start: Some(false),
        path: Some(record_path.to_string()),
        ..Default::default()
    });

    config.queues.insert(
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

    config.routes = Some(vec![RouteRule {
        name: "route_to_self_retransfer_queue".to_string(),
        priority: 10,
        match_conditions: MatchConditions {
            to_user: Some(QUEUE_NUMBER.to_string()),
            ..Default::default()
        },
        action: RouteAction {
            action: Some("queue".to_string()),
            queue: Some(QUEUE_NAME.to_string()),
            ..Default::default()
        },
        ..Default::default()
    }]);

    config
}

struct Harness {
    server: E2eTestServer,
    _record_dir: tempfile::TempDir,
}

async fn start_harness(capture: &WebhookCapture) -> Result<Harness> {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    rustpbx::addons::cc::migration::Migrator::up(&db, None).await.unwrap();

    rustpbx::addons::cc::skill_group::create_skill_group(
        &db,
        CreateSkillGroupRequest {
            skill_group_id: SKILL_GROUP.to_string(),
            display_name: Some("Self Retransfer Q".to_string()),
            skills_required: vec!["support".to_string()],
            overflow_groups: vec![],
            sla_target_secs: 30,
            max_wait_secs: 120,
            metadata: Some(serde_json::json!({ "wrapup_time_secs": WRAPUP_SECS })),
        },
    )
    .await
    .unwrap();

    let cc_registry = Arc::new(CcAgentRegistry::with_db(db.clone()));
    // The agent is the queue's ONLY member: after the transfer the queue's
    // only possible dispatch target is the transferor himself.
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

    let call_registry_container: Arc<
        tokio::sync::RwLock<Option<Arc<ActiveProxyCallRegistry>>>,
    > = Arc::new(tokio::sync::RwLock::new(None));
    let session_hook = CcCallSessionHook::new(cc_registry.clone(), Arc::new(MetricsCollector::new()))
        // Production default: `[recording] record_on_agent_connect = true`.
        .with_cc_config(Arc::new(CcConfig::default()))
        // The wrapup duration resolves from skill-group metadata through the
        // addon DB — without it the direct-inbound leg falls back to
        // DEFAULT_WRAPUP_SECS (99999s) and the agent never returns to Idle.
        .with_db(db.clone())
        .with_call_registry_shared(call_registry_container.clone());

    let record_dir = tempfile::tempdir()?;
    let config = proxy_config(&record_dir.path().to_string_lossy());
    let users = vec![
        // Passwords MUST match `E2eTestServer::create_ua`'s mapping.
        SipUser {
            id: 1,
            username: AGENT.to_string(),
            password: Some("password456".to_string()),
            enabled: true,
            realm: Some("127.0.0.1".to_string()),
            ..Default::default()
        },
        SipUser {
            id: 2,
            username: CUSTOMER.to_string(),
            password: Some("password".to_string()),
            enabled: true,
            realm: Some("127.0.0.1".to_string()),
            ..Default::default()
        },
    ];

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

    let server = E2eTestServer::start_with_inject(
        config,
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
    *call_registry_container.write().await = Some(server.registry.clone());

    Ok(Harness {
        server,
        _record_dir: record_dir,
    })
}

/// Agent device loop: RING + ANSWER every incoming call (the direct 呼入
/// first, then each queue dispatch back to the same device), tracking the
/// number of established dialogs.
fn spawn_answer_pump(ua: TestUa, established: Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::Ordering;
    tokio::spawn(async move {
        let media_port = portpicker::pick_unused_port().unwrap_or(26100);
        loop {
            match ua.process_dialog_events().await {
                Ok(events) => {
                    for ev in events {
                        if let TestUaEvent::IncomingCall(dialog_id, offer) = ev {
                            let _ = ua.ring_call(&dialog_id).await;
                            sleep(Duration::from_millis(200)).await;
                            let sdp = offer
                                .as_deref()
                                .map(|o| {
                                    crate::common::test_ua::create_test_sdp_answer(
                                        o, "127.0.0.1", media_port,
                                    )
                                })
                                .unwrap_or_else(|| {
                                    create_test_sdp("127.0.0.1", media_port, false)
                                });
                            if ua.answer_call(&dialog_id, Some(sdp)).await.is_ok() {
                                established.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
                Err(_) => break,
            }
            sleep(Duration::from_millis(20)).await;
        }
    });
}

fn count_events(capture: &WebhookCapture, event_type: &str) -> usize {
    capture
        .received
        .lock()
        .unwrap()
        .iter()
        .filter(|v| v["event_type"].as_str() == Some(event_type))
        .count()
}

async fn wait_connected_round(
    capture: &WebhookCapture,
    round: usize,
    session_id: &str,
    window: Duration,
    label: &str,
) -> Result<()> {
    let deadline = Instant::now() + window;
    loop {
        anyhow::ensure!(
            Instant::now() < deadline,
            "{label}: round {round} connect not observed within {window:?}"
        );
        let connected = capture
            .received
            .lock()
            .unwrap()
            .iter()
            .filter(|v| {
                v["event_type"].as_str() == Some("queue_agent_connected")
                    && v["event"]["agent_id"].as_str() == Some(AGENT)
            })
            .count();
        if connected >= round {
            // Every dispatched leg must keep the ROOT session id — the
            // sipflow/call-record association contract.
            let sessions: Vec<String> = capture
                .received
                .lock()
                .unwrap()
                .iter()
                .filter(|v| {
                    v["event_type"].as_str() == Some("queue_agent_connected")
                        && v["event"]["agent_id"].as_str() == Some(AGENT)
                })
                .filter_map(|v| v["event"]["session_id"].as_str().map(String::from))
                .collect();
            anyhow::ensure!(
                sessions.iter().all(|s| s == session_id),
                "{label}: dispatched legs lost the root session association: {sessions:?} vs {session_id}"
            );
            return Ok(());
        }
        sleep(Duration::from_millis(50)).await;
    }
}

fn collect_wavs(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_wavs(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "wav") {
            out.push(path);
        }
    }
}

/// Full SIP session + queue + recording chain on a big-stack worker thread
/// (debug builds need more than the default 2 MiB tokio thread stack; the
/// production binary runs 8 MiB, see src/bin/rustpbx.rs).
fn run_with_big_stack<F>(fut: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_stack_size(32 * 1024 * 1024)
        .build()
        .expect("failed to build test runtime");
    rt.block_on(async move {
        tokio::spawn(fut).await.expect("test task panicked");
    });
}

/// 呼入 → 坐席接听 → 单步转自己的队列 ×3：flow / recording / leg 关联三轮全保持。
#[test]
#[cfg(feature = "addon-cc")]
fn e2e_inbound_self_queue_retransfer_keeps_recording_and_legs_per_round() {
    run_with_big_stack(e2e_inbound_self_queue_retransfer_impl());
}

async fn e2e_inbound_self_queue_retransfer_impl() {
    let _ = tracing_subscriber::fmt().try_init();

    let capture = WebhookCapture::start().await;
    let harness = start_harness(&capture).await.unwrap();
    let sdp = create_test_sdp("127.0.0.1", 26200, false);

    let customer = harness.server.create_ua(CUSTOMER).await.unwrap();
    let agent = harness.server.create_ua(AGENT).await.unwrap();
    let established = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    spawn_answer_pump(agent.clone(), established.clone());
    sleep(Duration::from_millis(300)).await;

    // ── 呼入：customer 直拨坐席分机，坐席接听 ─────────────────────────────
    let customer_dialog = customer
        .make_call(AGENT, Some(sdp.clone()))
        .await
        .unwrap();
    let established_deadline = Instant::now() + Duration::from_secs(8);
    while established.load(std::sync::atomic::Ordering::Relaxed) < 1
        && Instant::now() < established_deadline
    {
        sleep(Duration::from_millis(30)).await;
    }
    assert!(
        established.load(std::sync::atomic::Ordering::Relaxed) >= 1,
        "the agent must answer the direct inbound call"
    );
    sleep(Duration::from_millis(600)).await; // attribution hooks settle

    let root_session_id = harness
        .server
        .get_active_calls()
        .first()
        .map(|c| c.session_id.clone())
        .ok_or_else(|| anyhow!("active session must exist after the inbound call"))
        .unwrap();

    // ONE session handle drives every transfer round (session-scoped).
    let handle = harness
        .server
        .registry
        .get_handle_by_call_id(&customer_dialog.call_id)
        .ok_or_else(|| anyhow!("customer call-id must resolve to its owner session"))
        .unwrap();

    // ── 单步转自己的队列 ×3 ────────────────────────────────────────────────
    for round in 1..=TRANSFER_ROUNDS {
        handle
            .send_command(CallCommand::BlindTransferCustomer {
                target: format!("queue:skill-group:{SKILL_GROUP}"),
                headers: Default::default(),
                application_only: false,
                operator_agent: None,
                operator_leg_hint: None,
                completion: None,
            })
            .expect("transfer command dispatch");

        wait_connected_round(
            &capture,
            round,
            &root_session_id,
            Duration::from_secs(15),
            "queue dispatch must reach the transferor's own device",
        )
        .await
        .unwrap();

        // The agent device must be ON the call in this round (answered).
        let established_deadline = Instant::now() + Duration::from_secs(8);
        while established.load(std::sync::atomic::Ordering::Relaxed) < round + 1
            && Instant::now() < established_deadline
        {
            sleep(Duration::from_millis(30)).await;
        }
        assert!(
            established.load(std::sync::atomic::Ordering::Relaxed) > round,
            "round {round}: the re-dispatched call must be answered by the agent device"
        );
        sleep(Duration::from_millis(500)).await; // recording segment settles
    }

    // ── 收尾：customer 挂机，会话级 call_hangup ───────────────────────────
    customer.hangup(&customer_dialog).await.unwrap();
    let hangup_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let ended = capture
            .received
            .lock()
            .unwrap()
            .iter()
            .any(|v| {
                v["event_type"].as_str() == Some("call_hangup")
                    && v["event"]["leg_id"].is_null()
                    && v["event"]["session_id"].as_str() == Some(root_session_id.as_str())
            });
        if ended || tokio::time::Instant::now() >= hangup_deadline {
            assert!(
                ended,
                "the session must end cleanly after the customer hangs up"
            );
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }

    // ══ 契约 1：flow — 三轮全部回派到坐席本人 ════════════════════════════
    let connected_rounds = count_events(&capture, "queue_agent_connected");
    assert_eq!(
        connected_rounds, TRANSFER_ROUNDS,
        "each transfer round must produce exactly one dispatch-connect"
    );

    // ══ 契约 2：recording — 每次坐席连接（呼入 + 每轮回派）各一个录音段 ════
    let stopped = count_events(&capture, "record_stopped");
    assert_eq!(
        stopped, AGENT_CONNECTS,
        "every agent connect (initial + each dispatch round) must close its own recording segment (got {stopped})"
    );
    let mut wavs = Vec::new();
    collect_wavs(harness._record_dir.path(), &mut wavs);
    assert_eq!(
        wavs.len(),
        AGENT_CONNECTS,
        "every connect must leave exactly one agent wav on disk: {wavs:?}"
    );
    for wav in &wavs {
        assert!(
            wav.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(&format!("_{AGENT}.wav"))),
            "each wav must be an agent segment: {}",
            wav.display()
        );
    }

    // ══ 契约 3：leg 关联 — 每一轮的派发腿都在同一通通话记录里 ═════════════
    let records = harness
        .server
        .cdr_capture
        .wait_for_records(1, Duration::from_secs(10))
        .await
        .ok_or_else(|| anyhow!("CDR must be generated"))
        .unwrap();
    assert_eq!(
        records.len(),
        1,
        "the whole 呼入+3×单步转 flow must stay ONE call record (session continuity)"
    );
    let record = &records[0];

    // Recording contract in the CDR.
    assert_eq!(
        record.recorder.len(),
        AGENT_CONNECTS,
        "CDR recorder[] must carry every agent connect's segment: {:?}",
        record.recorder
    );
    for media in &record.recorder {
        assert!(
            std::path::Path::new(&media.path).exists(),
            "recorded segment must exist on disk: {}",
            media.path
        );
    }
    let segments = record
        .details
        .metadata
        .as_ref()
        .and_then(|m| m.get("recording_segments"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        segments.len(),
        AGENT_CONNECTS,
        "recording_segments must cover every agent connect: {segments:?}"
    );
    for seg in &segments {
        assert_eq!(seg["segmentType"].as_str(), Some("agent"), "{seg:?}");
        assert_eq!(seg["label"].as_str(), Some(AGENT), "{seg:?}");
    }

    // Leg association: every dispatched leg must appear in the SAME call
    // record's leg timeline. The initial pair is named ("caller" / "callee");
    // each queue dispatch adds its own UUID leg — exactly one per round.
    let mut legs: std::collections::HashSet<String> = std::collections::HashSet::new();
    for ev in &record.leg_timeline.events {
        legs.insert(ev.leg_id.clone());
    }
    assert!(
        legs.contains("caller") && legs.contains("callee"),
        "leg_timeline must carry the initial caller/agent legs: {legs:?}"
    );
    let dispatched_legs: Vec<&String> = legs
        .iter()
        .filter(|l| l.as_str() != "caller" && l.as_str() != "callee")
        .collect();
    assert_eq!(
        dispatched_legs.len(),
        TRANSFER_ROUNDS,
        "leg_timeline must associate every round's dispatched leg (one per transfer): {legs:?}"
    );
    assert!(
        !record.sip_leg_roles.is_empty(),
        "sip_leg_roles must be populated for the call's legs"
    );

    harness.server.stop();
}
