use anyhow::Result;
use rustpbx::call::app::agent_registry::{AgentRegistry, PresenceState};
use rustpbx::config::{ClusterConfig, ClusterPeer, MediaProxyMode, ProxyConfig};
use rustpbx::proxy::acl::AclModule;
use rustpbx::proxy::call::CallModule;
use rustpbx::proxy::locator_db::DbLocator;
use rustpbx::proxy::registrar::RegistrarModule;
use rustpbx::proxy::routing::{
    MatchConditions, RouteAction, RouteQueueConfig, RouteQueueStrategyConfig, RouteQueueTargetConfig,
    RouteRule,
};
use rustpbx::proxy::server::SipServerBuilder;
use rustpbx::proxy::user::MemoryUserBackend;
use rustpbx::rwi::RwiGateway;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

use crate::common::agent_registry::StaticRegistry;
use crate::common::test_helpers::make_sdp;
use crate::common::test_ua::{TestUa, TestUaConfig, TestUaEvent};

// Cross-node retained-transfer commit (e2e form of the lib-level true-UDP
// peer tests; 0.5.1 transfer series + 472ac0cd part 2 promise closure):
//
//   node A: alice → agent1 established (S1, the customer call / logical
//   root). agent1's device consults a QUEUE number with the CC UUI
//   `leg=consult` intent → S3 on node A (dial_leg_role=consult, consult
//   parent = S1) whose queue dispatch homes on node B (expert1 registered
//   there) → cluster child S2 adopts the consult identity (RFC 7433
//   `consult-parent=` / `consult-session=` on the dispatched agent-leg UUI,
//   `leg=agent` intent).
//
//   agent1 then sends RFC 5589 REFER on the CONSULT dialog with Replaces
//   naming the CUSTOMER dialog. With REFER-Replaces relay disabled the
//   REFER takes the transfer-room fallback; the consult side runs
//   `run_retained_commit`, which arms the cross-node commit (the retained
//   leg is remote_registered): a mid-dialog UPDATE carries the
//   `consult-state=talk` commit facts (commit-root/commit-consult/
//   commit-direction/commit-transferor/commit-parties) to node B, whose
//   cluster child validates them against its birth-extracted consult
//   identity and latches the retention — publishing `call_transfer_retained`
//   on the REGISTRATION node.
//
// The commit facts ride the same CC UUI header (RFC 7433 params), never a
// custom header.

const QUEUE: &str = "g-consult";
const QUEUE_NUMBER: &str = "7000";

/// The machine's routable IP: the two nodes interconnect over it so the
/// cluster-peer detection (source-IP based) distinguishes node traffic from
/// the loopback UAs. (On localhost both would be 127.0.0.1 and every UA
/// would look like a cluster peer, swallowing the `leg=consult` intent.)
fn lan_ip() -> std::net::IpAddr {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| {
            socket.connect("8.8.8.8:80")?;
            socket.local_addr()
        })
        .map(|addr| addr.ip())
        .unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]))
}

async fn start_node(
    db_url: &str,
    port: u16,
    peer_port: u16,
    peer_ip: std::net::IpAddr,
    registry: Arc<StaticRegistry>,
    gateway: rustpbx::rwi::RwiGatewayRef,
    records: rustpbx::callrecord::CallRecordSender,
    users: MemoryUserBackend,
    ivr_file: &std::path::Path,
) -> Result<Arc<rustpbx::proxy::server::SipServer>> {
    let mut config = ProxyConfig {
        addr: "0.0.0.0".to_string(),
        udp_port: Some(port),
        modules: Some(vec![
            "acl".to_string(),
            "auth".to_string(),
            "registrar".to_string(),
            "call".to_string(),
        ]),
        ensure_user: Some(false),
        // The room-fallback (retained-commit) path only runs when the relay
        // is disabled; the relayed form replaces the room entirely.
        refer_replaces_relay: false,
        routes: Some(vec![RouteRule {
            direction: Default::default(),
            name: "to_consult_queue".to_string(),
            priority: 10,
            match_conditions: MatchConditions {
                to_user: Some(format!("^{}$", QUEUE_NUMBER)),
                ..Default::default()
            },
            action: RouteAction {
                app: Some("ivr".to_string()),
                app_params: Some(serde_json::json!({ "file": ivr_file })),
                ..Default::default()
            },
            ..Default::default()
        }]),
        media_proxy: MediaProxyMode::All,
        ..Default::default()
    };
    config.queues.insert(
        QUEUE.to_string(),
        RouteQueueConfig {
            name: Some(QUEUE.to_string()),
            strategy: RouteQueueStrategyConfig {
                targets: vec![RouteQueueTargetConfig {
                    uri: "sip:expert1@127.0.0.1".to_string(),
                    label: None,
                }],
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let peer_addr: SocketAddr = format!("{}:{}", peer_ip, peer_port).parse().unwrap();
    let locator = DbLocator::new(db_url.to_string()).await?;
    let db = rustpbx::models::create_db(db_url, None).await?;
    let peers = [port, peer_port]
        .into_iter()
        .map(|sip_port| ClusterPeer {
            addr: peer_ip.to_string(),
            sip_port,
            ami_port: 0,
        })
        .collect();
    let cancel = CancellationToken::new();

    let server = Arc::new(
        SipServerBuilder::new(config.into())
            .with_cluster_peers(vec![peer_addr])
            .with_cluster_config(Some(ClusterConfig {
                peers,
                ..Default::default()
            }))
            .with_database_connection(db)
            .with_callrecord_sender(Some(records))
            .with_rwi_gateway(gateway)
            .with_agent_registry(registry)
            .with_user_backend(Box::new(users))
            .with_locator(Box::new(locator))
            .with_cancel_token(cancel)
            .register_module("acl", |inner, config| AclModule::create(inner, config))
            .register_module("auth", |inner, _config| {
                Ok(Box::new(rustpbx::proxy::auth::AuthModule::new(
                    inner.clone(),
                    inner.proxy_config.load_full(),
                )))
            })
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

/// Answer the first `IncomingCall`; returns its dialog id.
async fn answer_next_call(callee: &TestUa, sdp: &str) -> Result<rsipstack::dialog::DialogId> {
    tokio::time::timeout(Duration::from_secs(6), async {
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
    .map_err(|_| anyhow::anyhow!("callee did not receive an INVITE within 6s"))?
}

/// Wait for one RWI event type on an event tap. Taps must be subscribed
/// BEFORE the flow starts: the broadcast channel drops events for late
/// subscribers, and several events (the consultation outcome) precede the
/// ones they motivate.
async fn wait_for_rwi_event(
    tap: &mut tokio::sync::broadcast::Receiver<rustpbx::rwi::gateway::EventCacheEntry>,
    event_type: &str,
    timeout: Duration,
) -> Result<rustpbx::rwi::RwiEvent> {
    wait_for_rwi_event_matching(tap, event_type, |_| true, timeout).await
}

async fn wait_for_rwi_event_matching(
    tap: &mut tokio::sync::broadcast::Receiver<rustpbx::rwi::gateway::EventCacheEntry>,
    event_type: &str,
    matches: impl Fn(&rustpbx::rwi::RwiEvent) -> bool,
    timeout: Duration,
) -> Result<rustpbx::rwi::RwiEvent> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .ok_or_else(|| anyhow::anyhow!("timed out waiting for RWI event {event_type}"))?;
        let entry = tokio::time::timeout(remaining, tap.recv())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for RWI event {event_type}"))?
            .map_err(|e| anyhow::anyhow!("event tap closed: {e}"))?;
        if entry.event.event_type == event_type && matches(&entry.event) {
            return Ok(entry.event);
        }
    }
}

fn static_sdp(port: u16, session: &str) -> String {
    format!(
        "v=0\r\no=- 7 7 IN IP4 127.0.0.1\r\ns={session}\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio {port} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n"
    )
}

#[tokio::test]
async fn test_cluster_retained_commit_cross_node_e2e() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();

    let temp_db = NamedTempFile::new()?;
    let db_url = format!("sqlite:{}", temp_db.path().to_string_lossy());

    let port_a = portpicker::pick_unused_port().unwrap_or(16120);
    let port_b = portpicker::pick_unused_port().unwrap_or(16121);
    let peer_ip = lan_ip();

    // The consult must ride an Application{ivr} flow: `RoutedConsultationOrigin`
    // (and with it the data join the retained-outcome report consumes) is only
    // armed for app flows — the IVR's "1" transfers into the queue. The
    // greeting file does not exist → the tree skips playback and waits for
    // DTMF immediately.
    let ivr_file = NamedTempFile::with_suffix(".toml")?;
    std::fs::write(
        ivr_file.path(),
        format!(
            r#"
[ivr]
name = "g-consult"

[ivr.root]
greeting = "sounds/definitely-missing-menu.wav"
timeout_ms = 10000

[[ivr.root.entries]]
key = "1"
action = {{ type = "transfer", target = "queue:{QUEUE}" }}
"#
        ),
    )?;

    let (records, _cdrs) = tokio::sync::mpsc::channel(32);

    // Node A knows both agents: the consult parent resolves agent1's BUSY
    // presence, and the dispatched consult leg resolves expert1's identity.
    // Node B needs expert1 for the child's agent attribution.
    let registry_a =
        StaticRegistry::with_agents(&[("agent1", "Agent One"), ("expert1", "Expert One")]);
    let registry_b =
        StaticRegistry::with_agents(&[("agent1", "Agent One"), ("expert1", "Expert One")]);

    // Auth is ON: the consult INVITE (queue number is not a user) must be
    // digest-challenged so S3 carries the AuthenticatedSipUser cookie that
    // `initialize_agent_consultation` requires. Dialable callees allow guest
    // calls so PBX-originated legs (no credentials) reach them unchallenged.
    let mk_user = |name: &str, guest: bool| rustpbx::call::user::SipUser {
        id: 0,
        username: name.to_string(),
        password: Some("password".to_string()),
        enabled: true,
        realm: Some("127.0.0.1".to_string()),
        allow_guest_calls: guest,
        ..Default::default()
    };
    let users_a = MemoryUserBackend::new(None);
    users_a.create_user(mk_user("alice1", false)).await?;
    users_a.create_user(mk_user("agent1", true)).await?;
    let users_b = MemoryUserBackend::new(None);
    users_b.create_user(mk_user("expert1", true)).await?;
    let gateway_a = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));
    let gateway_b = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));

    // Subscribe BEFORE the flow: the taps are broadcast channels and late
    // subscribers miss everything already emitted (the consultation outcome
    // precedes the retained fact it motivated).
    let mut tap_a = gateway_a.read().subscribe_events();
    let mut tap_b = gateway_b.read().subscribe_events();

    let server_a = start_node(
        &db_url,
        port_a,
        port_b,
        peer_ip,
        registry_a.clone(),
        gateway_a.clone(),
        records.clone(),
        users_a,
        ivr_file.path(),
    )
    .await?;
    let _server_b = start_node(
        &db_url,
        port_b,
        port_a,
        peer_ip,
        registry_b,
        gateway_b.clone(),
        records,
        users_b,
        ivr_file.path(),
    )
    .await?;

    tokio::time::sleep(Duration::from_millis(250)).await;

    let proxy_a: SocketAddr = format!("127.0.0.1:{}", port_a).parse()?;
    let proxy_b: SocketAddr = format!("127.0.0.1:{}", port_b).parse()?;
    let ua_port = |seed: u16| portpicker::pick_unused_port().unwrap_or(seed);

    let alice = Arc::new(create_ua("alice1", proxy_a, ua_port(26120)).await?);
    let agent = Arc::new(create_ua("agent1", proxy_a, ua_port(26121)).await?);
    let expert = Arc::new(create_ua("expert1", proxy_b, ua_port(26122)).await?);

    // ── 1. Customer call (S1, the logical root) ──────────────────────────
    let customer_sdp = make_sdp(20001);
    let agent_answer_sdp = static_sdp(20002, "agent");
    let customer_dialog = {
        let alice = alice.clone();
        let sdp = customer_sdp.clone();
        let dial = rustpbx::utils::spawn(async move { alice.make_call("agent1", Some(sdp)).await });
        // The callee-side dialog id is only synchronization; the PBX may
        // fork the Call-ID on the callee leg. The caller-side dialog (the
        // customer dialog Replaces must name) is the one `make_call` returns.
        let _answered = answer_next_call(&agent, &agent_answer_sdp).await?;
        let sent = tokio::time::timeout(Duration::from_secs(5), dial)
            .await
            .map_err(|_| anyhow::anyhow!("customer call setup timed out"))???
        ;
        sent
    };

    let registry = &server_a.get_inner().active_call_registry;
    let s1_session_id = registry
        .get_handle_by_call_id(&customer_dialog.call_id)
        .expect("customer session handle")
        .session_id()
        .to_string();

    // The consult parent is read from the agent machine's BUSY presence
    // (`initialize_agent_consultation`), never from the device's UUI.
    registry_a
        .update_presence(
            "agent1",
            PresenceState::Busy {
                call_id: Some(s1_session_id.clone()),
            },
        )
        .await?;

    // ── 2. Device-dialed consult → queue → cross-node dispatch ──────────
    let consult_uui =
        rustpbx::call::uui::build_uui_value(&s1_session_id, None, None, None, Some("consult"));
    let consult_offer = make_sdp(20003);
    let expert_answer_sdp = static_sdp(20004, "expert");
    let consult_dialog = {
        let agent = agent.clone();
        let dial = rustpbx::utils::spawn(async move {
            agent
                .make_call_with_headers(
                    QUEUE_NUMBER,
                    Some(consult_offer),
                    vec![("User-to-User".to_string(), consult_uui)],
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(10), dial)
            .await
            .map_err(|_| anyhow::anyhow!("consult call setup timed out"))???
    };

    // Drive the IVR: digit "1" transfers the consult into the queue, which
    // dispatches expert1 on node B.
    agent.send_dtmf_info(&consult_dialog, "1").await?;
    let expert_dialog = answer_next_call(&expert, &expert_answer_sdp).await?;

    // The REFER must not race the session-side connect: the queue dispatch
    // completes asynchronously after the UA-level 200 OK. The dispatcher's
    // LEG-level `call_answered` (leg_id set — the session-level one fired at
    // queue entry when the auto-answer confirmed the caller) marks the
    // dispatched leg connected, the same pass that registers its dialog and
    // builds the bridge the transfer room requires. B's child answer is the
    // upstream trigger; A's leg event is the local gate.
    wait_for_rwi_event(&mut tap_b, "call_answered", Duration::from_secs(15)).await?;
    wait_for_rwi_event_matching(&mut tap_a, "call_answered", |event| {
        event.meta.leg_id.is_some()
    }, Duration::from_secs(15))
    .await?;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // ── 3. Attended REFER on the consult dialog ──────────────────────────
    // Replaces names the CUSTOMER dialog (a different session — same-session
    // Replaces is rejected with 501). Tags are the customer dialog's tags as
    // seen by alice's UA: to-tag = the PBX's tag (remote), from-tag = hers.
    let replaces = format!(
        "{};to-tag={};from-tag={}",
        customer_dialog.call_id, customer_dialog.remote_tag, customer_dialog.local_tag
    );
    let refer_to = format!(
        "sip:alice1@{}?Replaces={}",
        proxy_a,
        urlencoding::encode(&replaces)
    );
    assert_eq!(
        agent.send_refer(&consult_dialog, &refer_to).await?,
        202,
        "REFER must be accepted"
    );

    // ── 4. The commit traverses node B; the registration node publishes ──
    let retained =
        wait_for_rwi_event(&mut tap_b, "call_transfer_retained", Duration::from_secs(12)).await?;
    // The type carries no `fields:` meta declaration — read the payload.
    assert_eq!(
        retained.payload["agent_id"], "expert1",
        "the retained agent is the consulted expert (registration node)"
    );
    assert_eq!(
        retained.payload["retained_transfer"]["root_session_id"], s1_session_id,
        "the retained fact names the customer call as its root"
    );
    assert_eq!(
        retained.payload["transfer_source"]["agent_id"], "agent1",
        "the transferor is the consulting agent"
    );

    // The originating node reports the retained consultation outcome for the
    // armed commit (the promise that a refusal would close).
    let outcome =
        wait_for_rwi_event(&mut tap_a, "call_consultation_outcome", Duration::from_secs(10)).await?;
    assert_eq!(
        outcome.payload["consultation_outcome"], "retained",
        "the armed commit keeps its promise"
    );

    // Both remote dialogs stay up (the retained form parks the customer; no
    // leg teardown raced the commit).
    tokio::time::sleep(Duration::from_millis(300)).await;
    for (ua, dialog, what) in [
        (&alice, &customer_dialog, "customer"),
        (&expert, &expert_dialog, "consult target"),
    ] {
        let events = ua.process_dialog_events().await?;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, TestUaEvent::CallTerminated(id) if id.call_id == dialog.call_id)),
            "{what} dialog must survive the retained commit: {events:?}"
        );
    }

    let _ = proxy_b;
    Ok(())
}
