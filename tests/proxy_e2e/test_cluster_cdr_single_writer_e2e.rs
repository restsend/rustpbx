use crate::common::test_ua::{TestUa, TestUaConfig, TestUaEvent};
use anyhow::Result;
use rustpbx::callrecord::{CallRecordHook, CallRecordManagerBuilder, CallRecordSender};
use rustpbx::config::ProxyConfig;
use rustpbx::proxy::acl::AclModule;
use rustpbx::proxy::call::CallModule;
use rustpbx::proxy::registrar::RegistrarModule;
use rustpbx::proxy::routing::TrunkConfig;
use rustpbx::proxy::server::{SipServer, SipServerBuilder};
use rustpbx::proxy::user::MemoryUserBackend;
use rustpbx::proxy::{ProxyModule, locator_db::DbLocator};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use sea_orm_migration::MigratorTrait;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

/// The 2026-11-26 production race, end to end over real SIP.
///
/// A call crosses two cluster nodes: the caller's session on node A mints the
/// call id, node B runs a cluster child that adopts it. The caller hangs up,
/// and that one BYE tears both sessions down within milliseconds — both
/// nodes then report a record for the same call id into the shared database.
///
/// Exactly one row must result, holding the minting node's snapshot, and the
/// leg node's own facts must still land in it — even when the leg node
/// reaches its save first, as it did in production, where the two upserts
/// deadlocked and the minting node's CDR was lost.
/// The logical call's root id, in the shape production mints (16 hex): both
/// nodes normalise it to the same string, so their records share one key.
const ROOT: &str = "a859f71f1a805afa";

/// The address the two nodes talk to each other on. A node recognises a
/// cluster peer by source IP alone, and the caller must not look like one:
/// in production the caller arrives from a trunk while peers are other
/// nodes. With everything on 127.0.0.1 the caller would be mistaken for a
/// peer, its session for a child leg, and no node would own the row.
const NODE_IP: &str = "127.0.0.2";

/// The caller's trunk correlation header: the root id rides the first INVITE
/// from the upstream system, and the node that handles the caller adopts it
/// as the call's id.
const CORRELATION_HEADER: &str = "X-RustPBX-SessionID";

async fn start_node(
    locator_db: &str,
    port: u16,
    peer_port: u16,
    cdr_sender: CallRecordSender,
) -> Result<Arc<SipServer>> {
    let mut config = ProxyConfig {
        addr: NODE_IP.to_string(),
        udp_port: Some(port),
        modules: Some(vec![
            "acl".to_string(),
            "registrar".to_string(),
            "call".to_string(),
        ]),
        ensure_user: Some(false),
        ..Default::default()
    };
    // The caller's trunk: its source matches `inbound_hosts`, and it declares
    // the correlation header carrying the root id (the trunk-level override).
    config.trunks.insert(
        "upstream".to_string(),
        TrunkConfig {
            dest: "127.0.0.1:1".to_string(),
            inbound_hosts: vec!["127.0.0.1".to_string()],
            session_id_header: Some(CORRELATION_HEADER.to_string()),
            ..Default::default()
        },
    );
    let config = Arc::new(config);

    let peer_addr: SocketAddr = format!("{}:{}", NODE_IP, peer_port).parse().unwrap();
    let locator = DbLocator::new(locator_db.to_string()).await?;
    let cancel = CancellationToken::new();

    let server = Arc::new(
        SipServerBuilder::new(config)
            .with_cluster_peers(vec![peer_addr])
            .with_user_backend(Box::new(MemoryUserBackend::new(None)))
            .with_locator(Box::new(locator))
            .with_cancel_token(cancel)
            .with_callrecord_sender(Some(cdr_sender))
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

/// What a node does with the record its session reported. `slow_enrich`
/// delays the node's save; `backfill` is what a leg node's completed hooks do
/// right after the save — upload an artifact and UPDATE the call's row in
/// place, here with the production helper.
struct NodeProbe {
    slow_enrich: Option<Duration>,
    backfill: Option<DatabaseConnection>,
    completed: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl CallRecordHook for NodeProbe {
    async fn on_record_enrich(
        &self,
        _records: &mut [rustpbx::callrecord::CallRecord],
    ) -> anyhow::Result<()> {
        if let Some(delay) = self.slow_enrich {
            tokio::time::sleep(delay).await;
        }
        Ok(())
    }

    async fn on_record_completed(
        &self,
        records: &mut [rustpbx::callrecord::CallRecord],
    ) -> anyhow::Result<()> {
        for record in records {
            if let Some(db) = &self.backfill {
                rustpbx::models::call_record::update_sipflow_fragment(
                    db,
                    &record.call_id,
                    "leg-node-b",
                    "https://example.invalid/node-b.jsonl",
                )
                .await?;
            }
            // Marked once the node is completely done with the record.
            self.completed.lock().unwrap().push(record.call_id.clone());
        }
        Ok(())
    }
}

/// One run of the scenario: `minting_slow` and `leg_slow` delay the
/// respective node's save, which decides which of them gets there first.
async fn bye_across_two_nodes(minting_slow: Duration, leg_slow: Duration) -> Result<()> {
    let locator_db = NamedTempFile::new()?;
    let locator_url = format!("sqlite:{}", locator_db.path().to_string_lossy());
    let cdr_db_file = NamedTempFile::new()?;
    let cdr_db =
        rustpbx::models::connect_db(&format!("sqlite://{}", cdr_db_file.path().display()), None)
            .await?;
    rustpbx::models::migration::Migrator::up(&cdr_db, None).await?;

    let port_a = portpicker::pick_unused_port().unwrap_or(17070);
    let port_b = portpicker::pick_unused_port().unwrap_or(17071);

    let minting_done = Arc::new(Mutex::new(Vec::new()));
    let leg_done = Arc::new(Mutex::new(Vec::new()));
    let minting_manager = CallRecordManagerBuilder::new()
        .with_main_db(cdr_db.clone())
        .with_batch_size(1)
        .with_hook(Box::new(NodeProbe {
            slow_enrich: Some(minting_slow),
            backfill: None,
            completed: minting_done.clone(),
        }))
        .build()
        .await?;
    let leg_manager = CallRecordManagerBuilder::new()
        .with_main_db(cdr_db.clone())
        .with_batch_size(1)
        .with_hook(Box::new(NodeProbe {
            slow_enrich: Some(leg_slow),
            backfill: Some(cdr_db.clone()),
            completed: leg_done.clone(),
        }))
        .build()
        .await?;
    let minting_sender = minting_manager.sender.clone();
    let leg_sender = leg_manager.sender.clone();
    let minting_task = tokio::spawn({
        let mut manager = minting_manager;
        async move { manager.serve().await }
    });
    let leg_task = tokio::spawn({
        let mut manager = leg_manager;
        async move { manager.serve().await }
    });

    let server_a = start_node(&locator_url, port_a, port_b, minting_sender).await?;
    let server_b = start_node(&locator_url, port_b, port_a, leg_sender).await?;

    tokio::time::sleep(Duration::from_millis(250)).await;

    let proxy_a: SocketAddr = format!("{}:{}", NODE_IP, port_a).parse()?;
    let proxy_b: SocketAddr = format!("{}:{}", NODE_IP, port_b).parse()?;
    let ap_port = portpicker::pick_unused_port().unwrap_or(27070);
    let lp_port = portpicker::pick_unused_port().unwrap_or(27071);

    // The caller registers on node A (which mints the call id); the callee
    // registers on node B (which runs the cluster child that adopts it).
    let ap = Arc::new(create_ua("ap", proxy_a, ap_port).await?);
    let lp = create_ua("lp", proxy_b, lp_port).await?;

    tokio::time::sleep(Duration::from_millis(250)).await;

    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n";

    let caller = tokio::spawn({
        let ap = ap.clone();
        let sdp = sdp.to_string();
        async move {
            // The root id arrives from the caller's trunk on the correlation
            // header, and the CC UUI leg intent plus the root Session-ID ride
            // along: node A adopts the root as the call's id, and node B's
            // cluster child adopts the same id instead of minting its own.
            ap.make_call_with_headers(
                "lp",
                Some(sdp),
                vec![
                    (CORRELATION_HEADER.to_string(), ROOT.to_string()),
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
        }
    });

    let mut lp_dialog_id = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    while lp_dialog_id.is_none() && std::time::Instant::now() < deadline {
        let events = lp.process_dialog_events().await?;
        for event in events {
            if let TestUaEvent::IncomingCall(id, _) = event {
                lp.answer_call(&id, Some(sdp.to_string())).await?;
                lp_dialog_id = Some(id);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let lp_dialog_id = lp_dialog_id.expect("the call must ring lp on node B");
    let ap_dialog_id = tokio::time::timeout(Duration::from_secs(5), caller)
        .await
        .expect("the caller task must finish")??;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The caller hangs up: one BYE, both nodes tear down.
    ap.hangup(&ap_dialog_id).await?;

    tokio::time::timeout(Duration::from_secs(5), async {
        while minting_done.lock().unwrap().is_empty() || leg_done.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both nodes should finish their record");
    minting_task.abort();
    leg_task.abort();

    // The precondition of the race: both nodes reported the same call id.
    let minting_reported = minting_done.lock().unwrap().clone();
    let leg_reported = leg_done.lock().unwrap().clone();
    assert_eq!(
        minting_reported.len(),
        1,
        "the minting node reports one record"
    );
    assert_eq!(leg_reported.len(), 1, "the leg node reports one record");
    let call_id = minting_reported[0].clone();
    assert_eq!(
        leg_reported[0], call_id,
        "the leg node reports a record for the minting node's call id"
    );

    let rows = rustpbx::models::call_record::Entity::find()
        .filter(rustpbx::models::call_record::Column::CallId.eq(call_id.clone()))
        .all(&cdr_db)
        .await?;
    assert_eq!(rows.len(), 1, "one row per logical call: {rows:#?}");
    let row = &rows[0];

    // Which node's snapshot is it? The minting node's session owns the leg to
    // the caller, so its record knows the caller's SIP Call-ID; only node B's
    // child knows the callee's.
    let leg_roles = row
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("sip_leg_roles"))
        .and_then(|roles| roles.as_str())
        .map(|roles| serde_json::from_str::<HashMap<String, String>>(roles))
        .transpose()?
        .expect("the CDR lists its SIP legs");
    assert_eq!(
        leg_roles.get(ap_dialog_id.call_id.as_str()),
        Some(&"caller".to_string()),
        "the row is the minting node's snapshot, not overwritten by the leg's view"
    );
    assert!(
        !leg_roles.contains_key(lp_dialog_id.call_id.as_str()),
        "the leg node's view must not have replaced the minting node's"
    );

    assert_eq!(
        row.metadata.as_ref().and_then(|metadata| metadata
            .get("sipflow_fragments")
            .and_then(|fragments| fragments.get("leg-node-b"))
            .and_then(|url| url.as_str())),
        Some("https://example.invalid/node-b.jsonl"),
        "the leg node's own facts land in the minting node's row"
    );

    ap.stop();
    lp.stop();
    server_a.stop();
    server_b.stop();
    Ok(())
}

// Both nodes bind 127.0.0.2 so the UAs (127.0.0.1) never look like cluster
// peers; that loopback alias exists on Linux only (macOS has no 127.0.0.2
// by default) - run on Linux (the 3.9 cluster env / CI).
#[tokio::test]
#[ignore = "binds the Linux-only loopback alias 127.0.0.2"]
async fn test_bye_across_two_nodes_leaves_one_cdr_row_from_the_minting_node_e2e() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();

    // As in production: the leg node reaches its save first, and the minting
    // node's row only lands 60ms later.
    bye_across_two_nodes(Duration::from_millis(60), Duration::ZERO).await?;
    // The minting node first: the leg node's record, arriving last, must not
    // overwrite its row.
    bye_across_two_nodes(Duration::ZERO, Duration::from_millis(60)).await?;
    Ok(())
}
