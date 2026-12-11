//! Child-dialog events must reflect the current endpoint and published hook context.
use super::*;
use crate::call::{DialDirection, Dialplan, Location};
use crate::proxy::proxy_call::session_hooks::{CallSessionContext, CallSessionHook};
use crate::proxy::tests::common::{create_test_request, create_test_server_with_rwi_gateway};
use crate::proxy::tests::test_sip_session_regressions::{
    build_session_with_cmd_rx_on, setup_recording_test_media,
};

/// Model an addon resolving identity at ringing, without coupling core tests to CC.
struct RingingIdentity;

#[tokio::test]
async fn scoped_transfer_review_keeps_selected_agent_identity() {
    use crate::call::app::agent_registry::{AgentRegistry, MemoryRegistry};
    let registry = Arc::new(MemoryRegistry::new());
    // A is a canonical agent ID; the same text is also B's dialable endpoint.
    registry
        .register(
            "agent-a".into(),
            "A".into(),
            "sip:agent-a@other.test".into(),
            vec![],
            1,
        )
        .await
        .unwrap();
    registry
        .register(
            "agent-b".into(),
            "B".into(),
            "sip:agent-a@rustpbx.com".into(),
            vec![],
            1,
        )
        .await
        .unwrap();
    let gateway = crate::rwi::gateway::RwiGateway::new();
    let mut events = gateway.subscribe_events();
    let (mut server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    Arc::get_mut(&mut server).unwrap().agent_registry = Some(registry);
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "alice",
        None,
        "rustpbx.com",
        None,
    );
    let dialplan = Dialplan::new("selected-agent".into(), request, DialDirection::Inbound)
        .with_caller("sip:alice@rustpbx.com".parse().unwrap());
    let (mut session, _, _commands) = build_session_with_cmd_rx_on(server, dialplan).await;
    session.extensions.set_agent_attribution("agent-a");
    let leg_id = LegId::from("selected-agent");
    let added = session
        .execute_command(
            CallCommand::LegAdd {
                source_leg: Some(LegId::from("caller")),
                target: "sip:agent-a@rustpbx.com".into(),
                leg_id: Some(leg_id.clone()),
                headers: vec![],
                purpose: Some(crate::call::domain::LegPurpose::Agent),
            },
            None,
        )
        .await;
    assert!(added.success, "{added:?}");
    session.update_leg_state(&leg_id, LegState::Ringing);
    let mut ringing = Vec::new();
    while let Ok(entry) = events.try_recv() {
        if entry.event.event_type == "call_ringing" {
            ringing.push(entry.event);
        }
    }
    assert_eq!(ringing.len(), 1);
    assert_eq!(ringing[0].payload["agent_id"], "agent-a");
    session.cleanup().await;
}

#[tokio::test]
async fn scoped_transfer_review_rejected_route_keeps_concurrency_available() {
    use crate::call::policy::{FrequencyLimiter, InMemoryFrequencyLimiter, PolicyGuard};
    use crate::models::policy::{ConcurrencyLimit, PolicySpec};
    let limiter = InMemoryFrequencyLimiter::new();
    let mut config = super::test_forward_route_config();
    config.route_originated_calls = false;
    config.routes.as_mut().unwrap()[0].policy = Some(PolicySpec {
        concurrency: Some(ConcurrencyLimit {
            max_total: 1,
            max_per_account: HashMap::new(),
        }),
        ..Default::default()
    });
    let (mut server, _) = create_test_server_with_rwi_gateway(
        config,
        Arc::new(parking_lot::RwLock::new(
            crate::rwi::gateway::RwiGateway::new(),
        )),
    )
    .await;
    Arc::get_mut(&mut server).unwrap().frequency_limiter = Some(limiter.clone());
    let mut routing = crate::call::RoutingState::new();
    routing.policy_guard = Some(Arc::new(PolicyGuard::new(limiter.clone())));
    *server.routing_state.write() = Arc::new(routing);
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "alice",
        None,
        "rustpbx.com",
        None,
    );
    let dialplan = Dialplan::new("rejected-transfer".into(), request, DialDirection::Inbound)
        .with_caller("sip:alice@rustpbx.com".parse().unwrap());
    let (mut session, _, _commands) = build_session_with_cmd_rx_on(server, dialplan).await;
    let mut agent = crate::call::domain::Leg::new(LegId::from("callee"));
    agent.agent_id = Some("agent-a".into());
    agent.state = LegState::Connected;
    session.legs.insert(LegId::from("callee"), agent);
    let (_, mut states) = mpsc::unbounded_channel();
    let result = session
        .execute_command(
            CallCommand::BlindTransferCustomer {
                target: "sip:9000@rustpbx.com".into(),
                headers: HashMap::new(),
                application_only: true,
                operator_agent: None,
                operator_leg_hint: None,
                completion: None,
            },
            Some(&mut states),
        )
        .await;
    assert!(!result.success);
    assert!(session.legs.contains_key(&LegId::from("callee")));
    assert!(
        limiter
            .check_concurrency("outbound-gw", "caller", "alice", 1)
            .await
            .unwrap(),
        "a rejected transfer must leave the routing concurrency slot available"
    );
    limiter
        .release_concurrency("outbound-gw", "caller", "alice")
        .await
        .unwrap();
    session.cleanup().await;
}

#[async_trait::async_trait]
impl CallSessionHook for RingingIdentity {
    async fn on_call_ringing(&self, ctx: &CallSessionContext, _: bool) {
        ctx.extensions.set_agent_attribution("agent-1");
        ctx.extensions.write().insert(HashMap::from([
            ("agent_id".to_string(), "agent-1".to_string()),
            ("agent_name".to_string(), "Agent One".to_string()),
        ]));
    }
}

#[tokio::test]
async fn child_first_provisional_event_contains_published_identity() {
    use rsipstack::sip::{Header, Method, SipMessage, StatusCode};
    use rsipstack::transport::udp::UdpConnection;

    for early_media in [false, true] {
        let target = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = target.local_addr().unwrap();
        let mut gateway = crate::rwi::gateway::RwiGateway::new();
        gateway.set_client_ip_lookup(Some(Arc::new(|id| {
            (id == "agent-1").then(|| "192.0.2.10".into())
        })));
        gateway.set_recording_identity_lookup(Some(Arc::new(|_, id, _| {
            (id == "agent-1").then(|| "recording-agent-1".into())
        })));
        let mut events = gateway.subscribe_events();
        let mut provisional_events = gateway.subscribe_events();
        let (mut server, _) = create_test_server_with_rwi_gateway(
            Default::default(),
            Arc::new(parking_lot::RwLock::new(gateway)),
        )
        .await;
        Arc::get_mut(&mut server).unwrap().session_hooks =
            Arc::new(vec![Arc::new(RingingIdentity)]);
        let endpoint = server.endpoint.inner.clone();
        for local in endpoint.transport_layer.get_addrs() {
            endpoint.transport_layer.del_transport(&local);
        }
        let transport =
            UdpConnection::create_connection("127.0.0.1:0".parse().unwrap(), None, None)
                .await
                .unwrap();
        endpoint.transport_layer.add_transport(transport.into());
        let serving_endpoint = endpoint.clone();
        let serving = tokio::spawn(async move { serving_endpoint.serve().await.unwrap() });
        let request = create_test_request(Method::Invite, "customer", None, "example.test", None);
        let dialplan = Dialplan::new("child-first-ring".into(), request, DialDirection::Inbound)
            .with_caller("sip:customer@example.test".parse().unwrap());
        let (mut session, _handle, _commands) =
            build_session_with_cmd_rx_on(server, dialplan).await;
        setup_recording_test_media(&mut session).await;
        // The trusted peer declares a child role; endpoint identity is resolved by the hook.
        session.meta.child_leg_role = Some("agent".into());
        let (state_tx, mut state_rx) = mpsc::unbounded_channel();
        session.callee_event_tx = Some(state_tx);
        let responder = tokio::spawn(async move {
            let mut buffer = [0u8; 65536];
            let (size, source) =
                tokio::time::timeout(Duration::from_secs(3), target.recv_from(&mut buffer))
                    .await
                    .unwrap()
                    .unwrap();
            let SipMessage::Request(invite) =
                SipMessage::try_from(std::str::from_utf8(&buffer[..size]).unwrap()).unwrap()
            else {
                panic!("expected INVITE");
            };
            for status in [
                if early_media {
                    StatusCode::SessionProgress
                } else {
                    StatusCode::Ringing
                },
                StatusCode::BusyHere,
            ] {
                let mut response = endpoint.make_response(&invite, status.clone(), None);
                response
                    .headers
                    .retain(|header| !matches!(header, Header::To(_)));
                response.headers.push(Header::To(
                    format!("<sip:target@{address}>;tag=ring-target").into(),
                ));
                if early_media && status == StatusCode::SessionProgress {
                    response
                        .headers
                        .push(Header::ContentType("application/sdp".into()));
                    response.body = b"v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n".to_vec();
                }
                response
                    .headers
                    .retain(|header| !matches!(header, Header::ContentLength(_)));
                response.headers.push(Header::ContentLength(
                    response.body.len().to_string().into(),
                ));
                target
                    .send_to(response.to_string().as_bytes(), source)
                    .await
                    .unwrap();
                if status != StatusCode::BusyHere {
                    // Observe delivery instead of racing a final response against a sleep.
                    tokio::time::timeout(Duration::from_secs(3), async {
                        loop {
                            let entry = provisional_events.recv().await.unwrap();
                            if entry.event.event_type == "call_ringing"
                                && entry.event.payload["leg_id"] == "callee"
                            {
                                break;
                            }
                        }
                    })
                    .await
                    .expect("provisional must deliver a leg event");
                }
            }
        });
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            session.try_single_target(
                &Location {
                    aor: format!("sip:target@{address}").parse().unwrap(),
                    ..Default::default()
                },
                &mut state_rx,
                None,
                None,
                None,
                None,
            ),
        )
        .await
        .expect("callee must receive the provisional and rejection");
        responder.await.unwrap();
        serving.abort();
        assert!(result.is_err());
        let mut ringing = Vec::new();
        while let Ok(entry) = events.try_recv() {
            if entry.event.event_type == "call_ringing" {
                ringing.push(entry.event.payload);
            }
        }
        session.cleanup().await;
        assert_eq!(
            ringing.len(),
            1,
            "child ringing must remain unique: {ringing:?}"
        );
        let event = &ringing[0];
        assert_eq!(event["call_id"], "test-session");
        assert_eq!(event["leg_id"], "callee");
        assert_eq!(event["leg_role"], "agent");
        assert_eq!(event["early_media"], early_media);
        assert_eq!(
            event["agent_id"], "agent-1",
            "first delivered event: {event}"
        );
        assert_eq!(event["agent_name"], "Agent One");
        assert_eq!(event["recording_id"], "recording-agent-1");
        assert_eq!(event["client_ip"], "192.0.2.10");
    }
}

#[tokio::test]
async fn child_added_legs_keep_their_own_role_and_registration_owner() {
    let gateway = crate::rwi::gateway::RwiGateway::new();
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        Default::default(),
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("child-target-role".into(), request, DialDirection::Inbound);
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(server, dialplan).await;
    session.meta.child_leg_role = Some("agent".into());
    session.meta.transfer_in_progress = true;
    for (name, purpose, remote, expected) in [
        ("transfer-local", None, false, Some("callee")),
        (
            "consult-local",
            Some(crate::call::domain::LegPurpose::Consult),
            false,
            Some("consult"),
        ),
        ("transfer-remote", None, true, None),
    ] {
        let leg_id = LegId::from(name);
        let added = session
            .execute_command(
                CallCommand::LegAdd {
                    source_leg: Some(LegId::from("caller")),
                    target: "sip:target@127.0.0.1:5099".into(),
                    leg_id: Some(leg_id.clone()),
                    headers: vec![],
                    purpose,
                },
                None,
            )
            .await;
        assert!(added.success, "{added:?}");
        session.legs.get_mut(&leg_id).unwrap().remote_registered = remote;
        while events.try_recv().is_ok() {}
        session
            .execute_command(
                CallCommand::LegRinging {
                    leg_id: leg_id.clone(),
                },
                None,
            )
            .await;
        session.update_leg_state(&leg_id, LegState::Connected);
        for direction in ["sendonly", "sendrecv"] {
            let sdp = format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 23456 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na={direction}\r\n"
            );
            let offer = rustrtc::SessionDescription::parse(rustrtc::SdpType::Offer, &sdp).unwrap();
            session
                .apply_reinvite_hold_transition(DialogSide::Callee, &leg_id, &offer, &[])
                .await;
        }
        session.emit_rwi_leg_hangup(&leg_id, Some("UasBye".into()));
        let mut delivered = Vec::new();
        while let Ok(entry) = events.try_recv() {
            if entry.event.payload["leg_id"] == name {
                delivered.push(entry.event);
            }
        }
        // 0.5.1 hold semantics: a HOME-PROXY MIRROR leg (remote_registered)
        // emits NO hold transition events at all — the registration node
        // owns the leg-role-attributed hold stream (one logical hold must
        // not report once per daisy-chain hop). Local legs keep the
        // role-attributed hold/unheld entries.
        let kinds: &[&str] = if remote {
            &["call_ringing", "call_answered", "call_hangup"]
        } else {
            &[
                "call_ringing",
                "call_answered",
                "call_held",
                "call_unheld",
                "call_hangup",
            ]
        };
        for kind in kinds {
            let event = delivered
                .iter()
                .find(|event| event.event_type == *kind)
                .unwrap_or_else(|| panic!("missing {kind} for {name}: {delivered:?}"));
            assert_eq!(
                event.payload.get("leg_role").and_then(|role| role.as_str()),
                expected,
                "{name}: {event:?}"
            );
        }
        if remote {
            for suppressed in ["call_held", "call_unheld"] {
                assert!(
                    delivered
                        .iter()
                        .all(|event| event.event_type != suppressed),
                    "{name}: mirror-leg {suppressed} must be suppressed on the home-proxy hop: {delivered:?}"
                );
            }
        }
    }
    session.cleanup().await;
}

/// CTI consult (`CallCommand::LegAdd` with consult purpose — the
/// owner-anchored `/consult` flow) stashes the transferring agent as the
/// call's `transfer_source` before the dial mutates the session: the
/// consult leg's events carry BOTH their own `leg_role=consult` AND the
/// transfer origin, so consumers tell a consult leg apart from a blind
/// transfer target / ordinary dial on any event.
#[tokio::test]
async fn consult_leg_add_stashes_transfer_source_on_call_events() {
    let gateway = crate::rwi::gateway::RwiGateway::new();
    let mut events = gateway.subscribe_events();
    let gw = Arc::new(parking_lot::RwLock::new(gateway));
    let (server, _) =
        create_test_server_with_rwi_gateway(Default::default(), gw.clone()).await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("consult-stash".into(), request, DialDirection::Inbound);
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(server, dialplan).await;
    session.extensions.set_agent_attribution("agent-9");

    let consult = LegId::from("consult-tx");
    let added = session
        .execute_command(
            CallCommand::LegAdd {
                source_leg: Some(LegId::from("callee")),
                target: "sip:expert@127.0.0.1:5099".into(),
                leg_id: Some(consult.clone()),
                headers: vec![],
                purpose: Some(crate::call::domain::LegPurpose::Consult),
            },
            None,
        )
        .await;
    assert!(added.success, "{added:?}");
    while events.try_recv().is_ok() {}
    session
        .execute_command(
            CallCommand::LegRinging { leg_id: consult.clone() },
            None,
        )
        .await;
    session.update_leg_state(&consult, LegState::Connected);
    session.emit_rwi_leg_hangup(&consult, Some("UasBye".into()));
    session.cleanup().await;

    let mut delivered = Vec::new();
    while let Ok(entry) = events.try_recv() {
        if entry.event.payload["leg_id"] == "consult-tx" {
            delivered.push(entry.event);
        }
    }
    for kind in ["call_ringing", "call_answered", "call_hangup"] {
        let event = delivered
            .iter()
            .find(|event| event.event_type == kind)
            .unwrap_or_else(|| panic!("missing {kind} for consult-tx: {delivered:?}"));
        assert_eq!(
            event.payload.get("leg_role").and_then(|role| role.as_str()),
            Some("consult"),
            "leg_role contract unchanged: {event:?}"
        );
        assert_eq!(
            event.payload["transfer_source"]["source_type"], "agent",
            "{kind} must carry the transfer origin: {event:?}"
        );
        assert_eq!(
            event.payload["transfer_source"]["agent_id"], "agent-9",
            "{kind}: the transferring agent is the origin: {event:?}"
        );
    }
}

/// Keep-first: a consult `LegAdd` must NOT degrade an origin an earlier
/// transfer step captured before the session mutated (the blind-transfer
/// path deliberately snapshots pre-mutation).
#[tokio::test]
async fn consult_leg_add_keeps_existing_transfer_source() {
    let gateway = crate::rwi::gateway::RwiGateway::new();
    let gw = Arc::new(parking_lot::RwLock::new(gateway));
    let (server, _) =
        create_test_server_with_rwi_gateway(Default::default(), gw.clone()).await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("consult-keepfirst".into(), request, DialDirection::Inbound);
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(server, dialplan).await;
    session.extensions.set_agent_attribution("agent-9");
    let call_id = session.context.session_id.to_string();
    gw.read().meta_store.insert(
        call_id.clone(),
        crate::rwi::proto::CallMeta {
            transfer_source: Some(crate::rwi::TransferSource {
                source_type: "queue".into(),
                name: Some("support".into()),
                ivr_node_id: None,
                agent_id: Some("agent-7".into()),
                agent_name: None,
            }),
            ..Default::default()
        },
    );

    let added = session
        .execute_command(
            CallCommand::LegAdd {
                source_leg: Some(LegId::from("callee")),
                target: "sip:expert@127.0.0.1:5099".into(),
                leg_id: Some(LegId::from("consult-tx2")),
                headers: vec![],
                purpose: Some(crate::call::domain::LegPurpose::Consult),
            },
            None,
        )
        .await;
    assert!(added.success, "{added:?}");
    let stashed = gw
        .read()
        .meta_store
        .get_sync(&call_id)
        .and_then(|m| m.transfer_source);
    let stashed = stashed.expect("origin must survive the consult dial");
    assert_eq!(stashed.source_type, "queue", "pre-mutation origin wins");
    assert_eq!(stashed.agent_id.as_deref(), Some("agent-7"));
}


/// A synchronous dial deadline cancels only the unanswered target, even after ringing.
#[tokio::test]
async fn awaited_transfer_connect_timeout_preserves_caller() {
    use rsipstack::sip::{Header, Method, SipMessage, StatusCode};
    use rsipstack::transport::udp::UdpConnection;

    let target = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = target.local_addr().unwrap();
    let gateway = crate::rwi::gateway::RwiGateway::new();
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        Default::default(),
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let endpoint = server.endpoint.inner.clone();
    for local in endpoint.transport_layer.get_addrs() {
        endpoint.transport_layer.del_transport(&local);
    }
    let transport = UdpConnection::create_connection("127.0.0.1:0".parse().unwrap(), None, None)
        .await
        .unwrap();
    endpoint.transport_layer.add_transport(transport.into());
    let serving_endpoint = endpoint.clone();
    let serving = tokio::spawn(async move { serving_endpoint.serve().await.unwrap() });
    let request = create_test_request(Method::Invite, "customer", None, "example.test", None);
    let dialplan = Dialplan::new("timed-transfer".into(), request, DialDirection::Inbound)
        .with_caller("sip:customer@example.test".parse().unwrap())
        .with_media(crate::call::MediaConfig::new().with_proxy_mode(crate::config::MediaProxyMode::All));
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(server, dialplan).await;
    setup_recording_test_media(&mut session).await;
    session.update_leg_state(&LegId::from("caller"), LegState::Connected);
    let (state_tx, mut state_rx) = mpsc::unbounded_channel();
    session.callee_event_tx = Some(state_tx);
    let command: CallCommand = serde_json::from_value(serde_json::json!({
        "type": "transfer_await_result",
        "leg_id": "caller",
        "target": format!("sip:target@{address}"),
        "headers": {},
        "timeouts": {"connect_timeout_ms": 3000}
    }))
    .unwrap();
    let responder = async {
        let mut buffer = [0u8; 65536];
        let (size, source) = tokio::time::timeout(Duration::from_secs(3), target.recv_from(&mut buffer))
            .await
            .expect("transfer must issue INVITE")
            .unwrap();
        let SipMessage::Request(invite) =
            SipMessage::try_from(std::str::from_utf8(&buffer[..size]).unwrap()).unwrap()
        else {
            panic!("expected INVITE");
        };
        assert_eq!(invite.method, Method::Invite);
        let mut ringing = endpoint.make_response(&invite, StatusCode::Ringing, None);
        ringing.headers.retain(|header| !matches!(header, Header::To(_)));
        ringing.headers.push(Header::To(
            format!("<sip:target@{address}>;tag=timed-target").into(),
        ));
        target.send_to(ringing.to_string().as_bytes(), source).await.unwrap();
        loop {
            let event = events.recv().await.unwrap();
            if event.event.event_type == "call_ringing" {
                break;
            }
        }
        // Freeze only after the real provisional response has reached the dial loop.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(3)).await;
    };
    let dial = async {
        tokio::time::timeout(
            Duration::from_secs(4),
            session.execute_command(command, Some(&mut state_rx)),
        )
        .await
        .expect("configured connect timeout must finish the dial before the SIP transaction timeout")
    };
    let (result, ()) = tokio::join!(dial, responder);
    tokio::time::resume();
    assert!(!result.success, "unanswered target must fail the transfer");
    assert!(!session.cancel_token.is_cancelled(), "caller must survive the dial timeout");
    assert!(!session.caller_dialog.as_ref().unwrap().state().is_terminated());
    let cancel = tokio::time::timeout(Duration::from_secs(3), async {
        let mut buffer = [0u8; 65536];
        loop {
            let (size, _) = target.recv_from(&mut buffer).await.unwrap();
            if let SipMessage::Request(request) =
                SipMessage::try_from(std::str::from_utf8(&buffer[..size]).unwrap()).unwrap()
                && request.method == Method::Cancel
            {
                break request;
            }
        }
    })
    .await
    .expect("provisional target must receive CANCEL");
    assert!(cancel.uri.to_string().starts_with("sip:target@"));
    session.cleanup().await;
    serving.abort();
}


/// Segment duration starts at answer and ends only the connected target.
#[tokio::test]
async fn awaited_transfer_max_duration_returns_failure_without_ending_caller() {
    for bye_transport_fails in [false, true] {
        check_transfer_max_duration(bye_transport_fails).await;
    }
}

async fn check_transfer_max_duration(bye_transport_fails: bool) {
    use rsipstack::sip::{Header, Method, SipMessage, StatusCode};
    use rsipstack::transport::udp::UdpConnection;

    let target = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = target.local_addr().unwrap();
    let gateway = crate::rwi::gateway::RwiGateway::new();
    let (server, _) = create_test_server_with_rwi_gateway(
        Default::default(),
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let endpoint = server.endpoint.inner.clone();
    for local in endpoint.transport_layer.get_addrs() {
        endpoint.transport_layer.del_transport(&local);
    }
    let transport = UdpConnection::create_connection("127.0.0.1:0".parse().unwrap(), None, None)
        .await
        .unwrap();
    endpoint.transport_layer.add_transport(transport.into());
    let serving_endpoint = endpoint.clone();
    let serving = tokio::spawn(async move { serving_endpoint.serve().await.unwrap() });
    let request = create_test_request(Method::Invite, "customer", None, "example.test", None);
    let dialplan = Dialplan::new("timed-transfer".into(), request, DialDirection::Inbound)
        .with_caller("sip:customer@example.test".parse().unwrap())
        .with_media(crate::call::MediaConfig::new().with_proxy_mode(crate::config::MediaProxyMode::All));
    let (mut session, _handle, commands) = build_session_with_cmd_rx_on(server.clone(), dialplan).await;
    // Keep the UAS transaction alive so answering the caller uses a live response channel.
    let caller_request = create_test_request(Method::Invite, "customer", None, "example.test", None);
    let (caller_transaction, _caller_endpoint) =
        crate::proxy::tests::common::create_transaction(caller_request).await;
    let (caller_state_tx, _caller_states) = mpsc::unbounded_channel();
    let caller_dialog = server.dialog_layer
        .get_or_create_server_invite(&caller_transaction, caller_state_tx, None, None)
        .unwrap();
    session.legs.set_dialog(
        LegId::from("caller"),
        rsipstack::dialog::dialog::Dialog::Invite(caller_dialog.clone()),
    );
    session.caller_dialog = Some(caller_dialog);
    setup_recording_test_media(&mut session).await;
    session.update_leg_state(&LegId::from("caller"), LegState::Connected);
    let (state_tx, mut state_rx) = mpsc::unbounded_channel();
    session.callee_event_tx = Some(state_tx);
    let (app_tx, mut app_rx) = mpsc::unbounded_channel();
    session.app_event_bridge.set_app_event_sender(Some(app_tx));
    let command: CallCommand = serde_json::from_value(serde_json::json!({
        "type": "transfer_await_result",
        "leg_id": "caller",
        "target": format!("sip:target@{address}"),
        "headers": {},
        "timeouts": {"max_duration_ms": 3000}
    }))
    .unwrap();
    let responder = async {
        let mut buffer = [0u8; 65536];
        let (size, source) = tokio::time::timeout(Duration::from_secs(3), target.recv_from(&mut buffer))
            .await
            .expect("transfer must issue INVITE")
            .unwrap();
        let SipMessage::Request(invite) =
            SipMessage::try_from(std::str::from_utf8(&buffer[..size]).unwrap()).unwrap()
        else {
            panic!("expected INVITE");
        };
        let mut answer = endpoint.make_response(&invite, StatusCode::OK, Some(invite.body.clone()));
        answer.headers.retain(|header| !matches!(header, Header::To(_)));
        answer.headers.push(Header::To(
            format!("<sip:target@{address}>;tag=timed-target").into(),
        ));
        answer.headers.push(Header::Contact(format!("<sip:target@{address}>").into()));
        answer.headers.push(Header::ContentType("application/sdp".into()));
        target.send_to(answer.to_string().as_bytes(), source).await.unwrap();
    };
    let dial = async {
        tokio::time::timeout(
            Duration::from_secs(5),
            session.execute_command(command, Some(&mut state_rx)),
        )
        .await
        .expect("target must answer")
    };
    let (result, ()) = tokio::join!(dial, responder);
    assert!(result.success, "{result:?}");
    let target_dialog = session.meta.connected_callee_dialog_id.clone().unwrap();
    let late_states = session.callee_event_tx.clone().unwrap();
    if bye_transport_fails {
        // Remove the real UDP send path after answer; BYE must fail transport lookup.
        for local in endpoint.transport_layer.get_addrs() {
            endpoint.transport_layer.del_transport(&local);
        }
        let destination = rsipstack::transport::SipAddr {
            r#type: Some(rsipstack::sip::Transport::Udp),
            addr: address.to_string().as_str().try_into().unwrap(),
        };
        assert!(endpoint.transport_layer.lookup(&destination, None).await.is_err());
    }
    let cancel = session.cancel_token.clone();
    let observe = async {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(3)).await;
        if !bye_transport_fails {
            let (bye, source) = tokio::time::timeout(Duration::from_secs(1), async {
                let mut buffer = [0u8; 65536];
                loop {
                    let (size, source) = target.recv_from(&mut buffer).await.unwrap();
                    if let SipMessage::Request(request) =
                        SipMessage::try_from(std::str::from_utf8(&buffer[..size]).unwrap()).unwrap()
                        && request.method == Method::Bye
                    {
                        break (request, source);
                    }
                }
            })
            .await
            .expect("segment deadline must send BYE to the target");
            tokio::time::resume();
            let response = endpoint.make_response(&bye, StatusCode::OK, None);
            target.send_to(response.to_string().as_bytes(), source).await.unwrap();
        } else {
            tokio::time::resume();
        }
        let outcome = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let crate::call::app::ControllerEvent::TransferResult(outcome) = app_rx.recv().await.unwrap() {
                    break outcome;
                }
            }
        })
        .await
        .expect("target teardown must return the transfer result");
        assert_eq!(serde_json::to_value(outcome).unwrap(), "max_duration");
        assert!(!cancel.is_cancelled(), "segment expiry must preserve the caller");
        late_states.send(DialogState::Terminated(
            target_dialog.clone(), TerminatedReason::Timeout,
        )).unwrap();
        cancel.cancel();
    };
    let (run, ()) = tokio::join!(session.run_main_loop(None, state_rx, commands), observe);
    run.unwrap();
    assert!(!session.caller_dialog.as_ref().unwrap().state().is_terminated());
    assert!(session.meta.pending_transfer_outcome.is_none());
    assert!(session.meta.connected_callee_dialog_id.is_none());
    assert!(session.server.dialog_layer.get_dialog(&target_dialog).is_none());
    while let Ok(event) = app_rx.try_recv() {
        assert!(!matches!(event, crate::call::app::ControllerEvent::TransferResult(_)),
            "late target teardown must not deliver a duplicate result");
    }
    session.cleanup().await;
    serving.abort();
}

/// Client-side local 3-way (restsend `consult-state=merged` marker): the
/// merge releases each consulted seat's independent consultation
/// (`call_consultation_released`, chairman + consulted agent) BEFORE the
/// room events, and the room face hangs on the MAIN call — `call_id` /
/// `session_id` = the main call, `conference_mode=client_local`,
/// `agent_id`/`agent_name` = the chairman via meta enrichment,
/// `direction` = the main call's direction. Fail closed: without a
/// resolvable chairman the room is not reported at all. Asserted against
/// the real RWI gateway event JSON.
/// The third party hangs its own leg up mid-merge (dialog BYE arriving
/// before any command removal): the deletion is reported ONCE, attributed
/// to the third party's agent, with the `third_party_left` reason — the
/// emit-once guard must also hold on this path (the subsequent command
/// removal or teardown must not repeat it).
#[tokio::test]
async fn local_three_way_third_party_leg_bye_reports_third_party_left_once() {
    let mut gateway = crate::rwi::gateway::RwiGateway::new();
    gateway.meta_store.insert(
        "root-call".to_string(),
        crate::rwi::proto::CallMeta {
            session_id: Some("root-call".into()),
            agent_id: Some("1001".into()),
            agent_name: Some("Agent 1001".into()),
            direction: Some("inbound".into()),
            ..Default::default()
        },
    );
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("local-3way-bye".into(), request, DialDirection::Inbound);
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(server, dialplan).await;

    session.meta.consult_parent_session_id = Some("root-call".into());
    session.routed_consultation_origin = Some(RoutedConsultationOrigin {
        agent_id: "1001".into(),
        root_session_id: "root-call".into(),
        connected: true,
    });
    session.update_leg_state(&LegId::from("caller"), crate::call::domain::LegState::Connected);
    let consult = LegId::from("consult-x");
    let mut consult_leg = crate::call::domain::Leg::new(consult.clone());
    consult_leg.remote_registered = true;
    consult_leg.agent_id = Some("1002".into());
    session.legs.insert(consult.clone(), consult_leg);
    session.update_leg_state(&consult, crate::call::domain::LegState::Connected);
    while events.try_recv().is_ok() {}

    session.note_local_three_way_merged();

    // B hangs its own leg up (dialog BYE, "UasBye" on the consult leg): the
    // dialog-BYE path reports the membership end as `third_party_left`.
    session.emit_rwi_leg_hangup(&consult, Some("UasBye".into()));
    let mut lefts = Vec::new();
    while let Ok(entry) = events.try_recv() {
        if entry.event.event_type == "conference_member_left" {
            lefts.push(entry.event);
        }
    }
    assert_eq!(lefts.len(), 1, "exactly one member_left: {lefts:?}");
    assert_eq!(lefts[0].payload["left_reason"].as_str(), Some("third_party_left"));
    assert_eq!(lefts[0].payload["agent_id"].as_str(), Some("1002"));
    assert_eq!(lefts[0].payload["member_role"].as_str(), Some("third_party"));

    // The subsequent command-driven removal of the same leg must not repeat
    // the deletion (emit-once holds on this path too).
    session.remove_local_three_way_member(&consult, "third_party_removed");
    while let Ok(entry) = events.try_recv() {
        if entry.event.event_type == "conference_member_left" {
            panic!("a second member_left after the first: {entry:?}");
        }
    }
}

#[tokio::test]
async fn local_three_way_agent_merge_emits_releases_and_main_call_face() {
    let mut gateway = crate::rwi::gateway::RwiGateway::new();
    // Main call meta (the parent): chairman 1001, inbound — the
    // enrichment source for the room face.
    gateway.meta_store.insert(
        "root-call".to_string(),
        crate::rwi::proto::CallMeta {
            session_id: Some("root-call".into()),
            agent_id: Some("1001".into()),
            agent_name: Some("Agent 1001".into()),
            direction: Some("inbound".into()),
            ..Default::default()
        },
    );
    // Consult connection meta: consulted-agent attribution with the
    // consult direction — what the OLD face used to carry.
    gateway.meta_store.insert(
        "test-session".to_string(),
        crate::rwi::proto::CallMeta {
            session_id: Some("root-call".into()),
            agent_id: Some("1002".into()),
            agent_name: Some("Agent 1002".into()),
            direction: Some("outbound".into()),
            consult_parent_session_id: Some("root-call".into()),
            ..Default::default()
        },
    );
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("local-3way-agent".into(), request, DialDirection::Inbound);
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(server, dialplan).await;

    // Routed consult: the origin record names the chairman.
    session.routed_consultation_origin = Some(RoutedConsultationOrigin {
        agent_id: "1001".into(),
        root_session_id: "root-call".into(),
        connected: true,
    });
    session.meta.consult_parent_session_id = Some("root-call".into());
    session.meta.consult_parent_session_id = Some("root-call".into());
    session.update_leg_state(&LegId::from("caller"), crate::call::domain::LegState::Connected);
    let consult = LegId::from("consult-x");
    let mut consult_leg = crate::call::domain::Leg::new(consult.clone());
    // Mirror-leg shape (home-proxy routed): the leg carries the consulted
    // agent's identity.
    consult_leg.remote_registered = true;
    consult_leg.agent_id = Some("1002".into());
    session.legs.insert(consult.clone(), consult_leg);
    session.update_leg_state(&consult, crate::call::domain::LegState::Connected);
    while events.try_recv().is_ok() {}

    session.note_local_three_way_merged();
    let mut batch = Vec::new();
    while let Ok(entry) = events.try_recv() {
        batch.push(entry.event);
    }

    // 1) seat releases BEFORE the room events: chairman + consulted agent.
    let releases: Vec<_> = batch
        .iter()
        .filter(|e| e.event_type == "call_consultation_released")
        .collect();
    assert_eq!(releases.len(), 2, "one release per seat: {batch:?}");
    assert_eq!(
        releases[0].payload["agent_id"], "1001",
        "the chairman's seat first: {releases:?}"
    );
    // Vendor timing spec 2.1: the release face mirrors the consultation
    // origin face — leg_id=caller, leg_role=agent, consult direction.
    assert_eq!(releases[0].payload["leg_id"], "caller");
    assert_eq!(releases[0].payload["leg_role"], "agent");
    assert_eq!(releases[0].payload["direction"], "outbound");
    assert_eq!(releases[0].payload["consult_parent_session_id"], "root-call");
    assert_eq!(releases[0].payload["release_reason"], "conference_merge");
    assert_eq!(
        releases[1].payload["agent_id"], "1002",
        "the consulted agent's seat second: {releases:?}"
    );
    assert_eq!(releases[1].payload["leg_role"], "agent");
    assert_eq!(releases[1].payload["direction"], "outbound");
    assert_eq!(releases[1].payload["consult_session_id"], "test-session");
    let order: Vec<&str> = batch.iter().map(|e| e.event_type).collect();
    let release_at = order.iter().position(|t| *t == "call_consultation_released").unwrap();
    let created_at = order.iter().position(|t| *t == "conference_created").unwrap();
    assert!(
        release_at < created_at,
        "releases must precede the room events: {order:?}"
    );

    // 2) enum guard: no `merged` value anywhere — the existing
    // consultation enums stay untouched (2026-12-08 vendor feedback P0-1).
    for event in &batch {
        assert_ne!(
            event.payload.get("consultation_stage").and_then(|v| v.as_str()),
            Some("merged"),
            "consultation_stage must not carry merged: {event:?}"
        );
        assert_ne!(
            event.payload.get("consultation_outcome").and_then(|v| v.as_str()),
            Some("merged"),
            "consultation_outcome must not carry merged: {event:?}"
        );
    }

    // 3) the room face hangs on the MAIN call: call_id/session_id = main,
    // agent_id/agent_name = the chairman, direction = main — all from the
    // main call's meta enrichment.
    let created = batch
        .iter()
        .find(|e| e.event_type == "conference_created")
        .expect("room creation must be reported");
    assert_eq!(created.payload["call_id"], "root-call", "MAIN call id: {created:?}");
    assert_eq!(created.payload["session_id"], "root-call");
    assert_eq!(created.payload["consult_session_id"], "test-session");
    assert_eq!(created.payload["consult_parent_session_id"], "root-call");
    assert_eq!(
        created.payload["agent_id"], "1001",
        "the chairman via main-call meta enrichment: {created:?}"
    );
    assert_eq!(
        created.payload["agent_name"], "Agent 1001",
        "paired with agent_id: {created:?}"
    );
    assert_eq!(created.payload["direction"], "inbound", "MAIN call direction: {created:?}");
    assert_eq!(created.payload["conference_mode"], "client_local");

    // 4) exactly ONE member add: the third party, attributed to the
    // chairman, with its own identity in member_agent_id.
    let joined: Vec<_> = batch
        .iter()
        .filter(|e| e.event_type == "conference_member_joined")
        .collect();
    assert_eq!(joined.len(), 1, "one member add per merge: {batch:?}");
    assert_eq!(joined[0].payload["member_role"], "third_party");
    assert_eq!(joined[0].payload["member_agent_id"], "1002");
    assert_eq!(joined[0].payload["leg_role"], "agent");
    assert_eq!(joined[0].payload["agent_id"], "1001");
    assert_eq!(joined[0].payload["direction"], "inbound");

    // 5) removal: one left, attributed to the removed agent, main
    // direction.
    session.handle_remove_leg(consult, None).await.unwrap();
    let mut left = Vec::new();
    while let Ok(entry) = events.try_recv() {
        if entry.event.event_type == "conference_member_left" {
            left.push(entry.event);
        }
    }
    assert_eq!(left.len(), 1, "exactly one member_left: {left:?}");
    assert_eq!(left[0].payload["member_role"], "third_party");
    assert_eq!(left[0].payload["agent_id"], "1002");
    assert_eq!(left[0].payload["left_reason"], "third_party_removed");
    assert_eq!(left[0].payload["consult_session_id"], "test-session");
    assert_eq!(left[0].payload["consult_parent_session_id"], "root-call");
    assert_eq!(left[0].payload["call_id"], "root-call");

    // The dialog-BYE teardown path arrives after the command removal for
    // the same leg: the membership was already reported — no second left
    // (vendor timing spec rule 6: one deletion per action).
    session.remove_local_three_way_member(&LegId::from("consult-x"), "third_party_left");
    let mut duplicates = Vec::new();
    while let Ok(entry) = events.try_recv() {
        if entry.event.event_type == "conference_member_left" {
            duplicates.push(entry.event);
        }
    }
    assert_eq!(
        duplicates.len(),
        0,
        "the second teardown path must not repeat the deletion: {duplicates:?}"
    );

    // 6) the real BYE keeps its own release — and carries the merge
    // marker so the consumer suppresses the duplicate release.
    session.release_consultation_origin(Some("caller"), Some("caller"));
    let mut released = Vec::new();
    while let Ok(entry) = events.try_recv() {
        if entry.event.event_type == "call_consultation_origin" {
            released.push(entry.event);
        }
    }
    assert_eq!(
        released.len(),
        1,
        "exactly one post-merge release: {released:?}"
    );
    assert_eq!(released[0].payload["consultation_stage"], "released");
    assert_eq!(released[0].payload["reason"], "caller");
    assert_eq!(released[0].payload["hangup_by"], "caller");
    assert_eq!(
        released[0].payload["consult_released_at_merge"],
        serde_json::Value::Bool(true),
        "the post-merge release is marked as a duplicate-release suppressor"
    );
}

/// External-consult shape (device-dialed consult to a non-agent target):
/// only the chairman's seat release is emitted — an external third party
/// has no agent identity, hence no second release — and the room face
/// attributes everything to the chairman on the main call.
#[tokio::test]
async fn local_three_way_external_merge_releases_only_the_chairman() {
    let mut gateway = crate::rwi::gateway::RwiGateway::new();
    gateway.meta_store.insert(
        "root-call".to_string(),
        crate::rwi::proto::CallMeta {
            session_id: Some("root-call".into()),
            agent_id: Some("1001".into()),
            agent_name: Some("Agent 1001".into()),
            direction: Some("inbound".into()),
            ..Default::default()
        },
    );
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("local-3way-external".into(), request, DialDirection::Inbound);
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(server, dialplan).await;

    // Device-dialed external consult: the caller leg carries the seat.
    if let Some(leg) = session.legs.get_mut(&LegId::from("caller")) {
        leg.agent_id = Some("1001".into());
        leg.purpose = Some(crate::call::domain::LegPurpose::Agent);
    }
    session.meta.consult_parent_session_id = Some("root-call".into());
    session
        .extensions
        .write()
        .insert(crate::proxy::proxy_call::session_hooks::VerifiedConsultationParent {
            binding_session_id: "peer-x".into(),
            root_session_id: "root-call".into(),
        });
    session.update_leg_state(&LegId::from("caller"), crate::call::domain::LegState::Connected);
    let callee = LegId::from("callee");
    session.legs.insert(callee.clone(), crate::call::domain::Leg::new(callee.clone()));
    session.update_leg_state(&callee, crate::call::domain::LegState::Connected);
    while events.try_recv().is_ok() {}

    session.note_local_three_way_merged();
    let mut batch = Vec::new();
    while let Ok(entry) = events.try_recv() {
        batch.push(entry.event);
    }

    // One seat release: the chairman only (the external third party has no
    // agent identity, hence no second release).
    let releases: Vec<_> = batch
        .iter()
        .filter(|e| e.event_type == "call_consultation_released")
        .collect();
    assert_eq!(releases.len(), 1, "external merge releases the chairman only: {batch:?}");
    assert_eq!(releases[0].payload["agent_id"], "1001");
    assert_eq!(releases[0].payload["leg_role"], "agent");
    assert_eq!(releases[0].payload["direction"], "outbound");
    assert_eq!(releases[0].payload["release_reason"], "conference_merge");
    assert_eq!(releases[0].payload["consult_parent_session_id"], "root-call");

    // The room face: attributed to the chairman, main direction, one
    // third-party member (the external callee leg, no agent identity).
    let created = batch
        .iter()
        .find(|e| e.event_type == "conference_created")
        .expect("room creation must be reported");
    assert_eq!(created.payload["call_id"], "root-call");
    assert_eq!(created.payload["agent_id"], "1001");
    assert_eq!(created.payload["direction"], "inbound");
    assert_eq!(created.payload["conference_mode"], "client_local");
    let joined: Vec<_> = batch
        .iter()
        .filter(|e| e.event_type == "conference_member_joined")
        .collect();
    assert_eq!(joined.len(), 1);
    assert_eq!(joined[0].payload["leg_id"], "callee");
    assert_eq!(joined[0].payload["leg_role"], "callee");
    assert_eq!(joined[0].payload["agent_id"], "1001");
    assert_eq!(joined[0].payload["direction"], "inbound");
}

/// Fail closed: without a resolvable chairman (no routed origin record, no
/// agent identity on the caller leg) the merge is not reported at all — a
/// room face without attribution would be misclassified by the consumer.
/// The parent main call itself IS resolvable here, so this pins the
/// chairman gate specifically.
#[tokio::test]
async fn local_three_way_merge_without_chairman_is_not_reported() {
    let mut gateway = crate::rwi::gateway::RwiGateway::new();
    gateway.meta_store.insert(
        "root-call".to_string(),
        crate::rwi::proto::CallMeta {
            session_id: Some("root-call".into()),
            direction: Some("inbound".into()),
            ..Default::default()
        },
    );
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("local-3way-degraded".into(), request, DialDirection::Inbound);
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(server, dialplan).await;

    session.meta.consult_parent_session_id = Some("root-call".into());
    session.update_leg_state(&LegId::from("caller"), crate::call::domain::LegState::Connected);
    let consult = LegId::from("consult-x");
    let mut consult_leg = crate::call::domain::Leg::new(consult.clone());
    consult_leg.remote_registered = true;
    session.legs.insert(consult.clone(), consult_leg);
    session.update_leg_state(&consult, crate::call::domain::LegState::Connected);
    while events.try_recv().is_ok() {}

    session.note_local_three_way_merged();
    let leaked = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|entry| {
            entry
                .event
                .event_type
                .starts_with("conference_")
                || entry.event.event_type.starts_with("call_consultation")
        })
        .count();
    assert_eq!(
        leaked, 0,
        "a merge without a resolvable chairman must not be reported: {leaked} events"
    );
}

/// Teardown classification ③-4 (vendor timing spec): the user hung up and
/// the parent-end safety net tore the consult down — the watch marks the
/// room before firing, so the deletion is `parent_call_ended` attributed
/// to the chairman, no member leg fields (the consulted agent's own
/// release rides its leg hangup).
#[tokio::test]
async fn local_three_way_teardown_when_parent_already_ended_reports_parent_call_ended() {
    let mut gateway = crate::rwi::gateway::RwiGateway::new();
    gateway.meta_store.insert(
        "root-call".to_string(),
        crate::rwi::proto::CallMeta {
            session_id: Some("root-call".into()),
            agent_id: Some("1001".into()),
            agent_name: Some("Agent 1001".into()),
            direction: Some("inbound".into()),
            ..Default::default()
        },
    );
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("local-3way-teardown".into(), request, DialDirection::Inbound);
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(server, dialplan).await;

    session.routed_consultation_origin = Some(RoutedConsultationOrigin {
        agent_id: "1001".into(),
        root_session_id: "root-call".into(),
        connected: true,
    });
    session.meta.consult_parent_session_id = Some("root-call".into());
    session.update_leg_state(&LegId::from("caller"), crate::call::domain::LegState::Connected);
    let consult = LegId::from("consult-x");
    let mut consult_leg = crate::call::domain::Leg::new(consult.clone());
    consult_leg.remote_registered = true;
    consult_leg.agent_id = Some("1002".into());
    session.legs.insert(consult.clone(), consult_leg);
    session.update_leg_state(&consult, crate::call::domain::LegState::Connected);
    while events.try_recv().is_ok() {}

    session.note_local_three_way_merged();
    // The safety net fired: it marks the room before hanging the consult up.
    session.local_three_way_parent_ended_by_watch =
        Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)));
    session.end_local_three_way(false);
    let mut left = Vec::new();
    while let Ok(entry) = events.try_recv() {
        if entry.event.event_type == "conference_member_left" {
            left.push(entry.event);
        }
    }
    assert_eq!(left.len(), 1, "exactly one member_left: {left:?}");
    assert_eq!(left[0].payload["member_role"], "chairman");
    assert_eq!(left[0].payload["left_reason"], "parent_call_ended");
    assert_eq!(left[0].payload["agent_id"], "1001", "chairman attribution: {left:?}");
    assert_eq!(left[0].payload["agent_name"], "Agent 1001", "paired name");
    assert_eq!(left[0].payload["call_id"], "root-call");
    assert_eq!(left[0].payload["consult_session_id"], "test-session");
    assert_eq!(left[0].payload["consult_parent_session_id"], "root-call");
    assert_eq!(left[0].payload["direction"], "inbound", "main direction via enrichment");
    assert!(
        left[0].payload.get("leg_id").is_none(),
        "room-level deletion carries no member leg: {left:?}"
    );
}

/// Teardown classification ③-3 (vendor timing spec): the chairman hangs
/// the whole call up — his device BYEs both merged dialogs, so at the
/// consult teardown the parent main call is already gone WITHOUT the
/// safety net having fired. The deletion is the chairman's
/// (`chairman_exit`), distinguishable from a user hangup by the reason.
#[tokio::test]
async fn local_three_way_teardown_when_chairman_hangs_up_reports_chairman_exit() {
    let mut gateway = crate::rwi::gateway::RwiGateway::new();
    gateway.meta_store.insert(
        "root-call".to_string(),
        crate::rwi::proto::CallMeta {
            session_id: Some("root-call".into()),
            agent_id: Some("1001".into()),
            agent_name: Some("Agent 1001".into()),
            direction: Some("inbound".into()),
            ..Default::default()
        },
    );
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("local-3way-chair-immediate".into(), request, DialDirection::Inbound);
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(server, dialplan).await;

    session.meta.consult_parent_session_id = Some("root-call".into());
    session.routed_consultation_origin = Some(RoutedConsultationOrigin {
        agent_id: "1001".into(),
        root_session_id: "root-call".into(),
        connected: true,
    });
    session.update_leg_state(&LegId::from("caller"), crate::call::domain::LegState::Connected);
    let consult = LegId::from("consult-x");
    let mut consult_leg = crate::call::domain::Leg::new(consult.clone());
    consult_leg.remote_registered = true;
    consult_leg.agent_id = Some("1002".into());
    session.legs.insert(consult.clone(), consult_leg);
    session.update_leg_state(&consult, crate::call::domain::LegState::Connected);
    while events.try_recv().is_ok() {}

    session.note_local_three_way_merged();
    // The chairman's hangup took the parent down first; the watch never
    // fired (no mark).
    session.end_local_three_way(false);
    let mut left = Vec::new();
    while let Ok(entry) = events.try_recv() {
        if entry.event.event_type == "conference_member_left" {
            left.push(entry.event);
        }
    }
    assert_eq!(left.len(), 1, "exactly one member_left: {left:?}");
    assert_eq!(left[0].payload["member_role"], "chairman");
    assert_eq!(left[0].payload["left_reason"], "chairman_exit");
    assert_eq!(left[0].payload["agent_id"], "1001");
    assert_eq!(left[0].payload["direction"], "inbound");
    assert!(left[0].payload.get("leg_id").is_none());
}

/// Teardown classification ③-1-after-grace: the consult dialog drops while
/// the parent main call is still up, and stays up through the grace window
/// — the deletion is the removed third party's agent (`third_party_removed`)
/// with its leg identity.
#[tokio::test]
async fn local_three_way_teardown_with_live_parent_reports_third_party_removed() {
    let mut gateway = crate::rwi::gateway::RwiGateway::new();
    gateway.meta_store.insert(
        "root-call".to_string(),
        crate::rwi::proto::CallMeta {
            session_id: Some("root-call".into()),
            agent_id: Some("1001".into()),
            agent_name: Some("Agent 1001".into()),
            direction: Some("inbound".into()),
            ..Default::default()
        },
    );
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("local-3way-deferred".into(), request, DialDirection::Inbound);
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(server.clone(), dialplan).await;

    // The parent main call is locally visible (a live registry handle).
    let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::channel::<crate::call::domain::CallCommand>(8);
    server
        .active_call_registry
        .register_call_id("root-call".into(), SipSessionHandle::new_for_test("root-call", cmd_tx));

    session.routed_consultation_origin = Some(RoutedConsultationOrigin {
        agent_id: "1001".into(),
        root_session_id: "root-call".into(),
        connected: true,
    });
    session.meta.consult_parent_session_id = Some("root-call".into());
    session.update_leg_state(&LegId::from("caller"), crate::call::domain::LegState::Connected);
    let consult = LegId::from("consult-x");
    let mut consult_leg = crate::call::domain::Leg::new(consult.clone());
    consult_leg.remote_registered = true;
    consult_leg.agent_id = Some("1002".into());
    session.legs.insert(consult.clone(), consult_leg);
    session.update_leg_state(&consult, crate::call::domain::LegState::Connected);
    while events.try_recv().is_ok() {}

    session.note_local_three_way_merged();
    session.end_local_three_way(false);
    // The classification defers one second to let a near-simultaneous
    // chairman hangup settle; the parent stays alive through it.
    tokio::time::sleep(Duration::from_millis(1400)).await;
    let mut left = Vec::new();
    while let Ok(entry) = events.try_recv() {
        if entry.event.event_type == "conference_member_left" {
            left.push(entry.event);
        }
    }
    assert_eq!(left.len(), 1, "exactly one member_left: {left:?}");
    assert_eq!(left[0].payload["member_role"], "third_party");
    assert_eq!(left[0].payload["left_reason"], "third_party_removed");
    assert_eq!(left[0].payload["agent_id"], "1002", "the removed agent: {left:?}");
    assert_eq!(left[0].payload["leg_id"], "consult-x");
    assert_eq!(left[0].payload["leg_role"], "agent");
    assert_eq!(left[0].payload["call_id"], "root-call");
}

/// Teardown classification ③-3: the consult dialog drops, the parent main
/// call dies within the grace window (the chairman hung the whole call up)
/// — the deletion is the chairman's (`chairman_exit`), distinguishable
/// from a third-party removal by the reason.
#[tokio::test]
async fn local_three_way_teardown_after_parent_dies_in_grace_reports_chairman_exit() {
    let mut gateway = crate::rwi::gateway::RwiGateway::new();
    gateway.meta_store.insert(
        "root-call".to_string(),
        crate::rwi::proto::CallMeta {
            session_id: Some("root-call".into()),
            agent_id: Some("1001".into()),
            agent_name: Some("Agent 1001".into()),
            direction: Some("inbound".into()),
            ..Default::default()
        },
    );
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("local-3way-chair-exit".into(), request, DialDirection::Inbound);
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(server.clone(), dialplan).await;

    let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::channel::<crate::call::domain::CallCommand>(8);
    server
        .active_call_registry
        .register_call_id("root-call".into(), SipSessionHandle::new_for_test("root-call", cmd_tx));

    session.routed_consultation_origin = Some(RoutedConsultationOrigin {
        agent_id: "1001".into(),
        root_session_id: "root-call".into(),
        connected: true,
    });
    session.meta.consult_parent_session_id = Some("root-call".into());
    session.update_leg_state(&LegId::from("caller"), crate::call::domain::LegState::Connected);
    let consult = LegId::from("consult-x");
    let mut consult_leg = crate::call::domain::Leg::new(consult.clone());
    consult_leg.remote_registered = true;
    consult_leg.agent_id = Some("1002".into());
    session.legs.insert(consult.clone(), consult_leg);
    session.update_leg_state(&consult, crate::call::domain::LegState::Connected);
    while events.try_recv().is_ok() {}

    session.note_local_three_way_merged();
    session.end_local_three_way(false);
    // The chairman's hangup takes the parent down inside the grace window.
    server.active_call_registry.unregister_call_id("root-call");
    tokio::time::sleep(Duration::from_millis(1400)).await;
    let mut left = Vec::new();
    while let Ok(entry) = events.try_recv() {
        if entry.event.event_type == "conference_member_left" {
            left.push(entry.event);
        }
    }
    assert_eq!(left.len(), 1, "exactly one member_left: {left:?}");
    assert_eq!(left[0].payload["member_role"], "chairman");
    assert_eq!(left[0].payload["left_reason"], "chairman_exit");
    assert_eq!(left[0].payload["agent_id"], "1001", "chairman attribution: {left:?}");
    assert_eq!(left[0].payload["agent_name"], "Agent 1001");
    assert_eq!(left[0].payload["direction"], "inbound");
    assert!(
        left[0].payload.get("leg_id").is_none(),
        "chairman exit carries no third-party leg fields: {left:?}"
    );
}

/// Safety net (vendor timing spec ③-4 / feedback P0-4): while the room is
/// latched the session watches the parent main call; when it ends and the
/// consult dialog survives the grace window, the server hangs the consult
/// legs up itself (`parent_call_ended`) so the consulted party cannot stay
/// on the line after the main call is gone.
#[tokio::test]
async fn local_three_way_parent_watch_hangs_the_consult_up_when_the_main_call_ends() {
    let mut gateway = crate::rwi::gateway::RwiGateway::new();
    gateway.meta_store.insert(
        "root-call".to_string(),
        crate::rwi::proto::CallMeta {
            session_id: Some("root-call".into()),
            agent_id: Some("1001".into()),
            agent_name: Some("Agent 1001".into()),
            direction: Some("inbound".into()),
            ..Default::default()
        },
    );
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("local-3way-watch".into(), request, DialDirection::Inbound);
    let (mut session, _handle, mut commands) =
        build_session_with_cmd_rx_on(server.clone(), dialplan).await;

    session.meta.consult_parent_session_id = Some("root-call".into());
    session.routed_consultation_origin = Some(RoutedConsultationOrigin {
        agent_id: "1001".into(),
        root_session_id: "root-call".into(),
        connected: true,
    });
    session.update_leg_state(&LegId::from("caller"), crate::call::domain::LegState::Connected);
    let consult = LegId::from("consult-x");
    let mut consult_leg = crate::call::domain::Leg::new(consult.clone());
    consult_leg.remote_registered = true;
    consult_leg.agent_id = Some("1002".into());
    session.legs.insert(consult.clone(), consult_leg);
    session.update_leg_state(&consult, crate::call::domain::LegState::Connected);
    while events.try_recv().is_ok() {}

    session.note_local_three_way_merged();

    // Re-arm the watch against a registry-visible parent (the fixture
    // session is not registered; production arms at merge time with the
    // parent visible). The teardown command must arrive on THIS session's
    // own command queue.
    let (gate_tx, _gate_rx) = tokio::sync::mpsc::channel::<crate::call::domain::CallCommand>(8);
    session.local_three_way_parent_watch = None;
    session.server.active_call_registry.register_handle(
        "root-call".into(),
        SipSessionHandle::new_for_test("root-call", gate_tx),
    );
    session.arm_local_three_way_parent_watch("root-call");
    server.active_call_registry.remove("root-call");

    let command = tokio::time::timeout(Duration::from_millis(3000), commands.recv())
        .await
        .expect("the parent-end safety net must hang the consult up")
        .expect("command channel open");
    match command {
        crate::call::domain::CallCommand::Hangup(hangup) => match hangup.initiator {
            crate::call::domain::HangupInitiator::Local { ref source } => {
                assert_eq!(
                    source, "parent_call_ended",
                    "the server-side teardown names the parent-end reason: {hangup:?}"
                );
            }
            other => panic!("expected a local server-side hangup, got {other:?}"),
        },
        other => panic!("expected a Hangup command, got {other:?}"),
    }
    let _ = session.cleanup().await;
}

/// The production sequence of branch ③-4 (2026-12-09 prd-cc run): the user
/// hangs up, the device immediately drops back to the consult-only state
/// and sends the `talk` edge — BEFORE the safety net has had a chance to
/// observe the parent's death. That edge used to retire the net (the
/// cancel channel was dropped at the top of the room-end path for every
/// path), so the net exited without ever hanging the consulted party up.
/// A `talk` edge riding a dead parent must keep the net armed.
#[tokio::test]
async fn local_three_way_talk_edge_after_parent_death_keeps_the_safety_net_armed() {
    let mut gateway = crate::rwi::gateway::RwiGateway::new();
    gateway.meta_store.insert(
        "root-call".to_string(),
        crate::rwi::proto::CallMeta {
            session_id: Some("root-call".into()),
            agent_id: Some("1001".into()),
            agent_name: Some("Agent 1001".into()),
            direction: Some("inbound".into()),
            ..Default::default()
        },
    );
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("local-3way-talk-keeps-net".into(), request, DialDirection::Inbound);
    let (mut session, _handle, mut commands) =
        build_session_with_cmd_rx_on(server.clone(), dialplan).await;

    // The parent is registry-visible at merge time: the net is armed.
    let (gate_tx, _gate_rx) = tokio::sync::mpsc::channel::<crate::call::domain::CallCommand>(8);
    server
        .active_call_registry
        .register_handle("root-call".into(), SipSessionHandle::new_for_test("root-call", gate_tx));

    session.meta.consult_parent_session_id = Some("root-call".into());
    session.routed_consultation_origin = Some(RoutedConsultationOrigin {
        agent_id: "1001".into(),
        root_session_id: "root-call".into(),
        connected: true,
    });
    session.update_leg_state(&LegId::from("caller"), crate::call::domain::LegState::Connected);
    let consult = LegId::from("consult-x");
    let mut consult_leg = crate::call::domain::Leg::new(consult.clone());
    consult_leg.remote_registered = true;
    consult_leg.agent_id = Some("1002".into());
    session.legs.insert(consult.clone(), consult_leg);
    session.update_leg_state(&consult, crate::call::domain::LegState::Connected);
    while events.try_recv().is_ok() {}
    session.note_local_three_way_merged();
    assert!(
        session.local_three_way_parent_watch.is_some(),
        "the net must be armed while the parent is visible"
    );

    // The user hangs up (parent gone), and the device's talk edge follows
    // at once — long before the net's first poll could see the death.
    server.active_call_registry.remove("root-call");
    session.end_local_three_way(true);
    while events.try_recv().is_ok() {}

    let command = tokio::time::timeout(Duration::from_millis(3500), commands.recv())
        .await
        .expect("the talk edge must not disarm the safety net: the consult is still up")
        .expect("command channel open");
    match command {
        crate::call::domain::CallCommand::Hangup(hangup) => match hangup.initiator {
            crate::call::domain::HangupInitiator::Local { ref source } => {
                assert_eq!(source, "parent_call_ended", "{hangup:?}");
            }
            other => panic!("expected a local server-side hangup, got {other:?}"),
        },
        other => panic!("expected a Hangup command, got {other:?}"),
    }
}

/// The `talk` edge with the main call still alive: a genuine fallback to a
/// two-party consult (device 取回/切换) — the membership ends once, as
/// `conference_split` attributed to the departing third party, after the
/// grace window confirms the parent survived.
#[tokio::test]
async fn local_three_way_talk_edge_with_live_parent_ends_membership_with_split_reason() {
    let mut gateway = crate::rwi::gateway::RwiGateway::new();
    gateway.meta_store.insert(
        "root-call".to_string(),
        crate::rwi::proto::CallMeta {
            session_id: Some("root-call".into()),
            agent_id: Some("1001".into()),
            agent_name: Some("Agent 1001".into()),
            direction: Some("inbound".into()),
            ..Default::default()
        },
    );
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("local-3way-split".into(), request, DialDirection::Inbound);
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(server.clone(), dialplan).await;

    // The parent main call is registry-visible (live through the grace).
    let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::channel::<crate::call::domain::CallCommand>(8);
    server
        .active_call_registry
        .register_call_id("root-call".into(), SipSessionHandle::new_for_test("root-call", cmd_tx));

    session.meta.consult_parent_session_id = Some("root-call".into());
    session.routed_consultation_origin = Some(RoutedConsultationOrigin {
        agent_id: "1001".into(),
        root_session_id: "root-call".into(),
        connected: true,
    });
    session.update_leg_state(&LegId::from("caller"), crate::call::domain::LegState::Connected);
    let consult = LegId::from("consult-x");
    let mut consult_leg = crate::call::domain::Leg::new(consult.clone());
    consult_leg.remote_registered = true;
    consult_leg.agent_id = Some("1002".into());
    session.legs.insert(consult.clone(), consult_leg);
    session.update_leg_state(&consult, crate::call::domain::LegState::Connected);
    while events.try_recv().is_ok() {}

    session.note_local_three_way_merged();
    session.end_local_three_way(true);
    tokio::time::sleep(Duration::from_millis(1400)).await;
    let mut lefts = Vec::new();
    while let Ok(entry) = events.try_recv() {
        if entry.event.event_type == "conference_member_left" {
            lefts.push(entry.event);
        }
    }
    assert_eq!(lefts.len(), 1, "the talk edge ends the membership once: {lefts:?}");
    assert_eq!(lefts[0].payload["left_reason"], "conference_split");
    assert_eq!(lefts[0].payload["member_role"], "third_party");
    assert_eq!(lefts[0].payload["agent_id"], "1002", "the departing member's agent");
    assert_eq!(lefts[0].payload["consult_parent_session_id"], "root-call");

    // The merge face is disarmed: the chairman's later real release facts
    // are no longer marked as merge duplicates.
    session.release_consultation_origin(Some("caller"), Some("caller"));
    let mut released = Vec::new();
    while let Ok(entry) = events.try_recv() {
        if entry.event.event_type == "call_consultation_origin" {
            released.push(entry.event);
        }
    }
    assert_eq!(released.len(), 1);
    assert_eq!(released[0].payload["consultation_stage"], "released");
    assert_ne!(
        released[0].payload.get("consult_released_at_merge"),
        Some(&serde_json::Value::Bool(true)),
        "after the split the release is no longer a merge duplicate: {released:?}"
    );
}

/// A `talk` edge arriving after the main call died is NOT a real split —
/// it is the device reacting to the user hangup (branch ③-4): the
/// deletion is `parent_call_ended`, attributed to the chairman.
#[tokio::test]
async fn local_three_way_talk_edge_after_parent_death_reports_parent_call_ended() {
    let mut gateway = crate::rwi::gateway::RwiGateway::new();
    gateway.meta_store.insert(
        "root-call".to_string(),
        crate::rwi::proto::CallMeta {
            session_id: Some("root-call".into()),
            agent_id: Some("1001".into()),
            agent_name: Some("Agent 1001".into()),
            direction: Some("inbound".into()),
            ..Default::default()
        },
    );
    let mut events = gateway.subscribe_events();
    let (server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let request = create_test_request(
        rsipstack::sip::Method::Invite,
        "customer",
        None,
        "example.test",
        None,
    );
    let dialplan = Dialplan::new("local-3way-talk-dead".into(), request, DialDirection::Inbound);
    let (mut session, _handle, _commands) = build_session_with_cmd_rx_on(server, dialplan).await;

    session.meta.consult_parent_session_id = Some("root-call".into());
    session.routed_consultation_origin = Some(RoutedConsultationOrigin {
        agent_id: "1001".into(),
        root_session_id: "root-call".into(),
        connected: true,
    });
    session.update_leg_state(&LegId::from("caller"), crate::call::domain::LegState::Connected);
    let consult = LegId::from("consult-x");
    let mut consult_leg = crate::call::domain::Leg::new(consult.clone());
    consult_leg.remote_registered = true;
    consult_leg.agent_id = Some("1002".into());
    session.legs.insert(consult.clone(), consult_leg);
    session.update_leg_state(&consult, crate::call::domain::LegState::Connected);
    while events.try_recv().is_ok() {}

    session.note_local_three_way_merged();
    // The parent is NOT registry-visible here: the talk edge resolves
    // immediately to the parent-end classification.
    session.end_local_three_way(true);
    let mut lefts = Vec::new();
    while let Ok(entry) = events.try_recv() {
        if entry.event.event_type == "conference_member_left" {
            lefts.push(entry.event);
        }
    }
    assert_eq!(lefts.len(), 1, "exactly one member_left: {lefts:?}");
    assert_eq!(lefts[0].payload["left_reason"], "parent_call_ended");
    assert_eq!(lefts[0].payload["member_role"], "chairman");
    assert_eq!(lefts[0].payload["agent_id"], "1001");
    assert_eq!(lefts[0].payload["agent_name"], "Agent 1001");
    assert!(lefts[0].payload.get("leg_id").is_none());
}
/// The merge edge rides a body-less in-dialog UPDATE; the synthesis belongs
/// to the DEVICE-FACING session only. On the cluster relay hop (the session
/// receiving the marker FROM a peer, i.e. `from_cluster_peer`) the same
/// scoped marker must stay a pure relay — otherwise both hops would
/// double-report the room (2026-11-26 69/70 cluster regression surface).
#[tokio::test]
async fn local_three_way_merge_update_is_ignored_on_the_cluster_relay_hop() {
    use crate::call::CallerPeerContext;
    use crate::proxy::tests::common::{create_test_request, create_test_server_with_rwi_gateway};
    use crate::proxy::tests::test_sip_session_regressions::build_session_with_cmd_rx_on;
    use rsipstack::sip::{Header, Method};

    let gateway = crate::rwi::gateway::RwiGateway::new();
    let mut events = gateway.subscribe_events();
    let (mut server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;
    let peer_ip: std::net::IpAddr = "192.0.2.44".parse().unwrap();
    Arc::get_mut(&mut server).unwrap().cluster_peer_ips = vec![peer_ip];

    // Relay-hop session: its cookie names a cluster peer as the traffic
    // source — the same classification the production home-node child has.
    let request = create_test_request(Method::Invite, "customer", None, "example.test", None);
    let dialplan = Dialplan::new("relay-hop".into(), request, DialDirection::Inbound);
    let (mut relay_session, _handle, _commands) =
        build_session_with_cmd_rx_on(server.clone(), dialplan).await;
    relay_session
        .context
        .cookie
        .insert_extension(CallerPeerContext("192.0.2.44:5060".into()));
    relay_session
        .update_leg_state(&LegId::from("caller"), crate::call::domain::LegState::Connected);
    let consult = LegId::from("consult-x");
    relay_session
        .legs
        .insert(consult.clone(), crate::call::domain::Leg::new(consult.clone()));
    relay_session.update_leg_state(&consult, crate::call::domain::LegState::Connected);

    let dialog = relay_session.caller_dialog.as_ref().unwrap().id();
    let mut update = create_test_request(Method::Update, "customer", None, "example.test", None);
    update.headers.push(Header::UserToUser(
        "consult-state=merged;conference-scope=local".into(),
    ));
    let (transaction, _responses) = TransactionHandle::new();
    // The opposite side has no dialog in this fixture — the relay fails
    // (warns) exactly like production when the marker outruns the far leg.
    // The assertion is on synthesis, not on relay success.
    let _ = relay_session
        .handle_dialog_state(DialogState::Updated(
            dialog.clone(),
            update,
            transaction,
        ))
        .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let leaked = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|entry| entry.event.event_type.starts_with("conference_"))
        .count();
    assert_eq!(
        leaked, 0,
        "the relay hop must not synthesize conference events from a scoped merge marker"
    );
}

/// A consult-state marker whose relay is impossible (no opposite-side
/// dialog, no dynamic targets) must still confirm the device's UPDATE
/// locally: the marker's room effects are applied by the PBX either way,
/// and the chairman's device must never hang on a marker transaction
/// (vendor A5 — external trunk legs never answer the relay at all, so the
/// bounded relay confirms locally instead of surfacing an error).
#[tokio::test]
async fn consult_state_marker_confirms_locally_when_no_relay_target_answers() {
    use crate::call::domain::LegState;
    use crate::proxy::tests::common::{create_test_request, create_test_server_with_rwi_gateway};
    use crate::proxy::tests::test_sip_session_regressions::build_session_with_cmd_rx_on;
    use rsipstack::dialog::dialog::{TransactionCommand, TransactionHandle};
    use rsipstack::sip::{Header, Method, StatusCode};

    let gateway = crate::rwi::gateway::RwiGateway::new();
    let mut events = gateway.subscribe_events();
    let (mut server, _) = create_test_server_with_rwi_gateway(
        crate::config::ProxyConfig {
            route_originated_calls: false,
            ..Default::default()
        },
        Arc::new(parking_lot::RwLock::new(gateway)),
    )
    .await;

    let request = create_test_request(Method::Invite, "customer", None, "example.test", None);
    let dialplan = Dialplan::new("silent-consult".into(), request, DialDirection::Inbound);
    let (mut session, _handle, _commands) =
        build_session_with_cmd_rx_on(server.clone(), dialplan).await;
    session
        .update_leg_state(&LegId::from("caller"), LegState::Connected);
    // The external-trunk consult leg: connected, NOT registered, and with
    // no dialog — nothing can answer a relayed marker UPDATE.
    let trunk = LegId::from("callee");
    let mut leg = crate::call::domain::Leg::new(trunk.clone());
    leg.remote_registered = false;
    session.legs.insert(trunk.clone(), leg);
    session.update_leg_state(&trunk, LegState::Connected);

    let dialog = session.caller_dialog.as_ref().unwrap().id();
    let mut update = create_test_request(Method::Update, "customer", None, "example.test", None);
    update
        .headers
        .push(Header::UserToUser("consult-state=talk".into()));
    let (transaction, mut responses) = TransactionHandle::new();
    let result = session
        .handle_dialog_state(DialogState::Updated(dialog, update, transaction))
        .await;
    assert!(result.is_ok(), "the marker UPDATE must succeed: {result:?}");
    // The device's UPDATE is confirmed locally with 200 — before the A5
    // bound an impossible relay surfaced as an error on this transaction.
    let confirmed = tokio::time::timeout(Duration::from_millis(800), responses.recv())
        .await
        .expect("the device must get a response without waiting for the relay bound")
        .map(|cmd| {
            matches!(
                cmd,
                TransactionCommand::Respond {
                    status: StatusCode::OK,
                    ..
                }
            )
        });
    assert!(
        confirmed == Some(true),
        "the marker UPDATE must be confirmed locally with 200, got {confirmed:?}"
    );
    let rooms = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|entry| entry.event.event_type.starts_with("conference_"))
        .count();
    assert_eq!(
        rooms, 0,
        "a talk edge with no armed room must not emit conference events"
    );
}
