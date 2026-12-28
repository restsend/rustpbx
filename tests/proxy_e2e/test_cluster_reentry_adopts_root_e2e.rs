use crate::common::test_ua::{TestUa, TestUaConfig, TestUaEvent};
use anyhow::Result;
use rustpbx::call::domain::CallCommand;
use rustpbx::config::{ClusterConfig, ClusterPeer, MediaProxyMode, ProxyConfig, RecordingPolicy};
use rustpbx::proxy::acl::AclModule;
use rustpbx::proxy::call::CallModule;
use rustpbx::proxy::locator_db::DbLocator;
use rustpbx::proxy::proxy_call::sip_session::SipSessionHandle;
use rustpbx::proxy::registrar::RegistrarModule;
use rustpbx::proxy::routing::{
    MatchConditions, RouteAction, RouteQueueConfig, RouteQueueStrategyConfig,
    RouteQueueTargetConfig, RouteRule, TrunkConfig,
};
use rustpbx::proxy::server::SipServerBuilder;
use rustpbx::proxy::user::MemoryUserBackend;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;
use tracing::info;

// Two in-process SIP nodes sharing one locator + session-owner DB: a trunk
// root re-entering while still live (same node and cross node) keeps the
// logical root while every leg keeps its own control id, recorder and
// registry ownership; the root owner stays controllable throughout.
// (0.5.1 bb8cf274 `test_cluster_reentry_adopts_root_e2e`, ported; the
// peer re-entry root rides the CC UUI `reentry-root=` segment, never the
// 0.5.1 X-RustPBX-Reentry-Root header.)

// The locator and session-owner registry share SQLite across the two SIP nodes.
const ROOT: &str = "a859f71f1a805afa";
const CORRELATION_HEADER: &str = "X-RustPBX-SessionID";
const INBOUND_ROUTE: &str = "g-inbound";
const IVR_ROUTE: &str = "g-inbound-ivr";
const IVR_NUMBER: &str = "8000";
const QUEUE: &str = "g-support";

async fn start_server(
    db_url: &str,
    port: u16,
    peer_port: u16,
    g_endpoint: SocketAddr,
    ivr_file: &std::path::Path,
    inbound_refer_in_session: bool,
    records: rustpbx::callrecord::CallRecordSender,
    recording_dir: &std::path::Path,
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
        inbound_refer_in_session,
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
        recording: Some(RecordingPolicy {
            enabled: Some(true),
            auto_start: Some(true),
            path: Some(recording_dir.to_string_lossy().into_owned()),
            ..Default::default()
        }),
        ..Default::default()
    };
    // The G-side SBC trunk: inbound (direction unset), source 127.0.0.1
    // matches `inbound_hosts`, and it declares its own correlation header —
    // the trunk-level override that wins over the global default.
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
                    uri: "sip:delta_b@127.0.0.1".to_string(),
                    label: None,
                }],
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let peer_addr: SocketAddr = format!("127.0.0.1:{}", peer_port).parse().unwrap();
    let locator = DbLocator::new(db_url.to_string()).await?;
    let db = rustpbx::models::create_db(db_url, None).await?;
    let peers = [port, peer_port]
        .into_iter()
        .map(|sip_port| ClusterPeer {
            addr: "127.0.0.1".to_string(),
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
            .with_user_backend(Box::new(MemoryUserBackend::new(None)))
            .with_locator(Box::new(locator))
            .with_cancel_token(cancel)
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

/// Caller places an INVITE carrying the root correlation header; the callee
/// UA answers the first IncomingCall. Returns once the caller dialog is up.
async fn place_call(
    caller: &Arc<TestUa>,
    callee: &TestUa,
    callee_user: &str,
    sdp: &str,
    headers: Vec<(String, String)>,
) -> Result<rsipstack::dialog::DialogId> {
    let caller_handle = {
        let caller = caller.clone();
        let callee_user = callee_user.to_string();
        let sdp = sdp.to_string();
        rustpbx::utils::spawn(async move {
            caller
                .make_call_with_headers(&callee_user, Some(sdp), headers)
                .await
        })
    };
    answer_next_call(callee, sdp).await?;
    Ok(tokio::time::timeout(Duration::from_secs(5), caller_handle)
        .await
        .map_err(|_| anyhow::anyhow!("caller timed out waiting for the dialog"))?
        .map_err(|e| anyhow::anyhow!("spawn join failed: {e:#}"))?
        .map_err(|e| anyhow::anyhow!("call failed: {e:#}"))?)
}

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
    .map_err(|_| anyhow::anyhow!("callee did not receive an INVITE within 5s"))?
}

async fn transfer_to_g(
    caller: &TestUa,
    dialog: &rsipstack::dialog::DialogId,
    g_socket: &tokio::net::UdpSocket,
    number: &str,
) -> Result<String> {
    let target = format!("sip:{number}@{}", g_socket.local_addr()?);
    assert_eq!(caller.send_refer(dialog, &target).await?, 202);
    let prefix = format!("INVITE {target} ");
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut buffer = [0u8; 8192];
        loop {
            let (size, _) = g_socket.recv_from(&mut buffer).await?;
            let invite = std::str::from_utf8(&buffer[..size])?;
            if invite.starts_with(&prefix) {
                return invite
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case(CORRELATION_HEADER))
                    .map(|(_, value)| value.trim().to_string())
                    .ok_or_else(|| anyhow::anyhow!("G INVITE must carry the correlation header"));
            }
        }
    })
    .await?
}

async fn wait_for_owner_removal(
    registry: &rustpbx::call::runtime::SessionRegistryRef,
    id: &str,
) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if registry.lookup_owner_checked(id).await?.is_none() {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn test_cluster_reentry_adopts_root_same_node_and_cross_node_e2e() -> Result<()> {
    assert_trunk_round_trip(false).await
}

#[tokio::test]
async fn test_cluster_reentry_adopts_root_for_in_session_refer_e2e() -> Result<()> {
    assert_trunk_round_trip(true).await
}

async fn active_recording_path(handle: &SipSessionHandle) -> Result<Option<String>> {
    let (reply, response) = tokio::sync::oneshot::channel();
    handle
        .send_command_async(CallCommand::QueryRecorderStatus { reply })
        .await?;
    let status = tokio::time::timeout(Duration::from_secs(5), response).await???;
    assert_eq!(status.active, status.file_path.is_some());
    Ok(status.file_path)
}

async fn assert_trunk_round_trip(inbound_refer_in_session: bool) -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();

    let temp_db = NamedTempFile::new()?;
    let db_url = format!("sqlite:{}", temp_db.path().to_string_lossy());

    let port_a = portpicker::pick_unused_port().unwrap_or(16110);
    let port_b = portpicker::pick_unused_port().unwrap_or(16111);
    let g_socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let g_endpoint = g_socket.local_addr()?;

    let (records, mut cdrs) = tokio::sync::mpsc::channel(16);
    let recording_dir = tempfile::tempdir()?;
    let ivr_file = NamedTempFile::with_suffix(".toml")?;
    std::fs::write(
        ivr_file.path(),
        format!(
            r#"
[ivr]
name = "g-reentry"

[ivr.root]
timeout_ms = 10000

[[ivr.root.entries]]
key = "1"
action = {{ type = "transfer", target = "queue:{QUEUE}" }}
"#
        ),
    )?;
    let server_a = start_server(
        &db_url,
        port_a,
        port_b,
        g_endpoint,
        ivr_file.path(),
        inbound_refer_in_session,
        records.clone(),
        recording_dir.path(),
    )
    .await?;
    let server_b = start_server(
        &db_url,
        port_b,
        port_a,
        g_endpoint,
        ivr_file.path(),
        inbound_refer_in_session,
        records,
        recording_dir.path(),
    )
    .await?;

    tokio::time::sleep(Duration::from_millis(250)).await;

    let proxy_a: SocketAddr = format!("127.0.0.1:{}", port_a).parse()?;
    let proxy_b: SocketAddr = format!("127.0.0.1:{}", port_b).parse()?;

    let ua_port = |seed: u16| portpicker::pick_unused_port().unwrap_or(seed);

    // Unique usernames per UA — the locator DB is shared, duplicates fork
    // the dispatch. Each caller UA carries at most ONE live dialog.
    let alice1 = Arc::new(create_ua("alice1", proxy_a, ua_port(26110)).await?);
    let alice2 = Arc::new(create_ua("alice2", proxy_a, ua_port(26112)).await?);
    let bob_a = create_ua("bob_a", proxy_a, ua_port(26114)).await?;
    let charlie_a = create_ua("charlie_a", proxy_a, ua_port(26116)).await?;
    let alice3 = Arc::new(create_ua("alice3", proxy_b, ua_port(26118)).await?);
    let bob_b = create_ua("bob_b", proxy_b, ua_port(26120)).await?;
    let delta_b = create_ua("delta_b", proxy_b, ua_port(26122)).await?;

    tokio::time::sleep(Duration::from_millis(250)).await;

    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_string();
    let reentry_headers = vec![(CORRELATION_HEADER.to_string(), ROOT.to_string())];

    let registry_a = server_a.get_inner().active_call_registry.clone();
    let registry_b = server_b.get_inner().active_call_registry.clone();

    let owners = &server_a.get_inner().session_registry;
    let first = place_call(&alice1, &bob_a, "bob_a", &sdp, reentry_headers.clone()).await?;
    let root_owner = owners
        .lookup_owner_checked(ROOT)
        .await?
        .expect("first call owner");
    assert_ne!(first.call_id, ROOT);
    assert_eq!(
        server_b
            .get_inner()
            .session_registry
            .lookup_owner_checked(&first.call_id)
            .await?
            .as_deref(),
        Some(root_owner.as_str()),
        "a peer must locate the first trunk dialog by its original SIP Call-ID"
    );

    let second = place_call(
        &alice2,
        &charlie_a,
        "charlie_a",
        &sdp,
        reentry_headers.clone(),
    )
    .await?;
    let second_handle = registry_a
        .get_handle_by_dialog(&second.call_id)
        .expect("second call handle");
    let second_id = second_handle.session_id().to_string();
    assert_ne!(second_id, ROOT, "local overlap needs a distinct control ID");
    assert_eq!(
        owners.lookup_owner_checked(&second_id).await?.as_deref(),
        Some(root_owner.as_str())
    );

    // The returning call transfers back to G while the first bridge is still
    // up. G uses the actual header from that outbound INVITE to return on
    // both the original node and a different node.
    assert!(server_a.get_inner().rwi_gateway.is_none());
    let g_session_id = transfer_to_g(&alice2, &second, &g_socket, "9001").await?;
    assert_eq!(
        g_session_id, ROOT,
        "PBX must send the original session ID back to G"
    );
    let g_return_headers = vec![(CORRELATION_HEADER.to_string(), g_session_id)];
    let third = place_call(&alice3, &bob_b, "bob_b", &sdp, g_return_headers.clone()).await?;
    let third_id = registry_b
        .get_handle_by_dialog(&third.call_id)
        .expect("third call handle")
        .session_id()
        .to_string();
    assert_ne!(third_id, ROOT, "remote overlap needs a distinct control ID");
    assert_ne!(third_id, second_id);
    let third_owner = owners
        .lookup_owner_checked(&third_id)
        .await?
        .expect("third call owner");
    assert_ne!(third_owner, root_owner);
    assert_eq!(
        owners.lookup_owner_checked(ROOT).await?.as_deref(),
        Some(root_owner.as_str())
    );

    let root_handle = registry_a.get_handle(ROOT).expect("root call handle");
    assert_eq!(root_handle.session_id(), ROOT);
    let root_recording = active_recording_path(&root_handle)
        .await?
        .expect("root recorder is active");
    let second_recording = active_recording_path(&second_handle)
        .await?
        .expect("re-entry recorder is active");
    assert_ne!(root_recording, second_recording);
    second_handle
        .send_command_async(CallCommand::StopRecording)
        .await?;
    assert_eq!(active_recording_path(&second_handle).await?, None);
    assert_eq!(
        active_recording_path(&root_handle).await?.as_deref(),
        Some(root_recording.as_str())
    );

    alice2.hangup(&second).await?;
    wait_for_owner_removal(owners, &second_id).await?;
    assert!(registry_a.get_handle_by_dialog(&first.call_id).is_some());
    let root_handle = registry_a
        .get_handle(ROOT)
        .expect("root call must remain controllable after the re-entry hangs up");
    assert_eq!(
        active_recording_path(&root_handle).await?.as_deref(),
        Some(root_recording.as_str())
    );
    assert_eq!(
        owners.lookup_owner_checked(ROOT).await?.as_deref(),
        Some(root_owner.as_str())
    );

    let fourth = alice2
        .make_call_with_headers(IVR_NUMBER, Some(sdp.clone()), g_return_headers)
        .await?;
    let fourth_id = registry_a
        .get_handle_by_dialog(&fourth.call_id)
        .expect("G round trip back to the original node must have a handle")
        .session_id()
        .to_string();
    assert_ne!(fourth_id, ROOT);
    assert_eq!(
        owners.lookup_owner_checked(&fourth_id).await?.as_deref(),
        Some(root_owner.as_str())
    );
    alice2.send_dtmf_info(&fourth, "1").await?;
    let agent_dialog = answer_next_call(&delta_b, &sdp).await?;
    assert_eq!(
        delta_b
            .incoming_invite_header(&agent_dialog, "Session-ID")
            .await
            .as_deref()
            .and_then(|value| value.split(';').next()),
        Some(ROOT),
        "the agent INVITE after IVR and cross-node queue dispatch must carry the root"
    );
    let agent_id = registry_b
        .get_handle_by_dialog(&agent_dialog.call_id)
        .expect("the registration node owns a separate agent dialog")
        .session_id()
        .to_string();
    assert_ne!(agent_id, fourth_id);
    // Whole-call recording belongs to the node that owns the call. The
    // dispatching node's session (IVR → queue) records it; the session the
    // agent's node adopted for the call makes no second file of it.
    let adopted = registry_b
        .get_handle_by_dialog(&agent_dialog.call_id)
        .expect("the registration node owns the adopted session");
    assert_eq!(
        active_recording_path(&adopted).await?,
        None,
        "an adopted cluster child leg is not recorded by its own node"
    );
    let dispatching = registry_a
        .get_handle_by_dialog(&fourth.call_id)
        .expect("the dispatching node owns the root session");
    assert!(
        active_recording_path(&dispatching).await?.is_some(),
        "the node that owns the call records it"
    );
    alice2.hangup(&fourth).await?;
    wait_for_owner_removal(owners, &fourth_id).await?;
    if agent_id == ROOT {
        // An adopted root-key leg does not own `cluster_sessions[ROOT]`: wait
        // for Node B's local leg handle to tear down, and verify `first` on
        // Node A still owns `ROOT` until `alice1` hangs up.
        tokio::time::timeout(Duration::from_secs(5), async {
            while registry_b.get_handle_by_dialog(&agent_dialog.call_id).is_some() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await?;
        assert_eq!(
            owners.lookup_owner_checked(ROOT).await?.as_deref(),
            Some(root_owner.as_str()),
            "tearing down an adopted agent leg must not erase the still-live root's owner row"
        );
    } else {
        wait_for_owner_removal(owners, &agent_id).await?;
    }

    alice1.hangup(&first).await?;
    wait_for_owner_removal(owners, ROOT).await?;
    assert!(registry_b.get_handle_by_dialog(&third.call_id).is_some());
    assert_eq!(
        owners.lookup_owner_checked(&third_id).await?.as_deref(),
        Some(third_owner.as_str())
    );
    alice3.hangup(&third).await?;
    wait_for_owner_removal(owners, &third_id).await?;

    let mut recorded = std::collections::BTreeSet::new();
    let mut root_recorded_cdrs = 0usize;
    let mut root_unrecorded_cdrs = 0usize;
    for _ in 0..5 {
        let cdr = tokio::time::timeout(Duration::from_secs(5), cdrs.recv())
            .await?
            .expect("completed CDR");
        assert_eq!(
            cdr.details
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("route_name"))
                .and_then(serde_json::Value::as_str),
            Some(if cdr.call_id == fourth_id {
                IVR_ROUTE
            } else {
                INBOUND_ROUTE
            })
        );
        assert_eq!(cdr.session_id.as_deref(), Some(ROOT));
        let own_recording = cdr
            .recorder
            .iter()
            .map(|media| std::path::Path::new(&media.path))
            .find(|path| {
                path.starts_with(recording_dir.path())
                    && path.extension().is_some_and(|ext| ext == "wav")
            });
        if cdr.call_id == agent_id && agent_id == ROOT {
            // Queue-dispatched agent legs adopt `ROOT` (`agent_id == ROOT`), so
            // two CDRs share `call_id == ROOT`: Node A's `first` (recorded) and
            // Node B's adopted child leg (unrecorded under `OwnerRecordsCall`).
            if let Some(recording_file) = own_recording {
                assert!(
                    recording_file.metadata()?.len() >= 44,
                    "expected finalized WAV"
                );
                root_recorded_cdrs += 1;
            } else {
                root_unrecorded_cdrs += 1;
            }
        } else if cdr.call_id == agent_id {
            // The session the agent's node adopted for the call makes no
            // recording of its own: the call's recording is the dispatching
            // node's (`fourth_id`).
            assert!(
                own_recording.is_none(),
                "an adopted cluster child leg leaves the recording to the node that owns the call"
            );
        } else {
            let recording_file = own_recording.expect("completed CDR must reference its own recording");
            assert!(
                recording_file.metadata()?.len() >= 44,
                "expected finalized WAV"
            );
        }
        recorded.insert(cdr.call_id);
    }
    if agent_id == ROOT {
        assert_eq!(
            (root_recorded_cdrs, root_unrecorded_cdrs),
            (1, 1),
            "expected one recorded root CDR (Node A) and one unrecorded adopted-leg CDR (Node B)"
        );
    }
    assert_eq!(
        recorded,
        [ROOT.to_string(), second_id, third_id, fourth_id, agent_id]
            .into_iter()
            .collect()
    );

    // R starts a call without a G correlation header, transfers it to G, and
    // ends its original dialog. The INVITE back from G reclaims the same root
    // on the other node, now that the original owner has gone.
    let initial = place_call(&alice1, &bob_a, "bob_a", &sdp, vec![]).await?;
    let r_root = registry_a
        .get_handle_by_dialog(&initial.call_id)
        .expect("R-originated call handle")
        .session_id()
        .to_string();
    let g_session_id = transfer_to_g(&alice1, &initial, &g_socket, "9002").await?;
    assert_eq!(g_session_id, r_root);
    alice1.hangup(&initial).await?;
    wait_for_owner_removal(owners, &r_root).await?;

    let returned = place_call(
        &alice3,
        &bob_b,
        "bob_b",
        &sdp,
        vec![(CORRELATION_HEADER.to_string(), g_session_id)],
    )
    .await?;
    assert_eq!(
        registry_b
            .get_handle_by_dialog(&returned.call_id)
            .expect("G return call handle")
            .session_id(),
        r_root
    );
    assert_eq!(
        transfer_to_g(&alice3, &returned, &g_socket, "9003").await?,
        r_root
    );
    alice3.hangup(&returned).await?;
    wait_for_owner_removal(owners, &r_root).await?;
    let mut episodes = Vec::new();
    for _ in 0..2 {
        let cdr = tokio::time::timeout(Duration::from_secs(5), cdrs.recv())
            .await?
            .expect("completed R→G→R CDR");
        assert_eq!(cdr.session_id.as_deref(), Some(r_root.as_str()));
        episodes.push(cdr);
    }
    episodes.sort_by_key(|cdr| cdr.start_time);
    for indexes in [[0, 1], [1, 0]] {
        use rustpbx::models::call_record::{Column, Entity};
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

        let db = rustpbx::models::create_db("sqlite::memory:", None).await?;
        let cancel = CancellationToken::new();
        let manager = rustpbx::callrecord::CallRecordManagerBuilder::new()
            .with_main_db(db.clone())
            .with_cancel_token(cancel.clone())
            .with_batch_size(1)
            .build()
            .await?;
        let persist = manager.sender.clone();
        let task = tokio::spawn(async move { manager.serve().await });
        for (offset, index) in indexes.into_iter().enumerate() {
            persist.send(episodes[index].clone()).await?;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let rows = Entity::find().filter(Column::SessionId.eq(&r_root)).all(&db).await?;
                    if rows.len() > offset {
                        return Ok::<_, sea_orm::DbErr>(());
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }).await.expect("both physical CDRs must survive either persistence order")?;
        }
        let rows = Entity::find().filter(Column::SessionId.eq(&r_root)).all(&db).await?;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|row| row.call_id == r_root), "primary CDR remains accessible by its root ID");
        assert!(rows.iter().all(|row| row.recording_url.is_some()));
        assert_ne!(rows[0].recording_url, rows[1].recording_url, "physical legs must have distinct recordings");
        cancel.cancel();
        drop(persist);
        task.await?;
    }
    info!("correlated calls retained independent owners and CDRs");
    Ok(())
}
