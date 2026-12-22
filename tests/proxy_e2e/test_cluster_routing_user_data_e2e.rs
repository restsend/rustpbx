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
//! Every shape runs the same call; a [`Variant`] states what the application
//! wrote before the dispatch and what the agent leg must report:
//!
//! 1. `replicated` — both replicas reached the agent node before dispatch:
//!    the routing-session layer of the lookup wins (stale-root regression
//!    guard for the 2026-12-10 lookup fix);
//! 2. `carry` — the routing session's replica NEVER lands on the agent node
//!    (fire-and-forget replication racing an immediate dispatch): only the
//!    dispatch INVITE's frozen carry can provide the value. Without the carry
//!    the callbacks fall back to the root's older value — RED pre-carry;
//! 3. the same race for an explicit clear (`{}`), for an object just over the
//!    INVITE's inline cap and for one at the RWI write limit (review
//!    2026-12-14 §A: the leg read the root's older value) — plus how the leg
//!    takes every other answer the fetch can get: unreachable, an empty
//!    object, an owner that never answers;
//! 4. no data at all: nothing is carried and nothing is pinned to the leg;
//! 5. the two boundaries docs/rwi.md states around the carry, each pinned by
//!    its own test: a leg on the dispatching node follows later writes to
//!    its session, and a call set up directly to an agent on another node is
//!    not dispatched from another session.
//!
//! Pins (every shape that has data):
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
use anyhow::{Result, anyhow};
use rustpbx::call::domain::{CallCommand, LegId, LegPurpose};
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
    peer_ami_port: u16,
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
            ami_port: peer_ami_port,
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

/// The callee receives the dispatch INVITE without answering: the caller
/// decides when to answer, so a test can act between ring and answer.
async fn wait_incoming_call(callee: &TestUa) -> Result<rsipstack::dialog::DialogId> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for event in callee.process_dialog_events().await? {
                if let TestUaEvent::IncomingCall(id, _) = event {
                    return Ok(id);
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("callee did not receive an INVITE within 5s"))?
}

/// Wire the real cross-node user-data replication between the two gateways:
/// a successful write on either node is delivered to the peer exactly as the
/// cluster hook delivers it in production.
fn wire_real_replication(gateway_a: &RwiGatewayRef, gateway_b: &RwiGatewayRef) {
    let (b, a) = (gateway_b.clone(), gateway_a.clone());
    gateway_a
        .write()
        .set_user_data_sync(Some(std::sync::Arc::new(
            move |id: &String, data| b.write().apply_remote_user_data(id, data),
        )));
    gateway_b
        .write()
        .set_user_data_sync(Some(std::sync::Arc::new(
            move |id: &String, data| a.write().apply_remote_user_data(id, data),
        )));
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
    wait_for_event_since(log, 0, what, matches).await
}

/// Like [`wait_for_event`], ignoring the first `since` entries: a log shared
/// by several legs of one session already holds their earlier events.
async fn wait_for_event_since(
    log: &TapLog,
    since: usize,
    what: &str,
    matches: impl Fn(&RwiEvent) -> bool,
) -> Result<RwiEvent> {
    let found = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let found = log
                .lock()
                .unwrap()
                .iter()
                .skip(since)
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

/// Business data of the first IVR entry, written to the root.
fn first_entry() -> serde_json::Value {
    serde_json::json!({"kz_GVPID": "session-1_1700000000", "kz_connid": "conn-1"})
}

/// Business data of the current queue access, written to the routing session.
fn current_access() -> serde_json::Value {
    serde_json::json!({"kz_GVPID": "session-1_1700000634", "kz_connid": "conn-1"})
}

/// Serialized size of the largest object RWI accepts.
const RWI_LIMIT: usize = 16 * 1024;
/// Serialized size above which the dispatch INVITE stops carrying the object
/// inline: the inter-node UDP hop truncates datagrams above 8 KiB.
const INLINE_CARRY_CAP: usize = 3500;

/// An access object whose serialized size is exactly `total` bytes.
fn sized_access(total: usize) -> serde_json::Value {
    let mut data = serde_json::json!({"kz_GVPID": "session-1_1700000634", "blob": ""});
    let base = serde_json::to_vec(&data).expect("serializable").len();
    assert!(total > base, "the padding must fit in {total} bytes");
    data["blob"] = serde_json::Value::String("x".repeat(total - base));
    assert_eq!(serde_json::to_vec(&data).expect("serializable").len(), total);
    data
}

/// How the stand-in for the home node's owner endpoint answers a fetch.
#[derive(Clone, Copy)]
enum OwnerAnswer {
    /// As the real terminal does: the session's current object, read from the
    /// home node's own gateway.
    Current,
    /// `200` with an empty object — what a node still running a terminal
    /// without the liveness guard answers for a session it does not host, or
    /// a clear that landed after the INVITE.
    Empty,
    /// Accepts the request and never answers.
    Silent,
}

/// One shape of the current queue access at the moment its dispatch leaves
/// the home node, and what the agent leg must therefore report on the agent
/// node. The agent node always holds the root's replica — it landed long
/// before — so a leg that misses the access's data reads an OLDER value.
struct Variant {
    tag: &'static str,
    /// Business data of the first IVR entry, on the root (`None` = never set).
    root: Option<serde_json::Value>,
    /// What the application wrote to the routing session for this access.
    routing: Option<serde_json::Value>,
    /// The routing session's replica reached the agent node before dispatch.
    replicated: bool,
    /// How the home node's owner endpoint answers; oversized objects are
    /// fetched from it at leg creation. `None` leaves it unreachable.
    owner: Option<OwnerAnswer>,
    /// `user_data` of the agent leg's answered callback (`None` = key absent).
    expect_answered: Option<serde_json::Value>,
    /// `user_data` of the agent leg's hangup callback.
    expect_hangup: Option<serde_json::Value>,
    /// Written to the root after the agent answered (an access without data).
    later_root: Option<serde_json::Value>,
    /// Written to the routing session AFTER the dispatch, and replicated: the
    /// leg was dispatched with its own object and must not follow.
    routing_rewrite: Option<serde_json::Value>,
    /// The queue's agent is registered on the home node itself: the dispatch
    /// is a leg of the routing session, not a cross-node dispatch.
    same_node_agent: bool,
    /// The AGENT hangs up first (review row 2's second direction): the leg's
    /// terminal event must still carry the dispatched object, and the
    /// routing side then ends normally.
    agent_hangs_up_first: bool,
    /// A copy of the root's object delivered to the agent node while the leg
    /// rings — the fire-and-forget replication that lost the race against the
    /// dispatch. The leg's answered callback must keep the object it was
    /// dispatched with (vendor review row 1).
    late_replica_while_ringing: Option<serde_json::Value>,
    /// The same replica, delivered after the leg answered (row 2).
    late_replica_after_answer: Option<serde_json::Value>,
    /// A root-keyed write executed on the agent node while the leg is up,
    /// with real replication wired between the two gateways (row 3). The
    /// write must be refused: the root's object belongs to its home node,
    /// and the leg keeps the object it was dispatched with.
    agent_node_root_write: Option<serde_json::Value>,
}

impl Variant {
    /// The access data reaches the agent leg by the dispatch alone — no
    /// routing replica on the agent node — and stays on its terminal events.
    fn carried(tag: &'static str, routing: serde_json::Value) -> Self {
        Self {
            tag,
            root: Some(first_entry()),
            routing: Some(routing.clone()),
            replicated: false,
            owner: None,
            expect_answered: Some(routing.clone()),
            expect_hangup: Some(routing),
            later_root: None,
            routing_rewrite: None,
            same_node_agent: false,
            agent_hangs_up_first: false,
            late_replica_while_ringing: None,
            late_replica_after_answer: None,
            agent_node_root_write: None,
        }
    }
}

#[tokio::test]
async fn test_cluster_queue_leg_reads_the_routing_session_user_data_e2e() -> Result<()> {
    run_cluster_routing_user_data_case(Variant {
        replicated: true,
        ..Variant::carried("rep", current_access())
    })
    .await
}

/// The dispatch-carry shape: the routing session's replica NEVER lands on the
/// agent node (fire-and-forget replication racing an immediate cross-node
/// dispatch). The leg's callbacks must still carry the current access's value
/// — the dispatch INVITE freezes it and the agent-home node installs it at
/// leg creation. Without the carry this is RED at the answered assertion
/// (root's older value leaks through the fallback).
#[tokio::test]
async fn test_cluster_queue_leg_immediate_dispatch_carries_user_data_e2e() -> Result<()> {
    run_cluster_routing_user_data_case(Variant::carried("carry", current_access())).await
}

/// An explicit clear is data too (review 2026-12-14 §A): the application
/// replaced the access's object with `{}`, and the agent node still holds the
/// root's older replica. The leg reports `{}` — never the older object.
#[tokio::test]
async fn test_cluster_queue_leg_carries_an_explicitly_cleared_user_data_e2e() -> Result<()> {
    run_cluster_routing_user_data_case(Variant::carried("clear", serde_json::json!({}))).await
}

/// Too large for the dispatch INVITE (review 2026-12-14 §A, the size the
/// review measured): the agent node fetches the object from the home node at
/// leg creation, before the first callback.
#[tokio::test]
async fn test_cluster_queue_leg_carries_a_user_data_just_over_the_inline_cap_e2e() -> Result<()> {
    run_cluster_routing_user_data_case(Variant {
        owner: Some(OwnerAnswer::Current),
        ..Variant::carried("oversized", sized_access(INLINE_CARRY_CAP + 75))
    })
    .await
}

/// The largest object RWI accepts takes the same road.
#[tokio::test]
async fn test_cluster_queue_leg_carries_a_user_data_at_the_rwi_limit_e2e() -> Result<()> {
    run_cluster_routing_user_data_case(Variant {
        owner: Some(OwnerAnswer::Current),
        ..Variant::carried("limit", sized_access(RWI_LIMIT))
    })
    .await
}

/// The fetch must never hold the leg: when the home node's owner endpoint
/// does not answer, the leg is established and reported exactly as before the
/// fetch existed (the root's replica — the documented residual).
#[tokio::test]
async fn test_cluster_queue_leg_survives_an_unreachable_owner_for_an_oversized_user_data_e2e(
) -> Result<()> {
    run_cluster_routing_user_data_case(Variant {
        expect_answered: Some(first_entry()),
        expect_hangup: Some(first_entry()),
        ..Variant::carried("unreachable", sized_access(INLINE_CARRY_CAP + 75))
    })
    .await
}

/// The fetch is stamped only for an object too large for the INVITE — never
/// for an empty one. So `200` with an empty object is never the dispatched
/// object. It must be a miss, never a clear — the leg falls back to the
/// root's replica instead of reporting `{}`.
#[tokio::test]
async fn test_cluster_queue_leg_does_not_take_an_empty_fetch_for_a_clear_e2e() -> Result<()> {
    run_cluster_routing_user_data_case(Variant {
        owner: Some(OwnerAnswer::Empty),
        expect_answered: Some(first_entry()),
        expect_hangup: Some(first_entry()),
        ..Variant::carried("empty-fetch", sized_access(INLINE_CARRY_CAP + 75))
    })
    .await
}

/// The fetch is bounded to one second. An owner that accepts the request and
/// never answers must not hold the leg: without the bound the request would
/// wait out the forwarder's own 5 s timeout twice (single-cast, then the
/// fan-out), and this test's 5 s waits would fail.
#[tokio::test]
async fn test_cluster_queue_leg_does_not_wait_out_a_silent_owner_e2e() -> Result<()> {
    run_cluster_routing_user_data_case(Variant {
        owner: Some(OwnerAnswer::Silent),
        expect_answered: Some(first_entry()),
        expect_hangup: Some(first_entry()),
        ..Variant::carried("silent-owner", sized_access(INLINE_CARRY_CAP + 75))
    })
    .await
}

/// Nothing was ever written: the dispatch carries nothing and pins nothing to
/// the leg. It reports no `user_data`, and data written to the root AFTER the
/// dispatch is reported by the same leg.
#[tokio::test]
async fn test_cluster_queue_leg_without_data_stays_unpinned_e2e() -> Result<()> {
    let later = serde_json::json!({"kz_GVPID": "session-1_1700000999", "kz_connid": "conn-1"});
    run_cluster_routing_user_data_case(Variant {
        tag: "nodata",
        root: None,
        routing: None,
        replicated: false,
        owner: None,
        expect_answered: None,
        expect_hangup: Some(later.clone()),
        later_root: Some(later),
        routing_rewrite: None,
        same_node_agent: false,
        agent_hangs_up_first: false,
        late_replica_while_ringing: None,
        late_replica_after_answer: None,
        agent_node_root_write: None,
    })
    .await
}

/// The dispatched object is the leg's OWN object for the leg's whole
/// lifetime (review 2026-12-14 §3): a later rewrite of the routing session
/// does not reach it, and neither does a root-keyed write on the agent node —
/// that write is refused outright (review row 3: the shared root key once let
/// the leg's view replicate over the home node's object), the root's object
/// survives on its home node, and the leg reports the dispatched object to
/// the end.
#[tokio::test]
async fn test_cluster_queue_leg_keeps_its_dispatched_object_and_refuses_a_root_keyed_write_e2e(
) -> Result<()> {
    let mut merged = first_entry();
    merged["main_update"] = serde_json::json!("u1");
    run_cluster_routing_user_data_case(Variant {
        routing_rewrite: Some(serde_json::json!({"kz_GVPID": "session-1_1700000680", "kz_connid": "conn-1"})),
        agent_node_root_write: Some(merged),
        expect_hangup: Some(current_access()),
        ..Variant::carried("pinned", current_access())
    })
    .await
}

/// A leg on the dispatching node itself is a leg of that session (the
/// same-node difference stated in docs/rwi.md): it reports the session's
/// CURRENT object, so a later write to the routing session does reach it.
/// Only a leg on another node keeps the object it was dispatched with —
/// the `pinned` variant right above.
#[tokio::test]
async fn test_cluster_queue_leg_on_the_dispatching_node_follows_later_writes_e2e() -> Result<()> {
    let rewrite = serde_json::json!({"kz_GVPID": "session-1_1700000680", "kz_connid": "conn-1"});
    run_cluster_routing_user_data_case(Variant {
        same_node_agent: true,
        routing_rewrite: Some(rewrite.clone()),
        expect_hangup: Some(rewrite),
        ..Variant::carried("same-node", current_access())
    })
    .await
}

/// A copy of the root's object that lost the fire-and-forget replication
/// race arrives while the leg rings — after the dispatch snapshot is
/// installed. The leg's answered callback must carry the object it was
/// dispatched with, not the root's replica (vendor review row 1).
#[tokio::test]
async fn test_cluster_queue_leg_keeps_its_dispatched_object_when_a_root_replica_lands_while_ringing_e2e(
) -> Result<()> {
    run_cluster_routing_user_data_case(Variant {
        late_replica_while_ringing: Some(first_entry()),
        ..Variant::carried("late-ring", current_access())
    })
    .await
}

/// Review row 2, second direction: the AGENT hangs up first (before the
/// routing side). The leg's terminal event must still carry the dispatched
/// object, the root's ownership must survive the release, and the routing
/// side then ends normally.
#[tokio::test]
async fn test_cluster_queue_leg_agent_hangs_up_first_keeps_the_dispatched_object_e2e(
) -> Result<()> {
    run_cluster_routing_user_data_case(Variant {
        agent_hangs_up_first: true,
        ..Variant::carried("agent-first", current_access())
    })
    .await
}

/// The same replica landing after the leg answered must not reach the hangup
/// callback either (vendor review row 2).
#[tokio::test]
async fn test_cluster_queue_leg_keeps_its_dispatched_object_when_a_root_replica_lands_after_answer_e2e(
) -> Result<()> {
    run_cluster_routing_user_data_case(Variant {
        late_replica_after_answer: Some(first_entry()),
        ..Variant::carried("late-answer", current_access())
    })
    .await
}

/// With real replication wired, a root-keyed write on the agent node while
/// the leg is up must be refused (vendor review row 3): the root's object on
/// its home node survives unchanged, and the leg keeps the object it was
/// dispatched with instead of the written-over one.
#[tokio::test]
async fn test_cluster_root_keyed_write_on_the_agent_node_is_refused_e2e() -> Result<()> {
    let mut merged = first_entry();
    merged["main_update"] = serde_json::json!("u1");
    run_cluster_routing_user_data_case(Variant {
        agent_node_root_write: Some(merged),
        ..Variant::carried("root-write", current_access())
    })
    .await
}

/// Stand-in for the home node's AMI cluster endpoint on the agent node's peer
/// list, answering `cluster/get_userdata` as `answer` says. `Current` is
/// exactly what the real terminal does, from the home node's own gateway.
async fn start_owner_stub(gateway: RwiGatewayRef, answer: OwnerAnswer) -> Result<u16> {
    use axum::extract::State;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::Json;

    let path = format!(
        "{}/cluster/get_userdata",
        rustpbx::config::DEFAULT_AMI_PATH
    );
    let app = axum::Router::new()
        .route(
            &path,
            post(
                |State((gateway, answer)): State<(RwiGatewayRef, OwnerAnswer)>,
                 Json(body): Json<serde_json::Value>| async move {
                    let session_id = body["session_id"].as_str().unwrap_or_default().to_string();
                    match answer {
                        OwnerAnswer::Current => {
                            let (status, reply) = rustpbx::handler::ami::apply_userdata_get_local(
                                &gateway,
                                &session_id,
                            );
                            (status, Json(reply)).into_response()
                        }
                        OwnerAnswer::Empty => (
                            reqwest::StatusCode::OK,
                            Json(serde_json::json!({ "data": {} })),
                        )
                            .into_response(),
                        OwnerAnswer::Silent => {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                            (reqwest::StatusCode::OK, Json(serde_json::json!({}))).into_response()
                        }
                    }
                },
            ),
        )
        .with_state((gateway, answer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    rustpbx::utils::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    Ok(port)
}

async fn run_cluster_routing_user_data_case(variant: Variant) -> Result<()> {
    let tag = variant.tag;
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
    // The home node's owner endpoint as the agent node sees it: a stub
    // answering from node A's gateway, or nothing (port 0 never listens).
    let owner_ami_port = match variant.owner {
        Some(answer) => Some(start_owner_stub(gateway_a.clone(), answer).await?),
        None => None,
    };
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
        owner_ami_port.unwrap_or(0),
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
        owner_ami_port.unwrap_or(0),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let proxy_a: SocketAddr = format!("127.0.0.1:{}", port_a).parse()?;
    let proxy_b: SocketAddr = format!("127.0.0.1:{}", port_b).parse()?;
    let ua_port = |seed: u16| portpicker::pick_unused_port().unwrap_or(seed);

    // Usernames are unique: the locator DB is shared, duplicates fork the dial.
    let alice_root = Arc::new(create_ua(&format!("alice_root_{tag}"), proxy_a, ua_port(27110)).await?);
    let bob_root = create_ua(&format!("bob_root_{tag}"), proxy_a, ua_port(27112)).await?;
    let alice_back = Arc::new(create_ua(&format!("alice_back_{tag}"), proxy_a, ua_port(27114)).await?);
    let delta = create_ua(
        &format!("delta_{tag}"),
        if variant.same_node_agent { proxy_a } else { proxy_b },
        ua_port(27116),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let reentry_headers = vec![(CORRELATION_HEADER.to_string(), ROOT.to_string())];
    let registry_a = server_a.get_inner().active_call_registry.clone();
    let registry_b = server_b.get_inner().active_call_registry.clone();
    let owners = server_a.get_inner().session_registry.clone();
    let events_a = collect_tap(&gateway_a).await;
    let events_b = collect_tap(&gateway_b).await;
    // Where the agent leg lives: the home node itself, or the other node.
    let (agent_registry, agent_events, agent_gateway) = if variant.same_node_agent {
        (&registry_a, &events_a, &gateway_a)
    } else {
        (&registry_b, &events_b, &gateway_b)
    };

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
    if let Some(root) = &variant.root {
        set_user_data(&gateway_a, ROOT, root.clone());
    }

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
    // the dispatch — every other variant models the race where it NEVER does.
    if let Some(routing) = &variant.routing {
        set_user_data(&gateway_a, &routing_session, routing.clone());
    }
    if let Some(root) = &variant.root {
        gateway_b
            .write()
            .apply_remote_user_data(&ROOT.to_string(), Some(root.clone()));
    }
    if variant.replicated {
        let routing = variant
            .routing
            .as_ref()
            .expect("a replicated access wrote routing data");
        gateway_b
            .write()
            .apply_remote_user_data(&routing_session, Some(routing.clone()));
    }

    // DTMF 1 transfers the re-entry into the queue; the agent is registered
    // on the other node, so the agent leg is dispatched to a peer.
    alice_back.send_dtmf_info(&reentry, "1").await?;
    let agent_dialog = if let Some(replica) = &variant.late_replica_while_ringing {
        let dialog = wait_incoming_call(&delta).await?;
        let leg = agent_registry
            .get_handle_by_dialog(&dialog.call_id)
            .expect("the agent leg session is up while it rings")
            .session_id()
            .to_string();
        delta.ring_call(&dialog).await?;
        // Barrier: the leg's ringing callback proves the session is up and
        // the dispatch snapshot installed. A copy of the root's object that
        // lost the replication race arrives NOW, before the answer.
        let ringing = wait_for_event(&agent_events, "agent call_ringing", |event| {
            event.event_type == "call_ringing" && event.call_id.as_deref() == Some(leg.as_str())
        })
        .await?;
        // Row 1: the ringing callback ALREADY carries the dispatched object
        // — the snapshot installs before the first callback.
        assert_eq!(
            ringing.payload.get("user_data"),
            variant.expect_answered.as_ref(),
            "the ringing callback must already carry the dispatched object"
        );
        gateway_b
            .write()
            .apply_remote_user_data(&ROOT.to_string(), Some(replica.clone()));
        delta.answer_call(&dialog, Some(sdp.clone())).await?;
        dialog
    } else {
        answer_next_call(&delta, &sdp).await?
    };
    let agent_leg = agent_registry
        .get_handle_by_dialog(&agent_dialog.call_id)
        .expect("the node hosting the agent owns its dialog")
        .session_id()
        .to_string();
    assert_eq!(
        variant.same_node_agent,
        agent_leg == routing_session,
        "a same-node dispatch is a leg of the routing session; a cross-node dispatch is a session of its own"
    );
    // Correlation contract (2026-11-24, restored 2026-12-17): a queue
    // dispatch's agent leg rides the LOGICAL ROOT as its session id — its
    // callbacks reach the consumer under the queue call's id, never under a
    // per-dispatch generated one. Only a CONSULT dial splits.
    if !variant.same_node_agent {
        assert_eq!(
            agent_leg, ROOT,
            "a cross-node queue dispatch's agent leg must adopt the logical root's id (call_id == sessionId)"
        );
    }

    // The shape the fix relies on: the leg's root is the logical root. A
    // split (consult) child takes the routing session from the wire; an
    // ADOPTED queue leg shares the root's key — its user_data chain resolves
    // through the root (the dispatch carry rides the same key), so its meta
    // has no routing hop (the historical adopted-leg shape).
    let leg_meta = agent_gateway
        .read()
        .meta_store
        .get_sync(&agent_leg)
        .expect("agent leg meta");
    assert_eq!(leg_meta.session_id.as_deref(), Some(ROOT));
    if variant.same_node_agent {
        assert_eq!(
            leg_meta.routing_session_id.as_deref(),
            Some(routing_session.as_str())
        );
    } else {
        assert_eq!(
            leg_meta.routing_session_id, None,
            "an adopted queue leg shares the root's key and carries no routing hop"
        );
    }

    let owner = owners
        .lookup_owner_checked(ROOT)
        .await?
        .expect("the root's ownership row must exist while the call is live");
    assert_eq!(
        owner,
        format!("127.0.0.1:{port_a}"),
        "the adopted leg must not overwrite the root's ownership row (review §3)"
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
    // The home node resolves the access's data through its own chain — that
    // is what the queue-side callback reports.
    let queue_expected = variant.routing.as_ref().or(variant.root.as_ref());
    assert_eq!(
        queue_side.payload.get("user_data"),
        queue_expected,
        "the queue-side callback carries the current queue access's business data"
    );
    // The agent leg's own callbacks. On another node the leg is a session of
    // its own and reports `leg_role: agent`. On the dispatching node it is a
    // leg of the routing session: its answered callback names it by the leg
    // id the queue-side callback carries, and a plain callee leg has no
    // leg-scoped teardown record — the session event is its only one.
    let agent_leg_id = queue_side.payload.get("leg_id").cloned();
    let is_agent_callback = |event: &RwiEvent| {
        event.call_id.as_deref() == Some(agent_leg.as_str())
            && if variant.same_node_agent {
                if event.event_type == "call_answered" {
                    event.payload.get("leg_id") == agent_leg_id.as_ref()
                } else {
                    event.payload.get("leg_id").is_none()
                }
            } else {
                event.payload["leg_role"] == "agent"
            }
    };
    let agent_answer = wait_for_event(
        &agent_events,
        "agent call_answered",
        |event| event.event_type == "call_answered" && is_agent_callback(event),
    )
    .await?;
    if variant.same_node_agent {
        assert_eq!(agent_answer.payload["routing_session_id"], routing_session);
    } else {
        assert_eq!(
            agent_answer.payload.get("routing_session_id"), None,
            "an adopted queue leg's callbacks carry no routing hop (the root's id is their own)"
        );
    }
    assert_eq!(
        agent_answer.payload.get("user_data"),
        variant.expect_answered.as_ref(),
        "the agent-answer callback must carry the current queue access's business data"
    );

    // A root-object copy that lost the replication race can also arrive
    // after the leg answered (row 2). The dispatched object must outlive it.
    if let Some(replica) = &variant.late_replica_after_answer {
        gateway_b
            .write()
            .apply_remote_user_data(&ROOT.to_string(), Some(replica.clone()));
    }
    // A root-keyed write on the agent node while the leg is up (row 3): the
    // root's data belongs to its home node, so the write must be refused —
    // nothing of it may reach either node's view of the call.
    if let Some(merged) = &variant.agent_node_root_write {
        wire_real_replication(&gateway_a, &gateway_b);
        let attempted = gateway_b.write().set_user_data(
            &ROOT.to_string(),
            merged.as_object().expect("an object").clone(),
        );
        assert!(
            attempted.is_err(),
            "a root-keyed write on the agent node must be refused: the root's object belongs to its home node"
        );
    }

    // An access that never had data must not have pinned anything to the
    // leg: data written to the root afterwards is reported by the same leg.
    if let Some(later) = &variant.later_root {
        set_user_data(&gateway_a, ROOT, later.clone());
        gateway_b
            .write()
            .apply_remote_user_data(&ROOT.to_string(), Some(later.clone()));
    }
    // After the dispatch the routing session may be rewritten (the
    // application prepares the next access): the leg keeps the object it was
    // dispatched with — a root-keyed write on the agent node cannot change it
    // either (it is refused, see above).
    if let Some(rewrite) = &variant.routing_rewrite {
        set_user_data(&gateway_a, &routing_session, rewrite.clone());
        gateway_b
            .write()
            .apply_remote_user_data(&routing_session, Some(rewrite.clone()));
    }

    // The caller hangs up: the routing session ends on its home node first
    // and the removal reaches the agent node while the agent leg is still up.
    gateway_b
        .write()
        .apply_remote_user_data(&routing_session, None);
    // Hang-up direction (review row 2): by default the ROUTING side hangs
    // up first; the agent-hangs-up-first variant flips it — both orders
    // must keep the leg's terminal event on the dispatched object.
    if variant.agent_hangs_up_first {
        delta.hangup(&agent_dialog).await?;
        alice_back.hangup(&reentry).await?;
    } else {
        alice_back.hangup(&reentry).await?;
    }
    wait_for_owner_removal(&owners, &routing_session).await?;
    // The agent leg adopted the root's id and owns NO registry row: the
    // root's row survives this leg's release (the reverse of the old
    // wait-for-removal, which passed only because the leg overwrote the
    // row and then erased it — review §3).
    let owner = owners
        .lookup_owner_checked(ROOT)
        .await?
        .expect("the root's ownership row must survive the agent leg's release");
    assert_eq!(
        owner,
        format!("127.0.0.1:{port_a}"),
        "the root's ownership must survive the agent leg's release"
    );
    let agent_hangup = wait_for_event(
        &agent_events,
        "agent call_hangup",
        |event| event.event_type == "call_hangup" && is_agent_callback(event),
    )
    .await?;
    assert_eq!(
        agent_hangup.payload.get("user_data"),
        variant.expect_hangup.as_ref(),
        "terminal events keep the data the leg was dispatched with until it is gone"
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

    // The root's object on its home node must have survived the agent leg's
    // whole lifetime untouched (row 3's write never reached it).
    if variant.agent_node_root_write.is_some() {
        let root_now = gateway_a.read().get_user_data(&ROOT.to_string());
        assert_eq!(
            serde_json::Value::Object(root_now),
            variant.root.clone().expect("the root-write variant seeds root data"),
            "the root's object on its home node must survive the agent leg untouched"
        );
    }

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
        "delta1_xg", "delta2_xg", generated_dir.path(), records.clone(), 0,
    )
    .await?;
    let server_b = start_server(
        &db_url, port_b, port_a, gateway_b.clone(), ivr_file.path(), g_endpoint,
        "delta1_xg", "delta2_xg", generated_dir.path(), records, 0,
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let proxy_a: SocketAddr = format!("127.0.0.1:{}", port_a).parse()?;
    let proxy_b: SocketAddr = format!("127.0.0.1:{}", port_b).parse()?;
    let ua_port = |seed: u16| portpicker::pick_unused_port().unwrap_or(seed);

    let alice0 = Arc::new(create_ua("alice0_xg", proxy_a, ua_port(27220)).await?);
    let bob0 = create_ua("bob0_xg", proxy_a, ua_port(27222)).await?;
    let alice = Arc::new(create_ua("alice_xg", proxy_a, ua_port(27224)).await?);
    let delta1 = create_ua("delta1_xg", proxy_b, ua_port(27226)).await?;
    let delta2 = create_ua("delta2_xg", proxy_b, ua_port(27228)).await?;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let reentry_headers = vec![(CORRELATION_HEADER.to_string(), ROOT.to_string())];
    let registry_a = server_a.get_inner().active_call_registry.clone();
    let owners = server_a.get_inner().session_registry.clone();
    let registry_b = server_b.get_inner().active_call_registry.clone();
    let _events_a = collect_tap(&gateway_a).await;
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
                // An adopted queue leg rides the root's id; the round is
                // identified by the dispatched agent's attribution.
                && event.call_id.as_deref() == Some(ROOT)
                && event.payload.get("leg_role").and_then(serde_json::Value::as_str) == Some("agent")
                // The round is identified by the value it must carry: a
                // cross-group leak (v0 / the other round) never matches.
                && event.payload.get("user_data") == Some(&v1)
        },
    )
    .await?;
    check_round(&a1.payload, &v1, "round-1 answered");

    // Let the dispatch re-INVITE (bridge delta1 into the customer dialog)
    // settle before hanging up — a BYE crossing the in-flight re-INVITE
    // leaks the agent leg (see AGENTS "派发桥接挂断竞态").
    tokio::time::sleep(Duration::from_millis(1200)).await;
    alice.hangup(&r1).await?;
    wait_for_owner_removal(&owners, &ra1).await?;
    // The round-1 agent leg adopted the root's id: no ownership row of its
    // own — the root's row (home node) must survive this release.
    let owner = owners
        .lookup_owner_checked(ROOT)
        .await?
        .expect("the root's ownership row must survive the round-1 release");
    assert_eq!(
        owner,
        format!("127.0.0.1:{port_a}"),
        "the root's ownership must survive the round-1 agent release"
    );
    let h1 = wait_for_event(
        &events_b,
        "round-1 call_hangup",
        |event| {
            event.event_type == "call_hangup"
                && event.call_id.as_deref() == Some(ROOT)
                && event.payload.get("leg_role").and_then(serde_json::Value::as_str) == Some("agent")
                && event.payload.get("user_data") == Some(&v1)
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
                && event.call_id.as_deref() == Some(ROOT)
                && event.payload.get("leg_role").and_then(serde_json::Value::as_str) == Some("agent")
                && event.payload.get("user_data") == Some(&v2)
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

    tokio::time::sleep(Duration::from_millis(1200)).await;
    alice.hangup(&r2).await?;
    wait_for_owner_removal(&owners, &ra2).await?;
    // Round-2's agent leg likewise owns no registry row.
    let owner = owners
        .lookup_owner_checked(ROOT)
        .await?
        .expect("the root's ownership row must survive the round-2 release");
    assert_eq!(
        owner,
        format!("127.0.0.1:{port_a}"),
        "the root's ownership must survive the round-2 agent release"
    );
    let h2 = wait_for_event(
        &events_b,
        "round-2 call_hangup",
        |event| {
            event.event_type == "call_hangup"
                && event.call_id.as_deref() == Some(ROOT)
                && event.payload.get("leg_role").and_then(serde_json::Value::as_str) == Some("agent")
                && event.payload.get("user_data") == Some(&v2)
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

/// Two nodes without trunks or routes: every session is a plain registered
/// call, so none of them is trunk-rooted. They share the cluster session
/// registry (the oversized-object fetch resolves the owner through it), and
/// `peer_ami_port` is where their peer entry's AMI endpoint lives.
async fn start_plain_server(
    db_url: &str,
    port: u16,
    peer_port: u16,
    gateway: RwiGatewayRef,
    peer_ami_port: u16,
) -> Result<Arc<rustpbx::proxy::server::SipServer>> {
    let config = Arc::new(ProxyConfig {
        addr: "127.0.0.1".to_string(),
        udp_port: Some(port),
        modules: Some(vec!["registrar".to_string(), "call".to_string()]),
        ensure_user: Some(false),
        ..Default::default()
    });
    let peer_addr: SocketAddr = format!("127.0.0.1:{}", peer_port).parse().unwrap();
    let peers = [port, peer_port]
        .into_iter()
        .map(|sip_port| ClusterPeer {
            addr: "127.0.0.1".to_string(),
            sip_port,
            ami_port: peer_ami_port,
        })
        .collect();
    let server = Arc::new(
        SipServerBuilder::new(config)
            .with_cluster_peers(vec![peer_addr])
            .with_cluster_config(Some(ClusterConfig {
                peers,
                ..Default::default()
            }))
            .with_database_connection(rustpbx::models::create_db(db_url, None).await?)
            .with_user_backend(Box::new(MemoryUserBackend::new(None)))
            .with_locator(Box::new(DbLocator::new(db_url.to_string()).await?))
            .with_cancel_token(CancellationToken::new())
            .with_rwi_gateway(gateway)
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

/// A session's resolved object as a JSON value (the gateway hands back a map).
fn object_of(gateway: &RwiGatewayRef, session_id: &str) -> serde_json::Value {
    serde_json::Value::Object(gateway.read().get_user_data(&session_id.to_string()))
}

/// One consult leg in the two-node plain harness.
struct ConsultCase {
    tag: &'static str,
    /// A second phone on the main call's node places the consult call — a
    /// session of its own whose root is the main call, as a consult through
    /// a queue would be — and THAT session dials the expert. Otherwise the
    /// main call dials the expert itself.
    via_child: bool,
    /// The expert registers on the main call's node instead of the other one.
    same_node: bool,
    /// Node A's owner endpoint answers a fetch: an object over the inline cap
    /// is pulled from there. Otherwise nothing listens on the peer entry.
    pull: bool,
}

/// What [`run_consult_case`] sets up: the main call is up, and so is the
/// session that will dial the expert. Nothing has been written to the
/// gateways and no replication is wired yet — each case seeds its own race.
struct ConsultRig {
    _db: NamedTempFile,
    server_a: Arc<rustpbx::proxy::server::SipServer>,
    server_b: Arc<rustpbx::proxy::server::SipServer>,
    gateway_a: RwiGatewayRef,
    gateway_b: RwiGatewayRef,
    events_a: TapLog,
    events_b: TapLog,
    caller: Arc<TestUa>,
    main_call: rsipstack::dialog::DialogId,
    expert: TestUa,
    expert_user: String,
    sdp: String,
    /// The consult child: the phone that placed the consult call, that
    /// call's dialog, and the party it called (kept registered).
    consult_phone: Option<TestUa>,
    consult_call: Option<rsipstack::dialog::DialogId>,
    _peer: Option<TestUa>,
    same_node: bool,
    /// The main call, on node A.
    main: String,
    /// The session that dials the expert: the main call, or its child.
    dispatcher: String,
}

async fn run_consult_case(case: &ConsultCase) -> Result<ConsultRig> {
    let _ = tracing_subscriber::fmt::try_init();

    let db = NamedTempFile::new()?;
    let db_url = format!("sqlite:{}", db.path().to_string_lossy());
    let gateway_a = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));
    let gateway_b = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));
    let owner_ami_port = match case.pull {
        true => Some(start_owner_stub(gateway_a.clone(), OwnerAnswer::Current).await?),
        false => None,
    };
    let port_a = portpicker::pick_unused_port().unwrap_or(16330);
    let port_b = portpicker::pick_unused_port().unwrap_or(16331);
    let peer_ami_port = owner_ami_port.unwrap_or(0);
    let server_a =
        start_plain_server(&db_url, port_a, port_b, gateway_a.clone(), peer_ami_port).await?;
    let server_b =
        start_plain_server(&db_url, port_b, port_a, gateway_b.clone(), peer_ami_port).await?;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let proxy_a: SocketAddr = format!("127.0.0.1:{}", port_a).parse()?;
    let proxy_b: SocketAddr = format!("127.0.0.1:{}", port_b).parse()?;
    let ua_port = |seed: u16| portpicker::pick_unused_port().unwrap_or(seed);
    let caller = Arc::new(
        create_ua(&format!("caller_{}", case.tag), proxy_a, ua_port(27310)).await?,
    );
    let advisor_user = format!("advisor_{}", case.tag);
    let advisor = create_ua(&advisor_user, proxy_a, ua_port(27312)).await?;
    let expert_user = format!("expert_{}", case.tag);
    let expert_proxy = if case.same_node { proxy_a } else { proxy_b };
    let expert = create_ua(&expert_user, expert_proxy, ua_port(27314)).await?;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let events_a = collect_tap(&gateway_a).await;
    let events_b = collect_tap(&gateway_b).await;
    let registry_a = server_a.get_inner().active_call_registry.clone();

    // The main call: both parties on node A.
    let up = {
        let caller = caller.clone();
        let sdp = sdp.clone();
        rustpbx::utils::spawn(async move { caller.make_call(&advisor_user, Some(sdp)).await })
    };
    answer_next_call(&advisor, &sdp).await?;
    let main_call = tokio::time::timeout(Duration::from_secs(5), up)
        .await
        .map_err(|_| anyhow!("the main call timed out"))?
        .map_err(|e| anyhow!("the main call join: {e:#}"))?
        .map_err(|e| anyhow!("the main call: {e:#}"))?;
    let main = registry_a
        .get_handle_by_dialog(&main_call.call_id)
        .expect("main call handle")
        .session_id()
        .to_string();

    // The consult child: a second phone on node A places the consult call,
    // naming the main call as its root (RFC 7433 UUI leg intent + the
    // Session-ID header). The proxy keeps that call's session apart from the
    // main call and records the main call as its root.
    let (mut consult_phone, mut consult_call, mut peer) = (None, None, None);
    let dispatcher = if case.via_child {
        let phone_ua = create_ua(&format!("phone_{}", case.tag), proxy_a, ua_port(27316)).await?;
        let peer_user = format!("peer_{}", case.tag);
        let peer_ua = create_ua(&peer_user, proxy_a, ua_port(27318)).await?;
        tokio::time::sleep(Duration::from_millis(250)).await;
        let up = {
            let consult_phone = phone_ua.clone();
            let sdp = sdp.clone();
            let peer_user = peer_user.clone();
            let main = main.clone();
            rustpbx::utils::spawn(async move {
                consult_phone
                    .make_call_with_headers(
                        &peer_user,
                        Some(sdp),
                        vec![
                            (
                                "User-to-User".to_string(),
                                format!(
                                    "self-dial;encoding=ascii;purpose=call-center;leg=consult;session-id={main}"
                                ),
                            ),
                            ("Session-ID".to_string(), main.clone()),
                        ],
                    )
                    .await
            })
        };
        answer_next_call(&peer_ua, &sdp).await?;
        let call = tokio::time::timeout(Duration::from_secs(5), up)
            .await
            .map_err(|_| anyhow!("the consult call timed out"))?
            .map_err(|e| anyhow!("the consult call join: {e:#}"))?
            .map_err(|e| anyhow!("the consult call: {e:#}"))?;
        let dispatcher = registry_a
            .get_handle_by_dialog(&call.call_id)
            .expect("the consult child owns the consulting phone's dialog")
            .session_id()
            .to_string();
        consult_phone = Some(phone_ua);
        peer = Some(peer_ua);
        consult_call = Some(call);
        dispatcher
    } else {
        main.clone()
    };
    Ok(ConsultRig {
        _db: db,
        server_a,
        server_b,
        gateway_a,
        gateway_b,
        events_a,
        events_b,
        caller,
        main_call,
        expert,
        expert_user,
        sdp,
        consult_phone,
        consult_call,
        _peer: peer,
        same_node: case.same_node,
        main,
        dispatcher,
    })
}

impl ConsultRig {
    /// Node 0 is the main call's; node 1 is the other one.
    fn server(&self, node: usize) -> &Arc<rustpbx::proxy::server::SipServer> {
        if node == 0 {
            &self.server_a
        } else {
            &self.server_b
        }
    }

    fn gateway(&self, node: usize) -> RwiGatewayRef {
        if node == 0 {
            self.gateway_a.clone()
        } else {
            self.gateway_b.clone()
        }
    }

    fn events(&self, node: usize) -> &TapLog {
        if node == 0 {
            &self.events_a
        } else {
            &self.events_b
        }
    }

    /// The node hosting the expert: the main call's, or the other one.
    fn expert_node(&self) -> usize {
        if self.same_node {
            0
        } else {
            1
        }
    }

    /// Whether a node runs a live session with this id.
    fn hosts(&self, node: usize, id: &str) -> bool {
        self.server(node)
            .get_inner()
            .active_call_registry
            .get_handle(id)
            .is_some()
    }

    /// What the cluster does with a write or a removal on one node: it
    /// reaches the other node as a replicated change.
    fn wire_replication(&self) {
        let (a, b) = (self.gateway_a.clone(), self.gateway_b.clone());
        self.gateway_a
            .write()
            .set_user_data_sync(Some(std::sync::Arc::new(
                move |id: &String, data: Option<serde_json::Value>| {
                    b.write().apply_remote_user_data(id, data);
                },
            )));
        self.gateway_b
            .write()
            .set_user_data_sync(Some(std::sync::Arc::new(
                move |id: &String, data: Option<serde_json::Value>| {
                    a.write().apply_remote_user_data(id, data);
                },
            )));
    }

    /// The dispatching session dials the expert as a consult leg and the
    /// expert is rung. Returns the expert's dialog and the consulted leg's
    /// own session id, on the node hosting the expert.
    async fn dial_expert(&self) -> Result<(rsipstack::dialog::DialogId, String)> {
        self.server(0)
            .get_inner()
            .active_call_registry
            .get_handle(&self.dispatcher)
            .expect("the dispatching session is live")
            .send_command(CallCommand::LegAdd {
                source_leg: Some(LegId::new("callee")),
                target: self.expert_user.clone(),
                leg_id: Some(LegId::new("consult")),
                headers: Default::default(),
                purpose: Some(LegPurpose::Consult),
            })?;
        let mut dialog = None;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while dialog.is_none() && std::time::Instant::now() < deadline {
            for event in self.expert.process_dialog_events().await? {
                if let TestUaEvent::IncomingCall(id, _) = event {
                    self.expert.ring_call(&id).await?;
                    dialog = Some(id);
                    break;
                }
            }
            if dialog.is_none() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let dialog = dialog.ok_or_else(|| anyhow!("the consult leg never reached the expert"))?;
        let consulted = self
            .server(self.expert_node())
            .get_inner()
            .active_call_registry
            .get_handle_by_dialog(&dialog.call_id)
            .expect("the node hosting the expert owns the consulted leg")
            .session_id()
            .to_string();
        Ok((dialog, consulted))
    }

    async fn answer_expert(&self, dialog: &rsipstack::dialog::DialogId) -> Result<()> {
        self.expert.answer_call(dialog, Some(self.sdp.clone())).await?;
        Ok(())
    }

    /// The dispatching session releases its consult leg; the main call goes on.
    fn release_consult_leg(&self) -> Result<()> {
        self.server(0)
            .get_inner()
            .active_call_registry
            .get_handle(&self.dispatcher)
            .expect("the dispatching session is live")
            .send_command(CallCommand::LegRemove {
                leg_id: LegId::new("consult"),
                reason: None,
            })?;
        Ok(())
    }
}

/// A consult through a child session, dispatched to an expert on the other
/// node (vendor review 2026-12-16: the main call's object was overwritten with
/// the consult's).
///
/// The dispatching session is NOT trunk-rooted, so its dial was never a split
/// dispatch: the receiving node adopted the main call's id — the logical
/// root — as the consulted leg's own session id. Two nodes then ran a live
/// session with one id, and everything the consulted leg did to "its" object
/// hit the main call's: the dispatched object was installed under the main
/// call's key, an update of the main call that landed on that node was written
/// back to the main call's home node with the consult's fields in it.
///
/// The consulted leg must be a session of its own: it carries the consult's
/// object from its first callback to its last, and the main call's object on
/// its home node is only ever what the application writes there.
#[tokio::test]
async fn test_cluster_consult_leg_carries_the_dispatching_session_user_data_e2e() -> Result<()> {
    let rig = run_consult_case(&ConsultCase {
        tag: "ct",
        via_child: true,
        same_node: false,
        pull: false,
    })
    .await?;
    assert_ne!(rig.dispatcher, rig.main, "the consult child is a session of its own");
    assert_eq!(
        rig.gateway(0)
            .read()
            .meta_store
            .get_sync(&rig.dispatcher)
            .expect("consult child meta")
            .session_id
            .as_deref(),
        Some(rig.main.as_str()),
        "the consult child is a child of the main call"
    );

    // Written before any replication is wired, so the other node can be left
    // holding the replica of an EARLIER write to the main call.
    let main_object = serde_json::json!({"test_owner": "main", "main_only": "m1"});
    let older = serde_json::json!({"test_owner": "main", "main_only": "m0"});
    let consult_object = serde_json::json!({"test_owner": "consult", "child_only": "c1"});
    set_user_data(&rig.gateway(0), &rig.main, main_object.clone());
    set_user_data(&rig.gateway(0), &rig.dispatcher, consult_object.clone());
    rig.gateway(1)
        .write()
        .apply_remote_user_data(&rig.main, Some(older.clone()));
    rig.wire_replication();

    let mark = rig.events(1).lock().unwrap().len();
    let (expert_dialog, consulted) = rig.dial_expert().await?;
    // Every property is recorded before any of them is reported, so a
    // regression names all that it breaks at once.
    let mut broken = Vec::new();
    let mut check = |ok: bool, what: &'static str| {
        if !ok {
            broken.push(what);
        }
    };
    check(
        consulted != rig.main,
        "the consulted leg's session id is the main call's",
    );
    check(
        !rig.hosts(1, &rig.main),
        "the other node runs a session with the main call's id",
    );
    let leg_meta = rig
        .gateway(1)
        .read()
        .meta_store
        .get_sync(&consulted)
        .expect("consulted leg meta");
    check(
        leg_meta.session_id.as_deref() == Some(rig.main.as_str()),
        "the consulted leg's root is not the main call",
    );
    check(
        leg_meta.routing_session_id.as_deref() == Some(rig.dispatcher.as_str()),
        "the consulted leg's routing session is not the consult child",
    );
    check(
        object_of(&rig.gateway(1), &rig.main) == older,
        "the dispatch wrote under the main call's key on the other node",
    );
    let is_leg = |event: &RwiEvent| event.call_id.as_deref() == Some(consulted.as_str());
    let ringing = wait_for_event_since(
        rig.events(1),
        mark,
        "consulted call_ringing",
        |event| event.event_type == "call_ringing" && is_leg(event),
    )
    .await?;
    check(
        ringing.payload.get("user_data") == Some(&consult_object),
        "the consulted leg's first callback does not carry the consult object",
    );
    rig.answer_expert(&expert_dialog).await?;
    let answered = wait_for_event_since(
        rig.events(1),
        mark,
        "consulted call_answered",
        |event| event.event_type == "call_answered" && is_leg(event),
    )
    .await?;
    check(
        answered.payload.get("user_data") == Some(&consult_object),
        "the consulted leg's answered callback does not carry the consult object",
    );

    // The application updates the main call's object while the consult is
    // up. As the console routes it, the request lands on whichever node runs
    // a session with that id, and is a read-modify-write of what that node
    // answers.
    let hosting = if rig.hosts(1, &rig.main) { 1 } else { 0 };
    let mut seen = object_of(&rig.gateway(hosting), &rig.main);
    seen["main_update"] = serde_json::json!("u1");
    set_user_data(&rig.gateway(hosting), &rig.main, seen);
    let mut main_updated = main_object.clone();
    main_updated["main_update"] = serde_json::json!("u1");
    check(
        object_of(&rig.gateway(0), &rig.main) == main_updated,
        "an update of the main call during the consult did not leave the main call's own object on its home node",
    );

    // The consult leg ends while the main call goes on.
    rig.release_consult_leg()?;
    let mark = rig.events(1).lock().unwrap().len();
    let hangup = wait_for_event_since(
        rig.events(1),
        mark,
        "consulted call_hangup",
        |event| event.event_type == "call_hangup" && is_leg(event),
    )
    .await?;
    check(
        hangup.payload.get("user_data") == Some(&consult_object),
        "the consulted leg's last callback does not carry the consult object",
    );
    check(
        rig.hosts(0, &rig.main),
        "the main call did not outlive the consult leg",
    );
    check(
        object_of(&rig.gateway(0), &rig.main) == main_updated,
        "the main call's object did not outlive the consult leg",
    );
    assert!(broken.is_empty(), "broken: {broken:#?}");
    rig.caller.hangup(&rig.main_call).await?;
    Ok(())
}

/// Row 4 of the vendor review: the consult flow's dial sent with the QUEUE's
/// purpose (`Agent`) does not split — the receiving node adopts the main
/// call's id and the leg must then behave exactly like a queue dispatch. The
/// dispatched object must not land under the main call's key, a root-keyed
/// write on the agent node must be refused, the main call's object must
/// survive untouched (and stay writable on its home node), and the leg's
/// callbacks must keep the dispatched object to the end.
#[tokio::test]
async fn test_cluster_agent_purpose_dial_from_the_consult_flow_stays_leg_private_e2e() -> Result<()>
{
    let rig = run_consult_case(&ConsultCase {
        tag: "ap",
        via_child: true,
        same_node: false,
        pull: false,
    })
    .await?;
    let main_object = serde_json::json!({"test_owner": "main", "main_only": "m1"});
    let older = serde_json::json!({"test_owner": "main", "main_only": "m0"});
    let consult_object = serde_json::json!({"test_owner": "consult", "child_only": "c1"});
    set_user_data(&rig.gateway(0), &rig.main, main_object.clone());
    set_user_data(&rig.gateway(0), &rig.dispatcher, consult_object.clone());
    rig.gateway(1)
        .write()
        .apply_remote_user_data(&rig.main, Some(older.clone()));
    rig.wire_replication();

    // The consult flow's dial, sent with the queue's purpose — everything
    // else identical to the consult test above.
    rig.server(0)
        .get_inner()
        .active_call_registry
        .get_handle(&rig.dispatcher)
        .expect("the dispatching session is live")
        .send_command(CallCommand::LegAdd {
            source_leg: Some(LegId::new("callee")),
            target: rig.expert_user.clone(),
            leg_id: Some(LegId::new("consult")),
            headers: Default::default(),
            purpose: Some(LegPurpose::Agent),
        })?;
    let expert_dialog = wait_incoming_call(&rig.expert).await?;
    rig.expert.ring_call(&expert_dialog).await?;
    let consulted = rig
        .server(rig.expert_node())
        .get_inner()
        .active_call_registry
        .get_handle_by_dialog(&expert_dialog.call_id)
        .expect("the node hosting the expert owns the leg")
        .session_id()
        .to_string();

    // An agent-purpose dial does not split: the leg adopts the main call's
    // id (the queue callbacks' correlation contract).
    assert_eq!(
        consulted, rig.main,
        "an agent-purpose dial adopts the main call's id"
    );
    assert!(rig.hosts(1, &rig.main), "the agent node hosts the adopted leg");

    let is_leg = |event: &RwiEvent| event.call_id.as_deref() == Some(consulted.as_str());
    let mark = rig.events(1).lock().unwrap().len();
    let ringing = wait_for_event_since(
        rig.events(1),
        mark,
        "leg ringing",
        |event| event.event_type == "call_ringing" && is_leg(event),
    )
    .await?;
    assert_eq!(
        ringing.payload.get("user_data"),
        Some(&consult_object),
        "the adopted leg's first callback carries the dispatched object"
    );
    rig.answer_expert(&expert_dialog).await?;
    let answered = wait_for_event_since(
        rig.events(1),
        mark,
        "leg answered",
        |event| event.event_type == "call_answered" && is_leg(event),
    )
    .await?;
    assert_eq!(
        answered.payload.get("user_data"),
        Some(&consult_object),
        "the adopted leg's answered callback carries the dispatched object"
    );

    // The read-modify-write the console would execute for the main call's id
    // lands on the agent node (the leg hosts that id here) — and must be
    // refused there: the main call's object belongs to its home node.
    let mut seen = object_of(&rig.gateway(1), &rig.main);
    seen["main_update"] = serde_json::json!("u1");
    let refused = rig.gateway(1).write().set_user_data(
        &rig.main,
        seen.as_object().expect("an object").clone(),
    );
    assert!(
        refused.is_err(),
        "a root-keyed write on the agent node must be refused"
    );
    assert_eq!(
        object_of(&rig.gateway(0), &rig.main),
        main_object,
        "the main call's object on its home node must survive the refused write"
    );

    // The leg keeps the dispatched object to the end, and the main call's
    // object stays writable on its home node.
    rig.release_consult_leg()?;
    let hangup = wait_for_event_since(
        rig.events(1),
        mark,
        "leg hangup",
        |event| event.event_type == "call_hangup" && is_leg(event),
    )
    .await?;
    assert_eq!(
        hangup.payload.get("user_data"),
        Some(&consult_object),
        "the adopted leg's last callback carries the dispatched object"
    );
    let mut main_updated = main_object.clone();
    main_updated["main_update"] = serde_json::json!("u1");
    set_user_data(&rig.gateway(0), &rig.main, main_updated);
    rig.caller.hangup(&rig.main_call).await?;
    Ok(())
}

/// The consult carry across the codec's boundaries: exactly at the inline
/// cap, one byte over it (fetched by name), an explicit clear, and nothing
/// written at all. The consulted leg keeps its own session id throughout.
#[tokio::test]
async fn test_cluster_consult_leg_carries_cleared_boundary_and_oversized_objects_e2e() -> Result<()> {
    // (tag, the dispatching session's object, the fetch road is needed)
    let cases: [(&'static str, Option<serde_json::Value>, bool); 4] = [
        ("cap", Some(sized_access(INLINE_CARRY_CAP)), false),
        ("over", Some(sized_access(INLINE_CARRY_CAP + 1)), true),
        ("clear", Some(serde_json::json!({})), false),
        ("unset", None, false),
    ];
    for (tag, object, pull) in cases {
        let rig = run_consult_case(&ConsultCase {
            tag,
            via_child: false,
            same_node: false,
            pull,
        })
        .await?;
        if let Some(object) = &object {
            set_user_data(&rig.gateway(0), &rig.dispatcher, object.clone());
        }
        rig.wire_replication();
        let mark = rig.events(1).lock().unwrap().len();
        let (expert_dialog, consulted) = rig.dial_expert().await?;
        assert_ne!(consulted, rig.main, "{tag}: the consulted leg's session id is the main call's");
        let is_leg = |event: &RwiEvent| event.call_id.as_deref() == Some(consulted.as_str());
        rig.answer_expert(&expert_dialog).await?;
        let answered = wait_for_event_since(
            rig.events(1),
            mark,
            "consulted call_answered",
            |event| event.event_type == "call_answered" && is_leg(event),
        )
        .await?;
        assert_eq!(
            answered.payload.get("user_data"),
            object.as_ref(),
            "{tag}: the consulted leg's answered callback"
        );
        rig.caller.hangup(&rig.main_call).await?;
        let hangup = wait_for_event_since(
            rig.events(1),
            mark,
            "consulted call_hangup",
            |event| event.event_type == "call_hangup" && is_leg(event),
        )
        .await?;
        assert_eq!(
            hangup.payload.get("user_data"),
            object.as_ref(),
            "{tag}: the consulted leg's last callback"
        );
    }
    Ok(())
}

/// The same consult on one node (the review's control case): nothing leaves
/// the node, the consulted leg is a leg of the consult session itself, and
/// it reports that session's object.
#[tokio::test]
async fn test_cluster_same_node_consult_leg_stays_a_leg_of_its_session_e2e() -> Result<()> {
    let rig = run_consult_case(&ConsultCase {
        tag: "sn",
        via_child: true,
        same_node: true,
        pull: false,
    })
    .await?;
    let main_object = serde_json::json!({"test_owner": "main", "main_only": "m1"});
    let consult_object = serde_json::json!({"test_owner": "consult", "child_only": "c1"});
    set_user_data(&rig.gateway(0), &rig.main, main_object.clone());
    set_user_data(&rig.gateway(0), &rig.dispatcher, consult_object.clone());
    rig.wire_replication();

    let mark = rig.events(0).lock().unwrap().len();
    let (expert_dialog, consulted) = rig.dial_expert().await?;
    assert_eq!(
        consulted, rig.dispatcher,
        "on one node the consulted leg is a leg of the consult session itself"
    );
    let is_leg = |event: &RwiEvent| {
        event.call_id.as_deref() == Some(consulted.as_str())
            && event.payload.get("leg_id").and_then(|id| id.as_str()) == Some("consult")
    };
    rig.answer_expert(&expert_dialog).await?;
    let answered = wait_for_event_since(
        rig.events(0),
        mark,
        "consulted call_answered",
        |event| event.event_type == "call_answered" && is_leg(event),
    )
    .await?;
    assert_eq!(answered.payload.get("user_data"), Some(&consult_object));

    let mut main_updated = main_object.clone();
    main_updated["main_update"] = serde_json::json!("u1");
    set_user_data(&rig.gateway(0), &rig.main, main_updated.clone());

    // The consult call ends while the main call goes on. Its leg faces the
    // expert's phone: that BYE is only answered while the phone's events
    // are pumped.
    rig.consult_phone
        .as_ref()
        .expect("via_child")
        .hangup(rig.consult_call.as_ref().expect("the consult call"))
        .await?;
    for _ in 0..50 {
        rig.expert.process_dialog_events().await?;
        if !rig.hosts(0, &rig.dispatcher) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!rig.hosts(0, &rig.dispatcher), "the consult child ended");
    assert!(rig.hosts(0, &rig.main), "the main call outlives the consult");
    assert_eq!(
        object_of(&rig.gateway(0), &rig.main),
        main_updated,
        "the main call's object is only ever what the application writes there"
    );
    rig.caller.hangup(&rig.main_call).await?;
    Ok(())
}

/// A dispatching node that does not split this dial (an older version) leaves
/// the receiving leg no choice but to adopt the logical root's id — the key
/// the root session uses on its home node. The carried object must not be
/// installed on such a leg: it would sit under the root's key here, and the
/// next write on this node would carry it back over the root's object.
#[tokio::test]
async fn test_cluster_leg_that_adopted_its_roots_id_takes_no_carried_object_e2e() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();

    let db = NamedTempFile::new()?;
    let db_url = format!("sqlite:{}", db.path().to_string_lossy());
    let gateway = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));
    let port = portpicker::pick_unused_port().unwrap_or(16360);
    let server = start_plain_server(&db_url, port, port, gateway.clone(), 0).await?;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let proxy: SocketAddr = format!("127.0.0.1:{}", port).parse()?;
    let ua_port = |seed: u16| portpicker::pick_unused_port().unwrap_or(seed);
    let caller = Arc::new(create_ua("caller_ad", proxy, ua_port(27330)).await?);
    let callee = create_ua("callee_ad", proxy, ua_port(27332)).await?;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();

    // A child-leg INVITE the way a node that does not split sends it: the
    // leg intent and the logical root, the carried object, and no reentry
    // root header. The caller counts as a cluster peer on the loopback
    // address, as the harness's nodes do for each other.
    const ROOT: &str = "0199aaaabbbb4ccc8dddeeeeffff0116";
    let up = {
        let caller = caller.clone();
        let sdp = sdp.clone();
        rustpbx::utils::spawn(async move {
            caller
                .make_call_with_headers(
                    "callee_ad",
                    Some(sdp),
                    vec![
                        (
                            "User-to-User".to_string(),
                            format!(
                                "self-dial;encoding=ascii;purpose=call-center;leg=consult;session-id={ROOT}"
                            ),
                        ),
                        ("Session-ID".to_string(), ROOT.to_string()),
                        (
                            "X-RustPBX-Dispatch-UserData".to_string(),
                            r#"{"test_owner":"consult"}"#.to_string(),
                        ),
                    ],
                )
                .await
        })
    };
    answer_next_call(&callee, &sdp).await?;
    let call = tokio::time::timeout(Duration::from_secs(5), up)
        .await
        .map_err(|_| anyhow!("the call timed out"))?
        .map_err(|e| anyhow!("the call join: {e:#}"))?
        .map_err(|e| anyhow!("the call: {e:#}"))?;
    let leg = server
        .get_inner()
        .active_call_registry
        .get_handle_by_dialog(&call.call_id)
        .expect("the call's session")
        .session_id()
        .to_string();
    assert_eq!(
        leg, ROOT,
        "this harness must reproduce the adoption: the leg takes the logical root's id"
    );
    assert!(
        object_of(&gateway, ROOT).as_object().is_none_or(|object| object.is_empty()),
        "nothing may be installed under the root's key on a leg that shares it: {:?}",
        object_of(&gateway, ROOT)
    );
    caller.hangup(&call).await?;
    Ok(())
}

/// Case 096 review P1-2, the mixed-version shape: a leg that adopted its
/// logical root's id on this node (an old dispatching node's wire) must not,
/// at its own teardown, clear the root's replica here nor broadcast
/// `(root, None)` to the peers — the root's home node owns that lifecycle.
/// After the leg's hangup the root stays readable and writable.
#[tokio::test]
async fn test_cluster_leg_that_adopted_its_roots_id_broadcasts_no_root_removal_e2e() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();

    let db = NamedTempFile::new()?;
    let db_url = format!("sqlite:{}", db.path().to_string_lossy());
    let gateway = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));
    let port = portpicker::pick_unused_port().unwrap_or(16361);
    let server = start_plain_server(&db_url, port, port, gateway.clone(), 0).await?;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let proxy: SocketAddr = format!("127.0.0.1:{}", port).parse()?;
    let ua_port = |seed: u16| portpicker::pick_unused_port().unwrap_or(seed);
    let caller = Arc::new(create_ua("caller_ad2", proxy, ua_port(27334)).await?);
    let callee = create_ua("callee_ad2", proxy, ua_port(27336)).await?;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n".to_string();

    // A child-leg INVITE the way a node that does not split sends it: the
    // leg intent and the logical root, no carried object, no reentry root
    // header. The caller counts as a cluster peer on the loopback address.
    const ROOT: &str = "0199aaaabbbb4ccc8dddeeeeffff0217";
    // The receiver already holds a replica of the root's object, the way a
    // previous dispatch left it.
    gateway.write().apply_remote_user_data(
        &ROOT.to_string(),
        Some(serde_json::json!({"kz_GVPID": "s_main"})),
    );

    // Record the outgoing sync wire: the forbidden request is
    // `(root, None)` landing on the main call's home node.
    let sync_log = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let log_hook = sync_log.clone();
    gateway.write().set_user_data_sync(Some(Arc::new(
        move |id: &String, data: Option<serde_json::Value>| {
            log_hook.lock().push((id.clone(), data));
        },
    )));

    let up = {
        let caller = caller.clone();
        let sdp = sdp.clone();
        rustpbx::utils::spawn(async move {
            caller
                .make_call_with_headers(
                    "callee_ad2",
                    Some(sdp),
                    vec![
                        (
                            "User-to-User".to_string(),
                            format!(
                                "self-dial;encoding=ascii;purpose=call-center;leg=consult;session-id={ROOT}"
                            ),
                        ),
                        ("Session-ID".to_string(), ROOT.to_string()),
                    ],
                )
                .await
        })
    };
    answer_next_call(&callee, &sdp).await?;
    let call = tokio::time::timeout(Duration::from_secs(5), up)
        .await
        .map_err(|_| anyhow!("the call timed out"))?
        .map_err(|e| anyhow!("the call join: {e:#}"))?
        .map_err(|e| anyhow!("the call: {e:#}"))?;
    let leg = server
        .get_inner()
        .active_call_registry
        .get_handle_by_dialog(&call.call_id)
        .expect("the call's session")
        .session_id()
        .to_string();
    assert_eq!(leg, ROOT, "the harness must reproduce the adoption");
    assert_eq!(
        object_of(&gateway, ROOT),
        serde_json::json!({"kz_GVPID": "s_main"}),
        "the pre-seeded replica must be untouched while the leg lives"
    );

    caller.hangup(&call).await?;
    // Wait until the leg's teardown ran, then let the guard's async drop land.
    for _ in 0..40 {
        if server
            .get_inner()
            .active_call_registry
            .get_handle_by_dialog(&call.call_id)
            .is_none()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(400)).await;

    let removals = sync_log
        .lock()
        .iter()
        .filter(|(id, data)| id == ROOT && data.is_none())
        .count();
    assert_eq!(
        removals, 0,
        "an adopted leg's teardown must not broadcast (root, None): {:?}",
        sync_log.lock()
    );
    assert_eq!(
        object_of(&gateway, ROOT),
        serde_json::json!({"kz_GVPID": "s_main"}),
        "the root's data must survive the adopted leg's teardown here"
    );
    // The root stays writable — its home-node lifecycle is intact.
    gateway.write().apply_remote_user_data(
        &ROOT.to_string(),
        Some(serde_json::json!({"kz_GVPID": "s_main", "phase": "after-consult"})),
    );
    assert_eq!(
        object_of(&gateway, ROOT)["phase"],
        "after-consult",
        "the root's data must remain writable after the consult leg ended"
    );
    Ok(())
}

/// The carry covers queue dispatches and consult legs added to a call — not
/// a call set up directly to an agent on another node (docs/rwi.md; review
/// 2026-12-14 §5a is open on purpose). That leg is the call's own first leg,
/// built by another INVITE builder: it gets no object of its own and follows
/// the nearest-object order with whatever replicas the agent node holds —
/// the older one now, the newer one once it lands. Should that builder learn
/// the carry, the answered callback reports the dialing session's object and
/// this test says the doc sentence is no longer true.
#[tokio::test]
async fn test_cluster_direct_call_leg_follows_the_replicated_object_e2e() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();

    let temp_db = NamedTempFile::new()?;
    let db_url = format!("sqlite:{}", temp_db.path().to_string_lossy());
    let generated_dir = tempfile::tempdir()?;
    let ivr_file = NamedTempFile::with_suffix(".toml")?;
    std::fs::write(
        ivr_file.path(),
        "[ivr]\nname = \"g-direct-user-data\"\n\n[ivr.root]\ntimeout_ms = 10000\n\n\
         [[ivr.root.entries]]\nkey = \"1\"\naction = { type = \"transfer\", target = \"queue:g-support\" }\n",
    )?;
    let gateway_a = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));
    let gateway_b = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));
    let port_a = portpicker::pick_unused_port().unwrap_or(16340);
    let port_b = portpicker::pick_unused_port().unwrap_or(16341);
    // Callers on 127.0.0.1 arrive through the "g-sbc" trunk, whose
    // correlation header names the call.
    let (records, mut cdrs) = tokio::sync::mpsc::channel(16);
    rustpbx::utils::spawn(async move {
        while cdrs.recv().await.is_some() {}
    });
    let g_socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let g_endpoint = g_socket.local_addr()?;
    let server_a = start_server(
        &db_url,
        port_a,
        port_b,
        gateway_a.clone(),
        ivr_file.path(),
        g_endpoint,
        "unused_dc",
        "nobody_dc",
        generated_dir.path(),
        records.clone(),
        0,
    )
    .await?;
    let server_b = start_server(
        &db_url,
        port_b,
        port_a,
        gateway_b.clone(),
        ivr_file.path(),
        g_endpoint,
        "unused_dc",
        "nobody_dc",
        generated_dir.path(),
        records,
        0,
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let proxy_a: SocketAddr = format!("127.0.0.1:{}", port_a).parse()?;
    let proxy_b: SocketAddr = format!("127.0.0.1:{}", port_b).parse()?;
    let ua_port = |seed: u16| portpicker::pick_unused_port().unwrap_or(seed);
    let caller = Arc::new(create_ua("caller_dc", proxy_a, ua_port(27320)).await?);
    let agent = create_ua("agent_dc", proxy_b, ua_port(27322)).await?;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let events_b = collect_tap(&gateway_b).await;
    let registry_a = server_a.get_inner().active_call_registry.clone();
    let registry_b = server_b.get_inner().active_call_registry.clone();

    // The trunk correlation header names the call, so the application's
    // object can exist before the dial: the dialing session takes that id.
    // The agent node holds only the replica of an EARLIER write.
    const CALL: &str = "b859f71f1a805afb";
    let current = serde_json::json!({"kz_GVPID": "direct_1700000634"});
    let older = serde_json::json!({"kz_GVPID": "direct_1700000000"});
    gateway_a
        .write()
        .apply_remote_user_data(&CALL.to_string(), Some(current));
    gateway_b
        .write()
        .apply_remote_user_data(&CALL.to_string(), Some(older.clone()));

    let up = {
        let caller = caller.clone();
        let sdp = sdp.clone();
        rustpbx::utils::spawn(async move {
            caller
                .make_call_with_headers(
                    "agent_dc",
                    Some(sdp),
                    vec![(CORRELATION_HEADER.to_string(), CALL.to_string())],
                )
                .await
        })
    };
    let agent_dialog = answer_next_call(&agent, &sdp).await?;
    let call = tokio::time::timeout(Duration::from_secs(5), up)
        .await
        .map_err(|_| anyhow!("the direct call timed out"))?
        .map_err(|e| anyhow!("the direct call join: {e:#}"))?
        .map_err(|e| anyhow!("the direct call: {e:#}"))?;
    assert_eq!(
        registry_a
            .get_handle_by_dialog(&call.call_id)
            .expect("dialing session handle")
            .session_id(),
        CALL,
        "the dialing session takes the id the caller named"
    );
    let leg = registry_b
        .get_handle_by_dialog(&agent_dialog.call_id)
        .expect("the registration node owns the agent leg")
        .session_id()
        .to_string();
    let is_agent_leg = |event: &RwiEvent| event.call_id.as_deref() == Some(leg.as_str());

    let answered = wait_for_event(&events_b, "agent call_answered", |event| {
        event.event_type == "call_answered" && is_agent_leg(event)
    })
    .await?;
    assert_eq!(
        answered.payload.get("user_data"),
        Some(&older),
        "no object of its own: the leg reports what the agent node replicated"
    );

    // A later write reaches the agent node, and the leg reports it: nothing
    // was pinned at the dial.
    let later = serde_json::json!({"kz_GVPID": "direct_1700000999"});
    gateway_b
        .write()
        .apply_remote_user_data(&CALL.to_string(), Some(later.clone()));
    caller.hangup(&call).await?;
    let hangup = wait_for_event(&events_b, "agent call_hangup", |event| {
        event.event_type == "call_hangup" && is_agent_leg(event)
    })
    .await?;
    assert_eq!(
        hangup.payload.get("user_data"),
        Some(&later),
        "the leg follows the replicated object; it was not pinned at the dial"
    );
    Ok(())
}
