//! Cross-node queue dispatch must carry the CURRENT queue access's business
//! data on the agent leg's callbacks (production 2026-12-10/11: `call_answered`
//! went out with a GVPID older than — or an EMPTY `user_data` vs — the paired
//! `queue_agent_connected`).
//!
//! A call re-enters the IVR while its root is still live, so the queue runs
//! in a routing session that is NOT the logical root. The data of the current
//! queue access is written to that routing session; the root still holds the
//! data of the first IVR entry. The agent is registered on the other node, so
//! the agent leg is a peer-dispatched child session with an id of its own.
//!
//! Two shapes:
//! 1. `replicated` — both replicas reached the agent node before dispatch:
//!    the routing-session layer of the lookup wins (stale-root regression
//!    guard for the 2026-12-10 lookup fix);
//! 2. `carry` — the routing session's replica NEVER lands on the agent node
//!    (fire-and-forget replication racing an immediate dispatch): only the
//!    dispatch INVITE's frozen carry can provide the value. Without the carry
//!    the callbacks fall back to the root's older value — RED pre-carry.
//!
//! Pins (both shapes):
//! 1. the queue-side callback and the agent-side callback carry the SAME
//!    `user_data`;
//! 2. the agent leg keeps that context on its terminal events after the
//!    routing session's data was removed on the agent node (the routing
//!    session ends first when the caller hangs up);
//! 3. the deferred removal is released once the leg is gone.
//!
//! Replication itself is not exercised: the replicas are applied to the
//! agent node directly, exactly as `apply_remote_user_data` lands them in
//! production, so the tests do not depend on broadcast timing.

use crate::common::test_ua::{TestUa, TestUaConfig, TestUaEvent};
use crate::common::wait::wait_until;
use anyhow::{Result, anyhow};
use rustpbx::config::{ClusterConfig, ClusterPeer, MediaProxyMode, ProxyConfig};
use rustpbx::proxy::acl::AclModule;
use rustpbx::proxy::call::CallModule;
use rustpbx::proxy::locator_db::DbLocator;
use rustpbx::proxy::registrar::RegistrarModule;
use rustpbx::proxy::routing::{
    MatchConditions, RouteAction, RouteQueueConfig, RouteQueueStrategyConfig,
    RouteQueueTargetConfig, RouteRule, TrunkConfig,
};
use rustpbx::proxy::server::SipServerBuilder;
use rustpbx::proxy::user::MemoryUserBackend;
use rustpbx::rwi::{EventCacheEntry, RwiEvent, RwiGateway, RwiGatewayRef};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

const ROOT: &str = "a859f71f1a805afa";
const CORRELATION_HEADER: &str = "X-RustPBX-SessionID";
const INBOUND_ROUTE: &str = "g-inbound";
const IVR_ROUTE: &str = "g-inbound-ivr";
const IVR_NUMBER: &str = "8000";
const QUEUE: &str = "g-support";
const QUEUE2: &str = "g-sales";

async fn start_server(
    db_url: &str,
    port: u16,
    peer_port: u16,
    gateway: RwiGatewayRef,
    ivr_file: &std::path::Path,
    g_endpoint: SocketAddr,
    queue_target_agent: &str,
    queue_target_agent2: &str,
    generated_dir: &std::path::Path,
    records: rustpbx::callrecord::CallRecordSender,
) -> Result<Arc<rustpbx::proxy::server::SipServer>> {
    let mut config = ProxyConfig {
        addr: "127.0.0.1".to_string(),
        udp_port: Some(port),
        modules: Some(vec![
            "acl".to_string(),
            "registrar".to_string(),
            "call".to_string(),
        ]),
        ensure_user: Some(false),
        routes: Some(vec![
            RouteRule {
                direction: Default::default(),
                name: IVR_ROUTE.to_string(),
                priority: 10,
                source_trunks: vec!["g-sbc".to_string()],
                match_conditions: MatchConditions {
                    to_user: Some(IVR_NUMBER.to_string()),
                    ..Default::default()
                },
                action: RouteAction {
                    app: Some("ivr".to_string()),
                    app_params: Some(serde_json::json!({ "file": ivr_file })),
                    ..Default::default()
                },
                ..Default::default()
            },
            RouteRule {
                direction: Default::default(),
                name: INBOUND_ROUTE.to_string(),
                source_trunks: vec!["g-sbc".to_string()],
                ..Default::default()
            },
        ]),
        media_proxy: MediaProxyMode::All,
        // Per-test generated-config dir (trunks.generated.toml etc.): two
        // variants of this suite may run in parallel inside one test binary —
        // sharing the repo-relative `./config` made their server start/stop
        // race on that file ("failed to read trunk include file").
        generated_dir: generated_dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    // Callers on 127.0.0.1 arrive through the "g-sbc" trunk, which declares
    // its own correlation header — the same shape as the trunk re-entry test.
    config.trunks.insert(
        "g-sbc".to_string(),
        TrunkConfig {
            dest: g_endpoint.to_string(),
            inbound_hosts: vec!["127.0.0.1".to_string()],
            session_id_header: Some(CORRELATION_HEADER.to_string()),
            ..Default::default()
        },
    );
    config.queues.insert(
        QUEUE.to_string(),
        RouteQueueConfig {
            name: Some(QUEUE.to_string()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: format!("sip:{queue_target_agent}@127.0.0.1"),
                    label: None,
                }],
                ..Default::default()
            },
            ..Default::default()
        },
    );
    // 第二技能组：跨技能组二次入队用例使用（单组用例不会选到它）。
    config.queues.insert(
        QUEUE2.to_string(),
        RouteQueueConfig {
            name: Some(QUEUE2.to_string()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: format!("sip:{queue_target_agent2}@127.0.0.1"),
                    label: None,
                }],
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let peer_addr: SocketAddr = format!("127.0.0.1:{}", peer_port).parse().unwrap();
    let peers = [port, peer_port]
        .into_iter()
        .map(|sip_port| ClusterPeer {
            addr: "127.0.0.1".to_string(),
            sip_port,
            ami_port: 0,
        })
        .collect();
    let server = Arc::new(
        SipServerBuilder::new(config.into())
            .with_cluster_peers(vec![peer_addr])
            .with_cluster_config(Some(ClusterConfig {
                peers,
                ..Default::default()
            }))
            .with_database_connection(rustpbx::models::create_db(db_url, None).await?)
            .with_callrecord_sender(Some(records))
            .with_user_backend(Box::new(MemoryUserBackend::new(None)))
            .with_locator(Box::new(DbLocator::new(db_url.to_string()).await?))
            .with_cancel_token(CancellationToken::new())
            .with_rwi_gateway(gateway)
            .register_module("acl", |inner, config| AclModule::create(inner, config))
            .register_module("registrar", |inner, config| {
                Ok(Box::new(RegistrarModule::new(inner, config)))
            })
            .register_module("call", |inner, config| {
                Ok(Box::new(CallModule::new(config, inner)))
            })
            .build()
            .await?,
    );
    let run = server.clone();
    rustpbx::utils::spawn(async move {
        run.serve().await.ok();
    });
    Ok(server)
}

async fn wait_for_servers_ready(
    server_a: &rustpbx::proxy::server::SipServer,
    server_b: &rustpbx::proxy::server::SipServer,
) -> Result<()> {
    wait_until(Duration::from_secs(3), || async {
        !server_a.inner.local_listen_addrs.is_empty()
            && !server_b.inner.local_listen_addrs.is_empty()
    })
    .await
    .map_err(|_| anyhow!("cluster servers did not bind their listeners"))
}

async fn wait_for_registrations(
    server: &rustpbx::proxy::server::SipServer,
    usernames: &[String],
) -> Result<()> {
    let aors: Vec<rsipstack::sip::Uri> = usernames
        .iter()
        .map(|u| format!("sip:{u}@127.0.0.1").parse())
        .collect::<std::result::Result<_, _>>()?;
    wait_until(Duration::from_secs(3), || async {
        for aor in &aors {
            if server
                .inner
                .locator
                .lookup(aor)
                .await
                .unwrap_or_default()
                .is_empty()
            {
                return false;
            }
        }
        true
    })
    .await
    .map_err(|_| anyhow!("registrations {usernames:?} did not become visible in locator"))
}

async fn create_ua(username: &str, proxy_addr: SocketAddr, port: u16) -> Result<TestUa> {
    let config = TestUaConfig {
        webrtc: false,
        username: username.to_string(),
        password: "password".to_string(),
        realm: "127.0.0.1".to_string(),
        local_port: port,
        proxy_addr,
    };
    let mut ua = TestUa::new(config);
    ua.start().await?;
    ua.register().await?;
    Ok(ua)
}

/// The callee UA answers the first INVITE it receives.
async fn answer_next_call(callee: &TestUa, sdp: &str) -> Result<rsipstack::dialog::DialogId> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for event in callee.process_dialog_events().await? {
                if let TestUaEvent::IncomingCall(id, _offer) = event {
                    callee.answer_call(&id, Some(sdp.to_string())).await?;
                    return Ok(id);
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("callee did not receive an INVITE within 5s"))?
}

async fn wait_for_owner_removal(
    registry: &rustpbx::call::runtime::SessionRegistryRef,
    id: &str,
) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if registry.lookup_owner_checked(id).await?.is_none() {
                return Ok::<(), anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("session {id} was not removed"))??;
    Ok(())
}

type TapLog = Arc<Mutex<Vec<EventCacheEntry>>>;

/// The gateway tap is a bounded broadcast: drain it continuously so no
/// callback is lost while the test drives the call.
async fn collect_tap(gateway: &RwiGatewayRef) -> TapLog {
    let mut tap = gateway.read().subscribe_events();
    let log: TapLog = Arc::default();
    let sink = log.clone();
    rustpbx::utils::spawn(async move {
        loop {
            match tap.recv().await {
                Ok(entry) => sink.lock().unwrap().push(entry),
                // A slow poll must not end the drain; the assertions below
                // fail loudly on a missing callback instead.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    log
}

async fn wait_for_event(
    log: &TapLog,
    what: &str,
    matches: impl Fn(&RwiEvent) -> bool,
) -> Result<RwiEvent> {
    let found = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let found = log
                .lock()
                .unwrap()
                .iter()
                .map(|entry| entry.event.clone())
                .find(|event| matches(event));
            if found.is_some() {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("timed out waiting for {what}"))?;
    found.ok_or_else(|| anyhow!("{what} not found"))
}

fn set_user_data(gateway: &RwiGatewayRef, session_id: &str, value: serde_json::Value) {
    gateway
        .write()
        .set_user_data(
            &session_id.to_string(),
            value.as_object().expect("user data object").clone(),
        )
        .expect("set_user_data must succeed for a live session");
}

#[tokio::test]
async fn test_cluster_queue_leg_reads_the_routing_session_user_data_e2e() -> Result<()> {
    run_cluster_routing_user_data_case("rep", true).await
}

/// The dispatch-carry shape: the routing session's replica NEVER lands on the
/// agent node (fire-and-forget replication racing an immediate cross-node
/// dispatch). The leg's callbacks must still carry the current access's value
/// — the dispatch INVITE freezes it and the agent-home node installs it at
/// leg creation. Without the carry this is RED at the answered assertion
/// (root's older value leaks through the fallback).
#[tokio::test]
async fn test_cluster_queue_leg_immediate_dispatch_carries_user_data_e2e() -> Result<()> {
    run_cluster_routing_user_data_case("carry", false).await
}

async fn run_cluster_routing_user_data_case(tag: &str, seed_routing_replica: bool) -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();

    let temp_db = NamedTempFile::new()?;
    // Per-test generated-config root — keeps both variants isolated from the
    // repo-relative `./config` (see start_server's generated_dir).
    let generated_dir = tempfile::tempdir()?;
    let db_url = format!("sqlite:{}", temp_db.path().to_string_lossy());
    let ivr_file = NamedTempFile::with_suffix(".toml")?;
    std::fs::write(
        ivr_file.path(),
        format!(
            r#"
[ivr]
name = "g-routing-user-data"

[ivr.root]
timeout_ms = 10000

[[ivr.root.entries]]
key = "1"
action = {{ type = "transfer", target = "queue:{QUEUE}" }}
"#
        ),
    )?;

    let gateway_a = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));
    let gateway_b = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));
    let port_a = portpicker::pick_unused_port().unwrap_or(16310);
    let port_b = portpicker::pick_unused_port().unwrap_or(16311);
    let (records, mut cdrs) = tokio::sync::mpsc::channel(16);
    rustpbx::utils::spawn(async move {
        while cdrs.recv().await.is_some() {}
    });
    // Stand-in for the far end of the "g-sbc" trunk (never called here).
    let g_socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let g_endpoint = g_socket.local_addr()?;
    let server_a = start_server(
        &db_url,
        port_a,
        port_b,
        gateway_a.clone(),
        ivr_file.path(),
        g_endpoint,
        &format!("delta_{tag}"),
        &format!("nobody_{tag}"),
        generated_dir.path(),
        records.clone(),
    )
    .await?;
    let server_b = start_server(
        &db_url,
        port_b,
        port_a,
        gateway_b.clone(),
        ivr_file.path(),
        g_endpoint,
        &format!("delta_{tag}"),
        &format!("nobody_{tag}"),
        generated_dir.path(),
        records,
    )
    .await?;
    wait_for_servers_ready(&server_a, &server_b).await?;

    let proxy_a: SocketAddr = format!("127.0.0.1:{}", port_a).parse()?;
    let proxy_b: SocketAddr = format!("127.0.0.1:{}", port_b).parse()?;
    let ua_port = |seed: u16| portpicker::pick_unused_port().unwrap_or(seed);

    // Usernames are unique: the locator DB is shared, duplicates fork the dial.
    let alice_root_name = format!("alice_root_{tag}");
    let bob_root_name = format!("bob_root_{tag}");
    let alice_back_name = format!("alice_back_{tag}");
    let delta_name = format!("delta_{tag}");
    let alice_root = Arc::new(create_ua(&alice_root_name, proxy_a, ua_port(27110)).await?);
    let bob_root = create_ua(&bob_root_name, proxy_a, ua_port(27112)).await?;
    let alice_back = Arc::new(create_ua(&alice_back_name, proxy_a, ua_port(27114)).await?);
    let delta_b = create_ua(&delta_name, proxy_b, ua_port(27116)).await?;
    wait_for_registrations(
        &server_a,
        &[alice_root_name, bob_root_name, alice_back_name, delta_name],
    )
    .await?;

    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let reentry_headers = vec![(CORRELATION_HEADER.to_string(), ROOT.to_string())];
    let registry_a = server_a.get_inner().active_call_registry.clone();
    let registry_b = server_b.get_inner().active_call_registry.clone();
    let owners = server_a.get_inner().session_registry.clone();
    let events_a = collect_tap(&gateway_a).await;
    let events_b = collect_tap(&gateway_b).await;

    // The root call keeps the logical root live, so the IVR re-entry below
    // gets a routing session of its own instead of adopting the root id.
    let root_call = {
        let caller = alice_root.clone();
        let offer = sdp.clone();
        let callee = format!("bob_root_{tag}");
        let headers = reentry_headers.clone();
        let up = rustpbx::utils::spawn(async move {
            caller
                .make_call_with_headers(&callee, Some(offer), headers)
                .await
        });
        answer_next_call(&bob_root, &sdp).await?;
        tokio::time::timeout(Duration::from_secs(5), up)
            .await
            .map_err(|_| anyhow!("root call timed out"))?
            .map_err(|e| anyhow!("root call join: {e:#}"))?
            .map_err(|e| anyhow!("root call: {e:#}"))?
    };

    // Business data of the first IVR entry, on the root.
    let first_entry = serde_json::json!({"kz_GVPID": "session-1_1700000000", "kz_connid": "conn-1"});
    set_user_data(&gateway_a, ROOT, first_entry.clone());

    // The call comes back into the IVR: a routing session distinct from the root.
    let reentry = alice_back
        .make_call_with_headers(IVR_NUMBER, Some(sdp.clone()), reentry_headers)
        .await?;
    let routing_session = registry_a
        .get_handle_by_dialog(&reentry.call_id)
        .expect("re-entry call handle")
        .session_id()
        .to_string();
    assert_ne!(routing_session, ROOT, "a live root forces a distinct routing session");

    // The current queue access was written to the routing session on its
    // home node. The agent node holds replicas: the root's always (it landed
    // long before), the routing session's only when cluster replication beat
    // the dispatch — the `carry` variant models the race where it NEVER does.
    let current_access = serde_json::json!({"kz_GVPID": "session-1_1700000634", "kz_connid": "conn-1"});
    set_user_data(&gateway_a, &routing_session, current_access.clone());
    gateway_b
        .write()
        .apply_remote_user_data(&ROOT.to_string(), Some(first_entry));
    if seed_routing_replica {
        gateway_b.write().apply_remote_user_data(
            &routing_session,
            Some(current_access.clone()),
        );
    }

    // DTMF 1 transfers the re-entry into the queue; the agent is registered
    // on the other node, so the agent leg is dispatched to a peer.
    alice_back.send_dtmf_info(&reentry, "1").await?;
    let agent_dialog = answer_next_call(&delta_b, &sdp).await?;
    let agent_leg = registry_b
        .get_handle_by_dialog(&agent_dialog.call_id)
        .expect("the registration node owns a separate agent dialog")
        .session_id()
        .to_string();
    assert_ne!(agent_leg, routing_session);

    // The shape the fix relies on: the leg's root is the logical root and
    // its routing session is the queue session that holds the current access.
    let leg_meta = gateway_b
        .read()
        .meta_store
        .get_sync(&agent_leg)
        .expect("agent leg meta");
    assert_eq!(leg_meta.session_id.as_deref(), Some(ROOT));
    assert_eq!(
        leg_meta.routing_session_id.as_deref(),
        Some(routing_session.as_str())
    );

    let queue_side = wait_for_event(
        &events_a,
        "queue_agent_connected",
        |event| {
            event.event_type == "queue_agent_connected"
                && event.call_id.as_deref() == Some(routing_session.as_str())
        },
    )
    .await?;
    assert_eq!(queue_side.payload["user_data"], current_access);
    let agent_answer = wait_for_event(
        &events_b,
        "agent call_answered",
        |event| {
            event.event_type == "call_answered"
                && event.call_id.as_deref() == Some(agent_leg.as_str())
                && event.payload["leg_role"] == "agent"
        },
    )
    .await?;
    assert_eq!(agent_answer.payload["routing_session_id"], routing_session);
    assert_eq!(
        agent_answer.payload["user_data"], queue_side.payload["user_data"],
        "the agent-answer callback must carry the same business data as the queue-side callback"
    );

    // The caller hangs up: the routing session ends on its home node first
    // and the removal reaches the agent node while the agent leg is still up.
    gateway_b
        .write()
        .apply_remote_user_data(&routing_session, None);
    alice_back.hangup(&reentry).await?;
    wait_for_owner_removal(&owners, &routing_session).await?;
    wait_for_owner_removal(&owners, &agent_leg).await?;
    let agent_hangup = wait_for_event(
        &events_b,
        "agent call_hangup",
        |event| {
            event.event_type == "call_hangup"
                && event.call_id.as_deref() == Some(agent_leg.as_str())
                && event.payload["leg_role"] == "agent"
        },
    )
    .await?;
    assert_eq!(
        agent_hangup.payload["user_data"], current_access,
        "terminal events keep the routing session's data until the leg is gone"
    );

    // Last consumer gone: the deferred removal is released.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !gateway_b
            .read()
            .get_user_data(&routing_session)
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the deferred removal of the routing session's data was never released"))?;

    alice_root.hangup(&root_call).await?;
    wait_for_owner_removal(&owners, ROOT).await?;
    Ok(())
}

/// 跨技能组二次入队（复核意见 §二.2.3 / §三.1）：同一 root 的两次访问分别
/// 进不同技能组，每轮回调必须携带**当轮**写入的 kz_GVPID，不得串组。
/// 时序屏障 = IVR DTMF：重入通话建立（IVR 应答）→ 写当轮值 → DTMF 触发转
/// 队列 → 派发。两轮都不向 agent 节点预置副本（派发携带是唯一来源）；
/// 根上的 v0（第一次入口写入）不得泄漏进任何一轮的回调。
#[tokio::test]
async fn test_cluster_queue_leg_cross_group_reentry_carries_round_value_e2e() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();

    let temp_db = NamedTempFile::new()?;
    let db_url = format!("sqlite:{}", temp_db.path().to_string_lossy());
    let generated_dir = tempfile::tempdir()?;
    let ivr_file = NamedTempFile::with_suffix(".toml")?;
    std::fs::write(
        ivr_file.path(),
        format!(
            r#"
[ivr]
name = "g-routing-cross-group"

[ivr.root]
timeout_ms = 10000

[[ivr.root.entries]]
key = "1"
action = {{ type = "transfer", target = "queue:{QUEUE}" }}

[[ivr.root.entries]]
key = "2"
action = {{ type = "transfer", target = "queue:{QUEUE2}" }}
"#
        ),
    )?;

    let gateway_a = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));
    let gateway_b = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));
    let port_a = portpicker::pick_unused_port().unwrap_or(25444);
    let port_b = portpicker::pick_unused_port().unwrap_or(25446);
    let (records, mut cdrs) = tokio::sync::mpsc::channel(16);
    rustpbx::utils::spawn(async move {
        while cdrs.recv().await.is_some() {}
    });
    let g_socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let g_endpoint = g_socket.local_addr()?;
    let server_a = start_server(
        &db_url, port_a, port_b, gateway_a.clone(), ivr_file.path(), g_endpoint,
        "delta1_xg", "delta2_xg", generated_dir.path(), records.clone(),
    )
    .await?;
    let server_b = start_server(
        &db_url, port_b, port_a, gateway_b.clone(), ivr_file.path(), g_endpoint,
        "delta1_xg", "delta2_xg", generated_dir.path(), records,
    )
    .await?;
    wait_for_servers_ready(&server_a, &server_b).await?;

    let proxy_a: SocketAddr = format!("127.0.0.1:{}", port_a).parse()?;
    let proxy_b: SocketAddr = format!("127.0.0.1:{}", port_b).parse()?;
    let ua_port = |seed: u16| portpicker::pick_unused_port().unwrap_or(seed);

    let alice0 = Arc::new(create_ua("alice0_xg", proxy_a, ua_port(27220)).await?);
    let bob0 = create_ua("bob0_xg", proxy_a, ua_port(27222)).await?;
    let alice = Arc::new(create_ua("alice_xg", proxy_a, ua_port(27224)).await?);
    let delta1 = create_ua("delta1_xg", proxy_b, ua_port(27226)).await?;
    let delta2 = create_ua("delta2_xg", proxy_b, ua_port(27228)).await?;
    wait_for_registrations(
        &server_a,
        &[
            "alice0_xg".to_string(),
            "bob0_xg".to_string(),
            "alice_xg".to_string(),
            "delta1_xg".to_string(),
            "delta2_xg".to_string(),
        ],
    )
    .await?;

    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let reentry_headers = vec![(CORRELATION_HEADER.to_string(), ROOT.to_string())];
    let registry_a = server_a.get_inner().active_call_registry.clone();
    let owners = server_a.get_inner().session_registry.clone();
    let registry_b = server_b.get_inner().active_call_registry.clone();
    let events_a = collect_tap(&gateway_a).await;
    let events_b = collect_tap(&gateway_b).await;

    // 根存活 + 第一次入口的 v0 写在根上（副本落 node B）。
    let root_call = {
        let caller = alice0.clone();
        let offer = sdp.clone();
        let headers = reentry_headers.clone();
        let up = rustpbx::utils::spawn(async move {
            caller
                .make_call_with_headers("bob0_xg", Some(offer), headers)
                .await
        });
        answer_next_call(&bob0, &sdp).await?;
        tokio::time::timeout(Duration::from_secs(5), up)
            .await
            .map_err(|_| anyhow!("root call timed out"))?
            .map_err(|e| anyhow!("root call join: {e:#}"))?
            .map_err(|e| anyhow!("root call: {e:#}"))?
    };
    let v0 = serde_json::json!({"kz_GVPID": "s34-xg_0", "kz_connid": "conn-xg"});
    set_user_data(&gateway_a, ROOT, v0.clone());
    gateway_b
        .write()
        .apply_remote_user_data(&ROOT.to_string(), Some(v0.clone()));

    // ── Round 1：重入 IVR → DTMF 1 → support ─────────────────────────
    let r1 = alice
        .make_call_with_headers(IVR_NUMBER, Some(sdp.clone()), reentry_headers.clone())
        .await?;
    let ra1 = registry_a
        .get_handle_by_dialog(&r1.call_id)
        .expect("re-entry 1 handle")
        .session_id()
        .to_string();
    assert_ne!(ra1, ROOT, "a live root forces a distinct routing session");
    let v1 = serde_json::json!({"kz_GVPID": "s34-xg_1", "kz_connid": "conn-xg"});
    set_user_data(&gateway_a, &ra1, v1.clone());
    alice.send_dtmf_info(&r1, "1").await?;
    let d1 = answer_next_call(&delta1, &sdp).await?;
    let agent1 = registry_b
        .get_handle_by_dialog(&d1.call_id)
        .expect("round-1 agent dialog")
        .session_id()
        .to_string();

    let a1 = wait_for_event(
        &events_b,
        "round-1 call_answered",
        |event| {
            event.event_type == "call_answered"
                && event
                    .payload
                    .get("routing_session_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(ra1.as_str())
                && event.payload.get("leg_role").and_then(serde_json::Value::as_str) == Some("agent")
        },
    )
    .await?;
    check_round(&a1.payload, &v1, "round-1 answered");

    // Wait for node A to finish bridging delta1 into the customer dialog
    // before hanging up — a BYE crossing the in-flight bridge can leak the
    // agent leg.
    let q1 = wait_for_event(
        &events_a,
        "round-1 queue_agent_connected",
        |event| {
            event.event_type == "queue_agent_connected"
                && event.call_id.as_deref() == Some(ra1.as_str())
        },
    )
    .await?;
    check_round(&q1.payload, &v1, "round-1 queue_agent_connected");
    alice.hangup(&r1).await?;
    wait_for_owner_removal(&owners, &ra1).await?;
    wait_for_owner_removal(&owners, &agent1).await?;
    let h1 = wait_for_event(
        &events_b,
        "round-1 call_hangup",
        |event| {
            event.event_type == "call_hangup"
                && event
                    .payload
                    .get("routing_session_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(ra1.as_str())
                && event.payload.get("leg_role").and_then(serde_json::Value::as_str) == Some("agent")
        },
    )
    .await?;
    check_round(&h1.payload, &v1, "round-1 hangup");

    // ── Round 2：再次重入 IVR → DTMF 2 → sales（不同技能组）───────────
    let r2 = alice
        .make_call_with_headers(IVR_NUMBER, Some(sdp.clone()), reentry_headers.clone())
        .await?;
    let ra2 = registry_a
        .get_handle_by_dialog(&r2.call_id)
        .expect("re-entry 2 handle")
        .session_id()
        .to_string();
    assert_ne!(ra2, ROOT);
    assert_ne!(ra2, ra1, "each re-entry gets its own routing session");
    let v2 = serde_json::json!({"kz_GVPID": "s34-xg_2", "kz_connid": "conn-xg"});
    set_user_data(&gateway_a, &ra2, v2.clone());
    alice.send_dtmf_info(&r2, "2").await?;
    let d2 = answer_next_call(&delta2, &sdp).await?;
    let agent2 = registry_b
        .get_handle_by_dialog(&d2.call_id)
        .expect("round-2 agent dialog")
        .session_id()
        .to_string();

    let a2 = wait_for_event(
        &events_b,
        "round-2 call_answered",
        |event| {
            event.event_type == "call_answered"
                && event
                    .payload
                    .get("routing_session_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(ra2.as_str())
                && event.payload.get("leg_role").and_then(serde_json::Value::as_str) == Some("agent")
        },
    )
    .await?;
    check_round(&a2.payload, &v2, "round-2 answered");
    // 不串组：round-2 的事件族里不得出现 round-1 或根上的值。
    let family2: Vec<(Option<String>, String)> = events_b
        .lock()
        .unwrap()
        .iter()
        .filter(|entry| {
            entry
                .event
                .payload
                .get("routing_session_id")
                .and_then(serde_json::Value::as_str)
                == Some(ra2.as_str())
        })
        .filter_map(|entry| {
            let ud = entry.event.payload.get("user_data")?;
            let gv = ud.get("kz_GVPID")?.as_str()?.to_string();
            Some((Some(entry.event.event_type.to_string()), gv))
        })
        .collect();
    for (etype, gv) in &family2 {
        let t = etype.as_deref().unwrap_or("?");
        assert_ne!(gv, "s34-xg_0", "{t} leaked the root value");
        assert_ne!(gv, "s34-xg_1", "{t} leaked the round-1 value");
    }

    let q2 = wait_for_event(
        &events_a,
        "round-2 queue_agent_connected",
        |event| {
            event.event_type == "queue_agent_connected"
                && event.call_id.as_deref() == Some(ra2.as_str())
        },
    )
    .await?;
    check_round(&q2.payload, &v2, "round-2 queue_agent_connected");
    alice.hangup(&r2).await?;
    wait_for_owner_removal(&owners, &ra2).await?;
    wait_for_owner_removal(&owners, &agent2).await?;
    let h2 = wait_for_event(
        &events_b,
        "round-2 call_hangup",
        |event| {
            event.event_type == "call_hangup"
                && event
                    .payload
                    .get("routing_session_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(ra2.as_str())
                && event.payload.get("leg_role").and_then(serde_json::Value::as_str) == Some("agent")
        },
    )
    .await?;
    check_round(&h2.payload, &v2, "round-2 hangup");

    alice0.hangup(&root_call).await?;
    wait_for_owner_removal(&owners, ROOT).await?;
    Ok(())
}

fn check_round(payload: &serde_json::Value, want: &serde_json::Value, what: &str) {
    let got = payload
        .get("user_data")
        .and_then(|ud| ud.get("kz_GVPID"))
        .and_then(serde_json::Value::as_str);
    let want_gv = want.get("kz_GVPID").and_then(serde_json::Value::as_str);
    assert_eq!(got, want_gv, "{what}: callbacks must carry the current round's kz_GVPID (got={got:?} want={want_gv:?})");
}
