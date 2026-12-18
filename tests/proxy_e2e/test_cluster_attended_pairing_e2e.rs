//! Cross-node attended-transfer pairing (vendor review 2026-12-18, acceptance
//! item 5), the PRODUCING side: the consult INVITE lands on a node other than
//! the one homing the agent's main call. The consult is still recognized as a
//! consultation there, and the dialog alias it publishes to the shared
//! session registry carries the main call as its parent — the one read the
//! accepting node needs to confirm the pairing (its side is covered next to
//! `freeze_attended_pairing`, against both registry backends).
//!
//! The nodes bind 127.0.0.2 while the UAs stay on 127.0.0.1: peer traffic is
//! told apart from client traffic by source address, and a client sharing the
//! nodes' address would be mistaken for a cluster peer.

use crate::common::agent_registry::StaticRegistry;
use crate::common::test_ua::{TestUa, TestUaConfig, TestUaEvent};
use anyhow::Result;
use rustpbx::call::app::agent_registry::{AgentRegistry, PresenceState};
use rustpbx::call::runtime::{SessionInfo, SessionRegistry};
use rustpbx::config::{ClusterConfig, ClusterPeer, ProxyConfig};
use rustpbx::proxy::locator_db::DbLocator;
use rustpbx::proxy::server::{SipServer, SipServerBuilder};
use rustpbx::proxy::user::MemoryUserBackend;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tempfile::{NamedTempFile, TempDir};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

const NODE_IP: &str = "127.0.0.2";

/// One cluster node on the shared database (locator + session registry).
async fn start_node(
    db_url: &str,
    port: u16,
    peer_port: u16,
    agents: Arc<StaticRegistry>,
    generated_dir: &TempDir,
) -> Result<Arc<SipServer>> {
    let mut config = crate::common::test_helpers::test_proxy_config(port);
    config.addr = NODE_IP.to_string();
    // Per-test generated-config dir: two nodes must not race on the
    // repo-relative `./config`.
    config.generated_dir = generated_dir.path().to_string_lossy().into_owned();
    let user_backend = MemoryUserBackend::new(None);
    for mut user in crate::common::test_helpers::standard_test_users() {
        // The users' realm must be the address the nodes are reachable on.
        user.realm = Some(NODE_IP.to_string());
        user.is_support_webrtc = false;
        user_backend.create_user(user).await?;
    }
    let peer_addr: SocketAddr = format!("{NODE_IP}:{peer_port}").parse().unwrap();
    let server = Arc::new(
        crate::common::test_helpers::register_standard_modules(
            SipServerBuilder::new(config.into())
                .with_user_backend(Box::new(user_backend))
                .with_locator(Box::new(DbLocator::new(db_url.to_string()).await?))
                .with_cluster_peers(vec![peer_addr])
                .with_cluster_config(Some(ClusterConfig {
                    peers: vec![ClusterPeer {
                        addr: NODE_IP.to_string(),
                        sip_port: peer_port,
                        ami_port: peer_port,
                    }],
                    ..Default::default()
                }))
                .with_database_connection(rustpbx::models::create_db(db_url, None).await?)
                .with_agent_registry(agents)
                .with_cancel_token(CancellationToken::new()),
        )
        .build()
        .await?,
    );
    let run = server.clone();
    rustpbx::utils::spawn(async move {
        run.serve().await.ok();
    });
    Ok(server)
}

/// A registered UA on `proxy_addr` (`register = false`: a second instance of
/// a user that only sends, e.g. the consult INVITE landing on another node).
async fn create_ua(
    username: &str,
    password: &str,
    proxy_addr: SocketAddr,
    register: bool,
) -> Result<TestUa> {
    let config = TestUaConfig {
        webrtc: false,
        username: username.to_string(),
        password: password.to_string(),
        realm: NODE_IP.to_string(),
        local_port: portpicker::pick_unused_port().unwrap_or(26070),
        proxy_addr,
    };
    let mut ua = TestUa::new(config);
    ua.start().await?;
    if register {
        ua.register().await?;
    }
    Ok(ua)
}

const SDP: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n";

/// Dial `callee` as `caller`, have `callee` answer, and return both sides'
/// dialog ids `(caller's, callee's)`.
async fn dial_and_answer(
    caller: &TestUa,
    callee: &TestUa,
    name: &str,
    headers: Vec<(String, String)>,
) -> Result<(rsipstack::dialog::DialogId, rsipstack::dialog::DialogId)> {
    let dial = rustpbx::utils::spawn({
        let caller = caller.clone();
        let name = name.to_string();
        async move {
            caller
                .make_call_with_headers(&name, Some(SDP.to_string()), headers)
                .await
                .unwrap()
        }
    });
    let received = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            for event in callee.process_dialog_events().await.unwrap() {
                if let TestUaEvent::IncomingCall(id, _) = event {
                    callee.answer_call(&id, Some(SDP.to_string())).await.unwrap();
                    return id;
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the callee receives the INVITE");
    let sent = dial.await.unwrap();
    caller.set_answer_sdp(&sent, SDP).await;
    callee.set_answer_sdp(&received, SDP).await;
    Ok((sent, received))
}

/// A MARKED consult whose main call is homed on the other node is still a
/// consultation: the consult session records the main as its parent and
/// publishes a consult link in the shared registry — one row, keyed off the
/// dialog, that names the consult's session, its node, and the main it
/// consults on. The standing rule survives the trip: a dial that is not a
/// consultation (the agent is not on the named call) publishes no link.
#[tokio::test]
async fn test_cross_node_consult_publishes_its_parent_with_the_dialog_alias() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();
    let temp_db = NamedTempFile::new()?;
    let db_url = format!("sqlite:{}", temp_db.path().to_string_lossy());
    let port_a = portpicker::pick_unused_port().unwrap_or(16070);
    let port_b = portpicker::pick_unused_port().unwrap_or(16071);
    let agents = StaticRegistry::with_agents(&[("alice", "Agent A")]);
    let server_a = start_node(&db_url, port_a, port_b, agents.clone(), &TempDir::new()?).await?;
    let server_b = start_node(&db_url, port_b, port_a, agents.clone(), &TempDir::new()?).await?;
    sleep(Duration::from_millis(300)).await;
    let addr_a: SocketAddr = format!("{NODE_IP}:{port_a}").parse()?;
    let addr_b: SocketAddr = format!("{NODE_IP}:{port_b}").parse()?;

    // alice and her customer both home on node A — the main call M lives
    // there; the consulted party homes on node B.
    let alice = create_ua("alice", "password123", addr_a, true).await?;
    let charlie = create_ua("charlie", "password789", addr_a, true).await?;
    let bob = create_ua("bob", "password456", addr_b, true).await?;
    sleep(Duration::from_millis(200)).await;

    let (main, _) = dial_and_answer(&alice, &charlie, "charlie", Vec::new()).await?;
    let main_session = server_a
        .get_inner()
        .active_call_registry
        .get_handle_by_dialog(&main.call_id)
        .expect("the main call is homed on node A")
        .session_id()
        .to_string();

    // The agent goes Busy on M; her consult INVITE is a marked consult that
    // happens to land on node B (a handset with no node affinity).
    agents
        .update_presence(
            "alice",
            PresenceState::Busy {
                call_id: Some(main_session.clone()),
            },
        )
        .await?;
    let alice_via_b = create_ua("alice", "password123", addr_b, false).await?;
    let (consult, _) = dial_and_answer(
        &alice_via_b,
        &bob,
        "bob",
        vec![(
            "User-to-User".to_string(),
            "self-dial;encoding=ascii;purpose=call-center;leg=consult".to_string(),
        )],
    )
    .await?;

    // The consult dialog is homed on node B, not on the main's node …
    assert!(
        server_a
            .get_inner()
            .active_call_registry
            .get_handle_by_dialog(&consult.call_id)
            .is_none(),
        "the consult dialog is not homed on the main's node"
    );
    let consult_session = server_b
        .get_inner()
        .active_call_registry
        .get_handle_by_dialog(&consult.call_id)
        .expect("the consult is homed on node B")
        .session_id()
        .to_string();
    // … and its consult link — the row node A reads at REFER acceptance —
    // names the consult session, its node, and the main. (The dialog's
    // Call-ID is its session's id here, so it has no plain alias at all:
    // the link is what carries the relationship.)
    let link = server_a
        .get_inner()
        .session_registry
        .lookup_checked(&SessionInfo::consult_link_key(&consult.call_id))
        .await
        .unwrap()
        .expect("the consult link is in the shared registry");
    assert!(link.is_alias());
    assert_eq!(link.canonical_session_id(), consult_session);
    assert_eq!(
        link.consult_parent(),
        Some(main_session.as_str()),
        "the link carries the main call as the consult's parent"
    );
    // The node id is whatever the hosting node publishes for itself (this
    // harness has no cluster advertise address, so both nodes say "local").
    let node_b = server_b
        .get_inner()
        .cluster_self_addr
        .as_ref()
        .map(|address| address.to_string())
        .unwrap_or_else(|| "local".to_string());
    assert_eq!(link.node_id, node_b, "written by the hosting node");

    // The standing rule, across nodes: while the agent is not on the call her
    // presence names, the marked dial is no consultation and publishes NO
    // consult link.
    agents
        .update_presence("alice", PresenceState::Idle)
        .await?;
    let (unmarked, _) = dial_and_answer(
        &alice_via_b,
        &bob,
        "bob",
        vec![(
            "User-to-User".to_string(),
            "self-dial;encoding=ascii;purpose=call-center;leg=consult".to_string(),
        )],
    )
    .await?;
    sleep(Duration::from_millis(200)).await;
    assert!(
        server_a
            .get_inner()
            .session_registry
            .lookup_checked(&SessionInfo::consult_link_key(&unmarked.call_id))
            .await
            .unwrap()
            .is_none(),
        "no consultation without the agent being on the named call: no link"
    );

    alice.hangup(&main).await?;
    alice_via_b.hangup(&consult).await?;
    alice_via_b.hangup(&unmarked).await?;
    Ok(())
}
